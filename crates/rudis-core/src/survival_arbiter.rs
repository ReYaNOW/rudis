//! Single-video-stream budget arbiter for `EffectiveNetworkMode::Survival`.
//!
//! Enforces:
//! - Zero degradation on `Normal` (completely inactive, 0 engine calls while staying in `Normal`).
//! - Audio-only subscriptions during `Probe`.
//! - In `Survival`: at most one active video stream at a time (tiled screen share has priority over
//!   all remote webcams; otherwise one webcam selected by pinned -> active speaker with 3s
//!   hysteresis -> first published camera, subscribed at `RemoteVideoQuality::Low` with FEC off).
//! - Voice protection (`SuspendedForVoice`) below `45 kbps` or `loss >= 10%` for `3s` consecutive,
//!   auto-pausing local camera and auto-resuming after `8s` of stable channel.
//! - Unsubscribing `ScreenShareAudio` by default in `Survival`, with manual override.
//! - Clean restoration of `High` quality, `ScreenShareAudio`, and local camera on return to `Normal`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rudis_proto::EffectiveNetworkMode;
use rudis_proto::lowbw::{LOWBW_DATA_TOPIC, LowBwControlMessage};
use uuid::Uuid;

use crate::traits::{
    DeviceId, MediaEngine, RemoteTrackKind, RemoteVideoQuality, TileScreenSubscription,
};
use crate::ui_contract::SurvivalVideoStatus;

/// Incoming bitrate threshold (`kbps`) below which video is suspended to protect voice.
pub const SUSPEND_BITRATE_KBPS: u32 = 45;
/// Packet loss threshold (`%`) that suspends video when sustained for [`SUSPEND_LOSS_HOLD`].
pub const SUSPEND_LOSS_PCT: f32 = 10.0;
/// Sustained high-loss duration (`3s`) before entering `SuspendedForVoice`.
pub const SUSPEND_LOSS_HOLD: Duration = Duration::from_secs(3);
/// Sustained stable duration (`8s`) required to auto-resume from `SuspendedForVoice`.
pub const RESUME_STABLE_DURATION: Duration = Duration::from_secs(8);
/// Hysteresis window (`3s`) before switching the single active webcam to a new active speaker.
pub const SPEAKER_HYSTERESIS: Duration = Duration::from_secs(3);

/// Default requested tile screen-share bounding width in `Survival`.
pub const DEFAULT_TILE_MAX_W: u16 = 1280;
/// Default requested tile screen-share bounding height in `Survival`.
pub const DEFAULT_TILE_MAX_H: u16 = 720;
/// Target tile stream budget (`kbps`) while speech is active in the room (`38–45 kbps`).
pub const TILE_BUDGET_SPEAKING_KBPS: u16 = 42;
/// Target tile stream budget (`kbps`) during speech pause (`55–65 kbps`).
pub const TILE_BUDGET_QUIET_KBPS: u16 = 60;
/// Announced maximum video budget (`kbps`) in `PeerModeAnnounce` while in `Survival`.
pub const SURVIVAL_MAX_VIDEO_KBPS: u16 = 64;
/// Maximum allowed incoming control payload size on `rudis.lowbw.v1`.
const MAX_LOWBW_CONTROL_BYTES: usize = 2048;

/// Side-effect action emitted by [`SurvivalVideoArbiter`] for execution on [`MediaEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArbiterAction {
    SetRemoteTrackSubscription {
        user_id: Uuid,
        track_sid: String,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    },
    SetTileScreenSubscription(Option<TileScreenSubscription>),
    SendRoomData {
        topic: String,
        payload: Vec<u8>,
        reliable: bool,
        destination_identities: Vec<Uuid>,
    },
    PauseLocalCamera,
    ResumeLocalCamera,
}

#[derive(Clone, Debug)]
struct PublishedRemoteTrack {
    user_id: Uuid,
    source: RemoteTrackKind,
    track_sid: String,
    publish_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrackSubState {
    subscribed: bool,
    quality: Option<RemoteVideoQuality>,
    disable_fec: bool,
}

/// Manages remote video/audio track subscriptions and tiled screen-share signaling in `Survival`.
#[derive(Debug)]
pub struct SurvivalVideoArbiter {
    effective_mode: EffectiveNetworkMode,
    probe_pending: bool,
    status: SurvivalVideoStatus,
    screen_audio_override: bool,
    local_camera_wanted: bool,
    local_camera_auto_paused: bool,
    announced_survival: bool,
    suspended_for_voice: bool,
    high_loss_since: Option<Instant>,
    resume_stable_since: Option<Instant>,
    pinned_user: Option<Uuid>,
    current_webcam_user: Option<Uuid>,
    last_webcam_switch_at: Option<Instant>,
    active_speakers: Vec<Uuid>,
    active_tile_sub: Option<TileScreenSubscription>,
    next_publish_seq: u64,
    remote_tracks: HashMap<String, PublishedRemoteTrack>,
    track_subs: HashMap<String, TrackSubState>,
    peer_modes: HashMap<Uuid, (EffectiveNetworkMode, u16)>,
}

impl Default for SurvivalVideoArbiter {
    fn default() -> Self {
        Self::new()
    }
}

impl SurvivalVideoArbiter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            effective_mode: EffectiveNetworkMode::Normal,
            probe_pending: false,
            status: SurvivalVideoStatus::Inactive,
            screen_audio_override: false,
            local_camera_wanted: false,
            local_camera_auto_paused: false,
            announced_survival: false,
            suspended_for_voice: false,
            high_loss_since: None,
            resume_stable_since: None,
            pinned_user: None,
            current_webcam_user: None,
            last_webcam_switch_at: None,
            active_speakers: Vec::new(),
            active_tile_sub: None,
            next_publish_seq: 0,
            remote_tracks: HashMap::new(),
            track_subs: HashMap::new(),
            peer_modes: HashMap::new(),
        }
    }

    #[must_use]
    pub const fn status(&self) -> SurvivalVideoStatus {
        self.status
    }

    #[must_use]
    pub const fn screen_audio_override(&self) -> bool {
        self.screen_audio_override
    }

    #[must_use]
    pub const fn is_local_camera_auto_paused(&self) -> bool {
        self.local_camera_auto_paused
    }

    #[must_use]
    pub fn peer_modes(&self) -> &HashMap<Uuid, (EffectiveNetworkMode, u16)> {
        &self.peer_modes
    }

    #[must_use]
    pub fn has_any_remote_video(&self) -> bool {
        self.remote_tracks.values().any(|t| {
            matches!(
                t.source,
                RemoteTrackKind::Camera | RemoteTrackKind::ScreenShare
            )
        })
    }

    #[must_use]
    pub fn has_active_speech(&self) -> bool {
        !self.active_speakers.is_empty()
    }

    /// Tracks whether the user wants their local camera enabled (used for auto-pause/resume).
    pub fn set_local_camera_wanted(&mut self, wanted: bool) {
        self.local_camera_wanted = wanted;
        if !wanted {
            self.local_camera_auto_paused = false;
        }
    }

    /// Resets all per-call inventory and state when leaving or ending a call.
    pub fn reset_call(&mut self) {
        self.status = SurvivalVideoStatus::Inactive;
        self.screen_audio_override = false;
        self.local_camera_wanted = false;
        self.local_camera_auto_paused = false;
        self.announced_survival = false;
        self.suspended_for_voice = false;
        self.high_loss_since = None;
        self.resume_stable_since = None;
        self.pinned_user = None;
        self.current_webcam_user = None;
        self.last_webcam_switch_at = None;
        self.active_speakers.clear();
        self.active_tile_sub = None;
        self.remote_tracks.clear();
        self.track_subs.clear();
        self.peer_modes.clear();
    }

    /// Applies actions produced by this arbiter directly to a [`MediaEngine`].
    pub fn apply_actions(
        &self,
        actions: &[ArbiterAction],
        media: &dyn MediaEngine,
        camera_device: Option<DeviceId>,
    ) {
        for action in actions {
            match action {
                ArbiterAction::SetRemoteTrackSubscription {
                    user_id,
                    track_sid,
                    subscribed,
                    quality,
                    disable_fec,
                } => {
                    let _ = media.set_remote_track_subscription(
                        *user_id,
                        track_sid,
                        *subscribed,
                        *quality,
                        *disable_fec,
                    );
                }
                ArbiterAction::SetTileScreenSubscription(sub) => {
                    let _ = media.set_tile_screen_subscription(sub.clone());
                }
                ArbiterAction::SendRoomData {
                    topic,
                    payload,
                    reliable,
                    destination_identities,
                } => {
                    let _ = media.send_room_data(
                        topic,
                        payload.clone(),
                        *reliable,
                        destination_identities.clone(),
                    );
                }
                ArbiterAction::PauseLocalCamera => {
                    let _ = media.set_camera_enabled(false, camera_device.clone());
                }
                ArbiterAction::ResumeLocalCamera => {
                    let _ = media.set_camera_enabled(true, camera_device.clone());
                }
            }
        }
    }

    /// Switches the active `(effective_mode, probe_pending)` state.
    pub fn set_mode(
        &mut self,
        mode: EffectiveNetworkMode,
        probe_pending: bool,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        let was_normal = self.effective_mode == EffectiveNetworkMode::Normal && !self.probe_pending;
        let is_normal = mode == EffectiveNetworkMode::Normal && !probe_pending;

        self.effective_mode = mode;
        self.probe_pending = probe_pending;

        if was_normal && is_normal {
            // Zero Degradation: staying in Normal emits zero actions.
            self.status = SurvivalVideoStatus::Inactive;
            return Vec::new();
        }

        let mut actions = Vec::new();
        if is_normal {
            // Transitioning from Probe or Survival back to Normal: restore everything cleanly.
            self.suspended_for_voice = false;
            self.high_loss_since = None;
            self.resume_stable_since = None;
            self.current_webcam_user = None;
            self.last_webcam_switch_at = None;
            self.status = SurvivalVideoStatus::Inactive;

            if let Some(old_sub) = self.active_tile_sub.take() {
                actions.push(ArbiterAction::SetTileScreenSubscription(None));
                push_control_message(
                    &mut actions,
                    &LowBwControlMessage::StopScreenTiles {
                        target_user_id: old_sub.sharer_id,
                    },
                    vec![old_sub.sharer_id],
                );
            }

            if self.announced_survival {
                self.announced_survival = false;
                push_control_message(
                    &mut actions,
                    &LowBwControlMessage::PeerModeAnnounce {
                        mode: EffectiveNetworkMode::Normal,
                        max_video_kbps: 0,
                    },
                    Vec::new(),
                );
            }

            // Restore all published tracks to Normal (High quality, FEC enabled, audio subscribed).
            let mut tracks: Vec<PublishedRemoteTrack> =
                self.remote_tracks.values().cloned().collect();
            tracks.sort_by_key(|t| t.publish_seq);
            for track in tracks {
                let desired = match track.source {
                    RemoteTrackKind::Microphone | RemoteTrackKind::ScreenShareAudio => {
                        TrackSubState {
                            subscribed: true,
                            quality: None,
                            disable_fec: false,
                        }
                    }
                    RemoteTrackKind::Camera | RemoteTrackKind::ScreenShare => TrackSubState {
                        subscribed: true,
                        quality: Some(RemoteVideoQuality::High),
                        disable_fec: false,
                    },
                };
                self.apply_track_sub(&track, desired, &mut actions);
            }

            if self.local_camera_auto_paused {
                self.local_camera_auto_paused = false;
                if self.local_camera_wanted {
                    actions.push(ArbiterAction::ResumeLocalCamera);
                }
            }
            return actions;
        }

        if probe_pending {
            // Probe phase: subscribe only to Microphone tracks; no video, no PeerModeAnnounce.
            self.status = SurvivalVideoStatus::Inactive;
            self.reconcile_probe(&mut actions);
            return actions;
        }

        // Entering or continuing active Survival mode.
        if !self.announced_survival {
            self.announced_survival = true;
            push_control_message(
                &mut actions,
                &LowBwControlMessage::PeerModeAnnounce {
                    mode: EffectiveNetworkMode::Survival,
                    max_video_kbps: SURVIVAL_MAX_VIDEO_KBPS,
                },
                Vec::new(),
            );
        }
        self.reconcile_survival(now, &mut actions);
        actions
    }

    /// Re-announces `PeerModeAnnounce` and active `WantScreenTiles`, and resets cached
    /// track subscription state so tracks are re-subscribed after LiveKit reconnect.
    pub fn on_reconnected(&mut self) -> Vec<ArbiterAction> {
        self.track_subs.clear();
        if self.effective_mode == EffectiveNetworkMode::Normal && !self.probe_pending {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if self.probe_pending {
            self.reconcile_probe(&mut actions);
            return actions;
        }
        self.announced_survival = true;
        push_control_message(
            &mut actions,
            &LowBwControlMessage::PeerModeAnnounce {
                mode: EffectiveNetworkMode::Survival,
                max_video_kbps: SURVIVAL_MAX_VIDEO_KBPS,
            },
            Vec::new(),
        );
        if let Some(sub) = &self.active_tile_sub {
            push_control_message(
                &mut actions,
                &LowBwControlMessage::WantScreenTiles {
                    target_user_id: sub.sharer_id,
                    max_w: sub.max_w,
                    max_h: sub.max_h,
                    budget_kbps: sub.budget_kbps,
                },
                vec![sub.sharer_id],
            );
        }
        self.reconcile_survival(Instant::now(), &mut actions);
        actions
    }

    /// Records a newly published remote track in the call inventory.
    pub fn on_remote_track_published(
        &mut self,
        user_id: Uuid,
        source: RemoteTrackKind,
        track_sid: String,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        if track_sid.trim().is_empty() || user_id.is_nil() {
            return Vec::new();
        }
        self.next_publish_seq = self.next_publish_seq.saturating_add(1);
        let seq = self.next_publish_seq;
        // Clear any stale cached subscription state for this SID so a re-published track
        // (e.g. from `emitRemoteParticipantsInventory` after reconnect) always emits
        // `SetRemoteTrackSubscription`.
        self.track_subs.remove(&track_sid);
        self.remote_tracks.insert(
            track_sid.clone(),
            PublishedRemoteTrack {
                user_id,
                source,
                track_sid,
                publish_seq: seq,
            },
        );
        self.reconcile_current_mode(now)
    }

    /// Removes an unpublished remote track from the call inventory.
    pub fn on_remote_track_unpublished(
        &mut self,
        _user_id: Uuid,
        _source: RemoteTrackKind,
        track_sid: &str,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        if track_sid.trim().is_empty() {
            return Vec::new();
        }
        self.remote_tracks.remove(track_sid);
        self.track_subs.remove(track_sid);
        self.reconcile_current_mode(now)
    }

    /// Cleans up all tracks, speaker/pin state, and peer mode for a disconnected participant.
    pub fn on_participant_disconnected(
        &mut self,
        user_id: Uuid,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        if user_id.is_nil() {
            return Vec::new();
        }
        let mut removed_sids = Vec::new();
        self.remote_tracks.retain(|sid, track| {
            if track.user_id == user_id {
                removed_sids.push(sid.clone());
                false
            } else {
                true
            }
        });
        for sid in &removed_sids {
            self.track_subs.remove(sid);
        }
        self.peer_modes.remove(&user_id);
        self.active_speakers.retain(|&u| u != user_id);
        if self.pinned_user == Some(user_id) {
            self.pinned_user = None;
        }
        if self.current_webcam_user == Some(user_id) {
            self.current_webcam_user = None;
            self.last_webcam_switch_at = None;
        }

        if self.effective_mode == EffectiveNetworkMode::Normal && !self.probe_pending {
            return Vec::new();
        }

        let mut actions = Vec::new();
        if self
            .active_tile_sub
            .as_ref()
            .is_some_and(|sub| sub.sharer_id == user_id)
        {
            self.active_tile_sub = None;
            actions.push(ArbiterAction::SetTileScreenSubscription(None));
        }
        if !self.probe_pending {
            self.reconcile_survival(now, &mut actions);
        }
        actions
    }

    /// Updates active speaker list and reconciles webcam selection / tile budget.
    pub fn on_speaking_changed(
        &mut self,
        user_id: Uuid,
        speaking: bool,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        self.active_speakers.retain(|&u| u != user_id);
        if speaking {
            self.active_speakers.insert(0, user_id);
        }
        if self.effective_mode == EffectiveNetworkMode::Normal || self.probe_pending {
            return Vec::new();
        }
        let mut actions = Vec::new();
        self.reconcile_survival(now, &mut actions);
        actions
    }

    /// Sets or clears the pinned remote participant (highest webcam priority in `Survival`).
    pub fn set_pinned_user(&mut self, user_id: Option<Uuid>, now: Instant) -> Vec<ArbiterAction> {
        self.pinned_user = user_id;
        if self.effective_mode == EffectiveNetworkMode::Normal || self.probe_pending {
            return Vec::new();
        }
        let mut actions = Vec::new();
        self.reconcile_survival(now, &mut actions);
        actions
    }

    /// Enables or disables manual override for `ScreenShareAudio` subscription in `Survival`.
    pub fn set_screen_audio_override(&mut self, enabled: bool, now: Instant) -> Vec<ArbiterAction> {
        self.screen_audio_override = enabled;
        if self.effective_mode == EffectiveNetworkMode::Normal || self.probe_pending {
            return Vec::new();
        }
        let mut actions = Vec::new();
        self.reconcile_survival(now, &mut actions);
        actions
    }

    /// Evaluates RTC quality for `SuspendedForVoice` trigger (`< 45 kbps` or `loss >= 10%` for 3s)
    /// and `8s` stable auto-resume.
    pub fn on_rtc_quality(
        &mut self,
        available_incoming_bitrate_kbps: Option<u32>,
        loss_pct: f32,
        now: Instant,
    ) -> Vec<ArbiterAction> {
        if self.effective_mode != EffectiveNetworkMode::Survival || self.probe_pending {
            return Vec::new();
        }
        let sanitized_loss = if loss_pct.is_finite() {
            loss_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let low_bitrate =
            available_incoming_bitrate_kbps.is_some_and(|kbps| kbps < SUSPEND_BITRATE_KBPS);
        let high_loss = sanitized_loss >= SUSPEND_LOSS_PCT;

        let mut actions = Vec::new();
        if !self.suspended_for_voice {
            let loss_triggered = if high_loss {
                let since = *self.high_loss_since.get_or_insert(now);
                now.saturating_duration_since(since) >= SUSPEND_LOSS_HOLD
            } else {
                self.high_loss_since = None;
                false
            };
            if low_bitrate || loss_triggered {
                self.suspended_for_voice = true;
                self.high_loss_since = None;
                self.resume_stable_since = None;
                if self.local_camera_wanted && !self.local_camera_auto_paused {
                    self.local_camera_auto_paused = true;
                    actions.push(ArbiterAction::PauseLocalCamera);
                }
            }
            self.reconcile_survival(now, &mut actions);
        } else if !low_bitrate && !high_loss {
            let since = *self.resume_stable_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= RESUME_STABLE_DURATION {
                self.suspended_for_voice = false;
                self.resume_stable_since = None;
                if self.local_camera_auto_paused {
                    self.local_camera_auto_paused = false;
                    if self.local_camera_wanted {
                        actions.push(ArbiterAction::ResumeLocalCamera);
                    }
                }
                self.reconcile_survival(now, &mut actions);
            }
        } else {
            self.resume_stable_since = None;
        }
        actions
    }

    /// Processes an incoming `rudis.lowbw.v1` control packet from `sender_id`.
    pub fn on_room_data_received(&mut self, sender_id: Uuid, topic: &str, payload: &[u8]) {
        if topic != LOWBW_DATA_TOPIC
            || sender_id.is_nil()
            || payload.is_empty()
            || payload.len() > MAX_LOWBW_CONTROL_BYTES
        {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<LowBwControlMessage>(payload) else {
            tracing::debug!(
                sender_id = %sender_id,
                bytes = payload.len(),
                "ignoring invalid rudis.lowbw.v1 JSON payload"
            );
            return;
        };
        if let LowBwControlMessage::PeerModeAnnounce {
            mode,
            max_video_kbps,
        } = msg
        {
            self.peer_modes.insert(sender_id, (mode, max_video_kbps));
        }
    }

    fn reconcile_current_mode(&mut self, now: Instant) -> Vec<ArbiterAction> {
        if self.effective_mode == EffectiveNetworkMode::Normal && !self.probe_pending {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if self.probe_pending {
            self.reconcile_probe(&mut actions);
        } else {
            self.reconcile_survival(now, &mut actions);
        }
        actions
    }

    fn reconcile_probe(&mut self, actions: &mut Vec<ArbiterAction>) {
        let mut mics: Vec<PublishedRemoteTrack> = self
            .remote_tracks
            .values()
            .filter(|t| t.source == RemoteTrackKind::Microphone)
            .cloned()
            .collect();
        mics.sort_by_key(|t| t.publish_seq);
        for track in mics {
            self.apply_track_sub(
                &track,
                TrackSubState {
                    subscribed: true,
                    quality: None,
                    disable_fec: false,
                },
                actions,
            );
        }
    }

    fn reconcile_survival(&mut self, now: Instant, actions: &mut Vec<ArbiterAction>) {
        let mut tracks: Vec<PublishedRemoteTrack> = self.remote_tracks.values().cloned().collect();
        tracks.sort_by_key(|t| t.publish_seq);

        // 1. Always keep Microphone tracks subscribed; gate ScreenShareAudio by override.
        for track in &tracks {
            match track.source {
                RemoteTrackKind::Microphone => {
                    self.apply_track_sub(
                        track,
                        TrackSubState {
                            subscribed: true,
                            quality: None,
                            disable_fec: false,
                        },
                        actions,
                    );
                }
                RemoteTrackKind::ScreenShareAudio => {
                    self.apply_track_sub(
                        track,
                        TrackSubState {
                            subscribed: self.screen_audio_override,
                            quality: None,
                            disable_fec: false,
                        },
                        actions,
                    );
                }
                RemoteTrackKind::Camera | RemoteTrackKind::ScreenShare => {}
            }
        }

        // 2. If suspended for voice, stop tiles and unsubscribe all video tracks.
        if self.suspended_for_voice {
            self.status = SurvivalVideoStatus::SuspendedForVoice;
            if let Some(old_sub) = self.active_tile_sub.take() {
                actions.push(ArbiterAction::SetTileScreenSubscription(None));
                push_control_message(
                    actions,
                    &LowBwControlMessage::StopScreenTiles {
                        target_user_id: old_sub.sharer_id,
                    },
                    vec![old_sub.sharer_id],
                );
            }
            for track in &tracks {
                if matches!(
                    track.source,
                    RemoteTrackKind::Camera | RemoteTrackKind::ScreenShare
                ) {
                    self.apply_track_sub(
                        track,
                        TrackSubState {
                            subscribed: false,
                            quality: None,
                            disable_fec: true,
                        },
                        actions,
                    );
                }
            }
            return;
        }

        // 3. Priority 1: Remote ScreenShare -> tiled screen stream, all webcams + raw screen unsub.
        let screen_sharer = self.pick_screen_sharer(&tracks);
        if let Some(sharer_id) = screen_sharer {
            self.status = SurvivalVideoStatus::TileScreen;
            for track in &tracks {
                if matches!(
                    track.source,
                    RemoteTrackKind::Camera | RemoteTrackKind::ScreenShare
                ) {
                    self.apply_track_sub(
                        track,
                        TrackSubState {
                            subscribed: false,
                            quality: None,
                            disable_fec: true,
                        },
                        actions,
                    );
                }
            }
            let budget_kbps = if self.active_speakers.is_empty() {
                TILE_BUDGET_QUIET_KBPS
            } else {
                TILE_BUDGET_SPEAKING_KBPS
            };
            let desired_sub = TileScreenSubscription {
                sharer_id,
                max_w: DEFAULT_TILE_MAX_W,
                max_h: DEFAULT_TILE_MAX_H,
                budget_kbps,
            };
            if self.active_tile_sub.as_ref() != Some(&desired_sub) {
                if let Some(old_sub) = self.active_tile_sub.take()
                    && old_sub.sharer_id != sharer_id
                {
                    push_control_message(
                        actions,
                        &LowBwControlMessage::StopScreenTiles {
                            target_user_id: old_sub.sharer_id,
                        },
                        vec![old_sub.sharer_id],
                    );
                }
                self.active_tile_sub = Some(desired_sub.clone());
                actions.push(ArbiterAction::SetTileScreenSubscription(Some(
                    desired_sub.clone(),
                )));
                push_control_message(
                    actions,
                    &LowBwControlMessage::WantScreenTiles {
                        target_user_id: desired_sub.sharer_id,
                        max_w: desired_sub.max_w,
                        max_h: desired_sub.max_h,
                        budget_kbps: desired_sub.budget_kbps,
                    },
                    vec![desired_sub.sharer_id],
                );
            }
            return;
        }

        // No remote screen share active: stop any active tile stream.
        if let Some(old_sub) = self.active_tile_sub.take() {
            actions.push(ArbiterAction::SetTileScreenSubscription(None));
            push_control_message(
                actions,
                &LowBwControlMessage::StopScreenTiles {
                    target_user_id: old_sub.sharer_id,
                },
                vec![old_sub.sharer_id],
            );
        }

        // 4. Priority 2: Single remote webcam (pinned -> active speaker 3s hysteresis -> first).
        let selected_user = self.pick_webcam_user(&tracks, now);
        self.status = match selected_user {
            Some(uid) => SurvivalVideoStatus::SingleWebcam(uid),
            None => SurvivalVideoStatus::Inactive,
        };
        for track in &tracks {
            if track.source == RemoteTrackKind::Camera {
                let desired = if Some(track.user_id) == selected_user {
                    TrackSubState {
                        subscribed: true,
                        quality: Some(RemoteVideoQuality::Low),
                        disable_fec: true,
                    }
                } else {
                    TrackSubState {
                        subscribed: false,
                        quality: None,
                        disable_fec: true,
                    }
                };
                self.apply_track_sub(track, desired, actions);
            }
        }
    }

    fn pick_screen_sharer(&self, sorted_tracks: &[PublishedRemoteTrack]) -> Option<Uuid> {
        if let Some(pinned) = self.pinned_user
            && sorted_tracks
                .iter()
                .any(|t| t.source == RemoteTrackKind::ScreenShare && t.user_id == pinned)
        {
            return Some(pinned);
        }
        sorted_tracks
            .iter()
            .find(|t| t.source == RemoteTrackKind::ScreenShare)
            .map(|t| t.user_id)
    }

    fn pick_webcam_user(
        &mut self,
        sorted_tracks: &[PublishedRemoteTrack],
        now: Instant,
    ) -> Option<Uuid> {
        let has_camera = |uid: Uuid| {
            sorted_tracks
                .iter()
                .any(|t| t.source == RemoteTrackKind::Camera && t.user_id == uid)
        };

        // 1. Pinned user takes immediate priority.
        if let Some(pinned) = self.pinned_user
            && has_camera(pinned)
        {
            if self.current_webcam_user != Some(pinned) {
                self.current_webcam_user = Some(pinned);
                self.last_webcam_switch_at = Some(now);
            }
            return Some(pinned);
        }

        let current_valid = self.current_webcam_user.filter(|&uid| has_camera(uid));

        // 2. Active speaker with 3s hysteresis.
        if let Some(&speaker) = self.active_speakers.iter().find(|&&uid| has_camera(uid)) {
            match current_valid {
                Some(cur) if cur == speaker => return Some(cur),
                Some(cur) => {
                    let can_switch = self.last_webcam_switch_at.is_none_or(|switched_at| {
                        now.saturating_duration_since(switched_at) >= SPEAKER_HYSTERESIS
                    });
                    if can_switch {
                        self.current_webcam_user = Some(speaker);
                        self.last_webcam_switch_at = Some(now);
                        return Some(speaker);
                    }
                    return Some(cur);
                }
                None => {
                    self.current_webcam_user = Some(speaker);
                    self.last_webcam_switch_at = Some(now);
                    return Some(speaker);
                }
            }
        }

        // 3. Keep current valid webcam, or fall back to first published camera.
        if let Some(cur) = current_valid {
            return Some(cur);
        }
        let first = sorted_tracks
            .iter()
            .find(|t| t.source == RemoteTrackKind::Camera)
            .map(|t| t.user_id);
        self.current_webcam_user = first;
        self.last_webcam_switch_at = first.map(|_| now);
        first
    }

    fn apply_track_sub(
        &mut self,
        track: &PublishedRemoteTrack,
        desired: TrackSubState,
        actions: &mut Vec<ArbiterAction>,
    ) {
        if self.track_subs.get(&track.track_sid) == Some(&desired) {
            return;
        }
        self.track_subs.insert(track.track_sid.clone(), desired);
        actions.push(ArbiterAction::SetRemoteTrackSubscription {
            user_id: track.user_id,
            track_sid: track.track_sid.clone(),
            subscribed: desired.subscribed,
            quality: desired.quality,
            disable_fec: desired.disable_fec,
        });
    }
}

fn push_control_message(
    actions: &mut Vec<ArbiterAction>,
    msg: &LowBwControlMessage,
    destination_identities: Vec<Uuid>,
) {
    if let Ok(payload) = serde_json::to_vec(msg) {
        actions.push(ArbiterAction::SendRoomData {
            topic: LOWBW_DATA_TOPIC.to_string(),
            payload,
            reliable: true,
            destination_identities,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_track_sub(
        actions: &[ArbiterAction],
        track_sid: &str,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    ) -> bool {
        actions.iter().any(|action| {
            matches!(
                action,
                ArbiterAction::SetRemoteTrackSubscription {
                    track_sid: sid,
                    subscribed: sub,
                    quality: q,
                    disable_fec: fec,
                    ..
                } if sid == track_sid && *sub == subscribed && *q == quality && *fec == disable_fec
            )
        })
    }

    #[test]
    fn survival_reconnect_resubscribes_existing_and_republished_audio_and_video() {
        let mut arbiter = SurvivalVideoArbiter::new();
        let peer = Uuid::new_v4();
        let now = Instant::now();

        let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, now);
        let init_audio = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Microphone,
            "TR_1".to_string(),
            now,
        );
        assert!(has_track_sub(&init_audio, "TR_1", true, None, false));

        let init_video = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Camera,
            "TR_2".to_string(),
            now,
        );
        assert!(has_track_sub(
            &init_video,
            "TR_2",
            true,
            Some(RemoteVideoQuality::Low),
            true,
        ));

        // Simulate disconnect -> reconnect (auto_subscribe = false): cached track_subs must be
        // cleared and known tracks re-subscribed immediately.
        let reconnect_actions = arbiter.on_reconnected();
        assert!(has_track_sub(&reconnect_actions, "TR_1", true, None, false));
        assert!(has_track_sub(
            &reconnect_actions,
            "TR_2",
            true,
            Some(RemoteVideoQuality::Low),
            true,
        ));

        // Simulate `emitRemoteParticipantsInventory` re-emitting RemoteTrackPublished with the
        // same track SIDs after reconnect: arbiter must emit SetRemoteTrackSubscription again.
        let repub_audio = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Microphone,
            "TR_1".to_string(),
            now,
        );
        assert!(has_track_sub(&repub_audio, "TR_1", true, None, false));

        let repub_video = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Camera,
            "TR_2".to_string(),
            now,
        );
        assert!(has_track_sub(
            &repub_video,
            "TR_2",
            true,
            Some(RemoteVideoQuality::Low),
            true,
        ));
    }

    #[test]
    fn probe_reconnect_resubscribes_microphone_without_survival_announce() {
        let mut arbiter = SurvivalVideoArbiter::new();
        let peer = Uuid::new_v4();
        let now = Instant::now();

        let _ = arbiter.set_mode(EffectiveNetworkMode::Normal, true, now);
        let init_audio = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Microphone,
            "TR_1".to_string(),
            now,
        );
        assert!(has_track_sub(&init_audio, "TR_1", true, None, false));
        let init_video = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Camera,
            "TR_2".to_string(),
            now,
        );
        assert!(init_video.is_empty());

        let reconnect_actions = arbiter.on_reconnected();
        assert!(has_track_sub(&reconnect_actions, "TR_1", true, None, false));
        assert!(
            !reconnect_actions
                .iter()
                .any(|a| matches!(a, ArbiterAction::SendRoomData { .. }))
        );
        assert!(!has_track_sub(
            &reconnect_actions,
            "TR_2",
            true,
            Some(RemoteVideoQuality::Low),
            true,
        ));

        let repub_audio = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Microphone,
            "TR_1".to_string(),
            now,
        );
        assert!(has_track_sub(&repub_audio, "TR_1", true, None, false));
    }

    #[test]
    fn normal_reconnect_emits_zero_actions_and_preserves_later_survival_transition() {
        let mut arbiter = SurvivalVideoArbiter::new();
        let peer = Uuid::new_v4();
        let now = Instant::now();

        let _ = arbiter.set_mode(EffectiveNetworkMode::Normal, false, now);
        let _ = arbiter.on_remote_track_published(
            peer,
            RemoteTrackKind::Microphone,
            "TR_1".to_string(),
            now,
        );

        assert!(arbiter.on_reconnected().is_empty());

        let survival_actions = arbiter.set_mode(EffectiveNetworkMode::Survival, false, now);
        assert!(has_track_sub(&survival_actions, "TR_1", true, None, false));
    }

    fn tile_control_messages(actions: &[ArbiterAction]) -> Vec<(LowBwControlMessage, Vec<Uuid>)> {
        actions
            .iter()
            .filter_map(|action| match action {
                ArbiterAction::SendRoomData {
                    topic,
                    payload,
                    destination_identities,
                    ..
                } if topic == LOWBW_DATA_TOPIC => {
                    let msg: LowBwControlMessage =
                        serde_json::from_slice(payload).expect("valid lowbw control JSON");
                    matches!(
                        msg,
                        LowBwControlMessage::WantScreenTiles { .. }
                            | LowBwControlMessage::StopScreenTiles { .. }
                    )
                    .then_some((msg, destination_identities.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tile_subscription_emits_single_control_packet_per_transition_and_reconnect() {
        let mut arbiter = SurvivalVideoArbiter::new();
        let sharer_a = Uuid::new_v4();
        let sharer_b = Uuid::new_v4();
        let now = Instant::now();

        let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, now);

        // Initial subscribe emits exactly one WantScreenTiles to sharer_a.
        let sub_actions = arbiter.on_remote_track_published(
            sharer_a,
            RemoteTrackKind::ScreenShare,
            "TR_S1".to_string(),
            now,
        );
        let sub_msgs = tile_control_messages(&sub_actions);
        assert_eq!(sub_msgs.len(), 1);
        assert!(matches!(
            sub_msgs[0].0,
            LowBwControlMessage::WantScreenTiles { target_user_id, .. }
                if target_user_id == sharer_a
        ));
        assert_eq!(sub_msgs[0].1, vec![sharer_a]);

        // Repeated call with the same target emits zero Want/Stop packets.
        let repeat_actions = arbiter.set_pinned_user(Some(sharer_a), now);
        assert!(tile_control_messages(&repeat_actions).is_empty());

        // Reconnect emits exactly one WantScreenTiles; inventory re-publish emits zero.
        let reconnect_actions = arbiter.on_reconnected();
        let reconnect_msgs = tile_control_messages(&reconnect_actions);
        assert_eq!(reconnect_msgs.len(), 1);
        assert!(matches!(
            reconnect_msgs[0].0,
            LowBwControlMessage::WantScreenTiles { target_user_id, .. }
                if target_user_id == sharer_a
        ));
        assert_eq!(reconnect_msgs[0].1, vec![sharer_a]);
        let repub_actions = arbiter.on_remote_track_published(
            sharer_a,
            RemoteTrackKind::ScreenShare,
            "TR_S1".to_string(),
            now,
        );
        assert!(tile_control_messages(&repub_actions).is_empty());

        // Publishing a second sharer while sharer_a is pinned does not switch or re-send.
        let second_pub = arbiter.on_remote_track_published(
            sharer_b,
            RemoteTrackKind::ScreenShare,
            "TR_S2".to_string(),
            now,
        );
        assert!(tile_control_messages(&second_pub).is_empty());

        // Switching target emits StopScreenTiles(sharer_a) + WantScreenTiles(sharer_b) once each.
        let switch_actions = arbiter.set_pinned_user(Some(sharer_b), now);
        let switch_msgs = tile_control_messages(&switch_actions);
        assert_eq!(switch_msgs.len(), 2);
        assert_eq!(
            switch_msgs[0],
            (
                LowBwControlMessage::StopScreenTiles {
                    target_user_id: sharer_a,
                },
                vec![sharer_a],
            )
        );
        assert!(matches!(
            switch_msgs[1].0,
            LowBwControlMessage::WantScreenTiles { target_user_id, .. }
                if target_user_id == sharer_b
        ));
        assert_eq!(switch_msgs[1].1, vec![sharer_b]);

        // Unsubscribing on return to Normal emits exactly one StopScreenTiles(sharer_b).
        let normal_actions = arbiter.set_mode(EffectiveNetworkMode::Normal, false, now);
        let normal_msgs = tile_control_messages(&normal_actions);
        assert_eq!(normal_msgs.len(), 1);
        assert_eq!(
            normal_msgs[0],
            (
                LowBwControlMessage::StopScreenTiles {
                    target_user_id: sharer_b,
                },
                vec![sharer_b],
            )
        );
    }
}
