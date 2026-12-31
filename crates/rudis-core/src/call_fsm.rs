//! Client-side voice/video call state machine (`CallFsm`).
//!
//! Coordinates DM and group call lifecycles across REST signaling (`HttpClient`),
//! WebSocket events (`ServerWsFrame`), real-time media (`MediaEngine`), and
//! ringtone notifications (`NotificationSink`).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::Utc;
#[cfg(test)]
use rudis_proto::CallParticipantDto;
use rudis_proto::{
    ApiError, CALL_TELEMETRY_MAX_RTT_MS, CallDto, CallKind, CallStatus, CallSummaryDto, ErrorCode,
    MIC_GAIN_MAX, MIC_GAIN_MIN, ServerWsFrame, StartCallRequest, StartCallResponse,
    UpdateCallStateRequest, mic_gain_permille_to_f32, vad_tenths_to_db,
};
use tokio::time::Instant;
use uuid::Uuid;

use crate::http_client::{HttpClient, HttpError};
use crate::store::AppState;
use crate::traits::{
    CallPipelineTelemetry, JoinParams, MediaEngine, MediaEvent, NotificationSink,
    RemoteScreenState, VoiceMode,
};
#[cfg(test)]
use crate::ui_contract::CallParticipantView;
use crate::ui_contract::{
    ActiveCallState, ConnectionQuality, CoreCommand, IncomingCallState, RemoteAudioOverrideView,
};

/// Default incoming DM ringtone timeout (45 seconds, matching server reconciler §4.3.11).
pub const DEFAULT_RINGING_TIMEOUT: Duration = Duration::from_secs(45);

/// Minimum peer volume gain (`0.0` = muted).
pub const MIN_PEER_VOLUME: f32 = 0.0;

/// Maximum peer volume gain (`2.0` = +6 dB boost).
pub const MAX_PEER_VOLUME: f32 = 2.0;

/// Default unity peer volume gain used when sanitizing `NaN`.
pub const DEFAULT_PEER_VOLUME: f32 = 1.0;

/// Default unity microphone input gain.
pub const DEFAULT_MIC_GAIN: f32 = 1.0;

/// Default unity master output volume gain.
pub const DEFAULT_MASTER_OUTPUT_VOLUME: f32 = 1.0;

/// Default VAD threshold in dBFS used when sanitizing non-finite values.
pub const DEFAULT_VAD_THRESHOLD_DB: f32 = -42.0;

/// Linear RMS audio level threshold above which a participant is marked as speaking.
pub const SPEAKING_LEVEL_THRESHOLD: f32 = 0.02;

/// Hold duration after audio drops below [`SPEAKING_LEVEL_THRESHOLD`] to prevent syllable flicker.
pub const SPEAKING_HOLD_DURATION: Duration = Duration::from_millis(200);

/// Fallback retry delay after a transient token refresh failure (avoids hot loops).
const TOKEN_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Maximum consecutive recovery attempts after `worker_exited` before ending the call.
const MAX_WORKER_EXIT_RECOVERIES: u32 = 3;

/// Clamps a per-peer volume gain strictly into `0.0..=2.0`, replacing `NaN` with `1.0`.
#[must_use]
pub fn clamp_peer_volume(gain: f32) -> f32 {
    if gain.is_nan() {
        DEFAULT_PEER_VOLUME
    } else {
        gain.clamp(MIN_PEER_VOLUME, MAX_PEER_VOLUME)
    }
}

/// Sanitizes a microphone or master output gain into `0.0..=2.0`, replacing `NaN` and `±Inf` with `1.0`.
#[must_use]
pub fn sanitize_audio_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(MIC_GAIN_MIN, MIC_GAIN_MAX)
    } else {
        DEFAULT_MIC_GAIN
    }
}

/// Sanitizes a VAD threshold in dBFS, replacing non-finite values with [`DEFAULT_VAD_THRESHOLD_DB`].
#[must_use]
pub fn sanitize_vad_threshold(threshold_db: f32) -> f32 {
    if threshold_db.is_finite() {
        threshold_db.clamp(-96.0, 0.0)
    } else {
        DEFAULT_VAD_THRESHOLD_DB
    }
}

/// Configuration for [`CallFsm`] timers (overridable in tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallFsmConfig {
    /// Incoming DM ringing timeout before ringtone stops and overlay clears.
    pub ringing_timeout: Duration,
    /// Optional fixed interval for LiveKit JWT refresh (if `None`, derived from `expires_in_secs`).
    pub token_refresh_override: Option<Duration>,
}

impl Default for CallFsmConfig {
    fn default() -> Self {
        Self {
            ringing_timeout: DEFAULT_RINGING_TIMEOUT,
            token_refresh_override: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LevelVadState {
    hold_deadline: Option<Instant>,
}

/// Client-side call finite state machine enforcing single-active-call, glare resolution,
/// multidevice ringtone sync, periodic LiveKit token refresh, and media controls.
#[derive(Debug)]
pub struct CallFsm {
    config: CallFsmConfig,
    incoming_ring_deadline: Option<Instant>,
    token_refresh_deadline: Option<Instant>,
    worker_exit_recoveries: u32,
    vad_by_user: HashMap<Uuid, LevelVadState>,
    remote_screens: HashMap<Uuid, RemoteScreenState>,
    remote_screen_audio: HashSet<Uuid>,
}

impl Default for CallFsm {
    fn default() -> Self {
        Self::new()
    }
}

impl CallFsm {
    /// Creates a [`CallFsm`] with Stage 1 default timers (45s ringing timeout, ~75% JWT TTL refresh).
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(CallFsmConfig::default())
    }

    /// Creates a [`CallFsm`] with custom timer configuration.
    #[must_use]
    pub fn with_config(config: CallFsmConfig) -> Self {
        Self {
            config,
            incoming_ring_deadline: None,
            token_refresh_deadline: None,
            worker_exit_recoveries: 0,
            vad_by_user: HashMap::new(),
            remote_screens: HashMap::new(),
            remote_screen_audio: HashSet::new(),
        }
    }

    /// Returns the active incoming DM ringing timeout deadline, if an incoming call is ringing.
    #[must_use]
    pub const fn incoming_ring_deadline(&self) -> Option<Instant> {
        self.incoming_ring_deadline
    }

    /// Returns the next LiveKit JWT refresh deadline, active strictly while in a call.
    #[must_use]
    pub const fn token_refresh_deadline(&self) -> Option<Instant> {
        self.token_refresh_deadline
    }

    /// Returns the earliest speaking-hold expiration deadline among active call participants.
    #[must_use]
    pub fn speaking_hold_deadline(&self) -> Option<Instant> {
        self.vad_by_user
            .values()
            .filter_map(|v| v.hold_deadline)
            .min()
    }

    /// Clears `speaking` for any participant whose level-VAD hold window has expired.
    ///
    /// Returns `true` if any participant's `speaking` state changed.
    pub fn on_speaking_hold_timeout(&mut self, state: &mut AppState) -> bool {
        let now = Instant::now();
        let mut expired_users = Vec::new();
        for (&user_id, vad) in &mut self.vad_by_user {
            if let Some(deadline) = vad.hold_deadline
                && now >= deadline
            {
                vad.hold_deadline = None;
                expired_users.push(user_id);
            }
        }
        let mut changed = false;
        for user_id in expired_users {
            if set_participant_speaking(state, user_id, false) {
                changed = true;
            }
        }
        if changed {
            state.bump_revision();
        }
        changed
    }

    /// Starts an outgoing DM or group call in `chat_id`.
    ///
    /// Enforces the single-active-call invariant (leaves any previous call first) and resolves
    /// DM glare (`409 CALL_ALREADY_EXISTS` with `active_call_id`) by automatically accepting
    /// or joining the existing call.
    pub async fn start_call(
        &mut self,
        chat_id: Uuid,
        with_video: bool,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        if let Some(existing) = state.active_call.as_ref() {
            if existing.chat_id == chat_id {
                return Ok(());
            }
            self.leave_active_call(http, media, notifications, state)
                .await;
        }

        let req = StartCallRequest { with_video };
        match http.start_call(chat_id, &req).await {
            Ok(resp) => {
                state.livekit_degraded = false;
                self.enter_call_room(resp, with_video, http, media, notifications, state)
                    .await
            }
            Err(HttpError::Api {
                status: 409,
                error:
                    ApiError {
                        code: ErrorCode::CallAlreadyExists,
                        active_call_id: Some(existing_call_id),
                        ..
                    },
            }) => {
                // DM glare or existing group call: automatically accept (DM) or join (group).
                self.clear_incoming_if_matches(existing_call_id, notifications, state);
                let is_group = state
                    .chats
                    .get(&chat_id)
                    .is_some_and(|c| c.kind == rudis_proto::ChatKind::Group);
                let glare_resp = if is_group {
                    http.join_call(existing_call_id, &req).await
                } else {
                    http.accept_call(existing_call_id, &req).await
                };
                match glare_resp {
                    Ok(resp) => {
                        state.livekit_degraded = false;
                        self.enter_call_room(resp, with_video, http, media, notifications, state)
                            .await
                    }
                    Err(err) => {
                        Err(self.record_http_error("Failed to resolve call glare", err, state))
                    }
                }
            }
            Err(err) => Err(self.record_http_error("Failed to start call", err, state)),
        }
    }

    /// Accepts an incoming DM call, leaving any previous active call first.
    pub async fn accept_call(
        &mut self,
        call_id: Uuid,
        with_video: bool,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        if let Some(existing) = state.active_call.as_ref() {
            if existing.call_id == call_id {
                self.clear_incoming_if_matches(call_id, notifications, state);
                return Ok(());
            }
            self.leave_active_call(http, media, notifications, state)
                .await;
        }

        self.clear_incoming_if_matches(call_id, notifications, state);

        let req = StartCallRequest { with_video };
        match http.accept_call(call_id, &req).await {
            Ok(resp) => {
                state.livekit_degraded = false;
                self.enter_call_room(resp, with_video, http, media, notifications, state)
                    .await
            }
            Err(err) => Err(self.record_http_error("Failed to accept call", err, state)),
        }
    }

    /// Declines an incoming DM call and stops the ringtone immediately.
    pub async fn decline_call(
        &mut self,
        call_id: Uuid,
        http: &HttpClient,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        self.clear_incoming_if_matches(call_id, notifications, state);

        match http.decline_call(call_id).await {
            Ok(()) => {
                state.bump_revision();
                Ok(())
            }
            Err(err) => Err(self.record_http_error("Failed to decline call", err, state)),
        }
    }

    /// Joins an active group call from its banner, leaving any previous active call first.
    pub async fn join_call(
        &mut self,
        call_id: Uuid,
        with_video: bool,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        if let Some(existing) = state.active_call.as_ref() {
            if existing.call_id == call_id {
                return Ok(());
            }
            self.leave_active_call(http, media, notifications, state)
                .await;
        }

        self.clear_incoming_if_matches(call_id, notifications, state);

        let req = StartCallRequest { with_video };
        match http.join_call(call_id, &req).await {
            Ok(resp) => {
                state.livekit_degraded = false;
                self.enter_call_room(resp, with_video, http, media, notifications, state)
                    .await
            }
            Err(err) => Err(self.record_http_error("Failed to join call", err, state)),
        }
    }

    /// Leaves the currently active call (`POST /calls/{id}/leave` + `MediaEngine::leave_room`).
    pub async fn leave_call(
        &mut self,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        self.leave_active_call(http, media, notifications, state)
            .await;
    }

    /// Refreshes the LiveKit Room JWT for the currently active call.
    pub async fn refresh_active_token(
        &mut self,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        self.refresh_active_token_inner(http, media, notifications, state, false)
            .await
    }

    async fn refresh_active_token_inner(
        &mut self,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
        worker_exit_already_counted: bool,
    ) -> Result<(), String> {
        let Some(call_id) = state.active_call.as_ref().map(|c| c.call_id) else {
            self.token_refresh_deadline = None;
            return Ok(());
        };

        match http.call_token(call_id).await {
            Ok(resp) => {
                state.livekit_degraded = false;
                if let Err(err) = media.refresh_token(resp.token).await {
                    let msg = format!("Failed to apply refreshed LiveKit token: {err}");
                    if self.worker_exit_recoveries > 0 {
                        if !worker_exit_already_counted {
                            self.worker_exit_recoveries =
                                self.worker_exit_recoveries.saturating_add(1);
                        }
                        if self.worker_exit_recoveries >= MAX_WORKER_EXIT_RECOVERIES {
                            self.leave_call(http, media, notifications, state).await;
                            state.status_banner =
                                Some("Media worker crashed repeatedly; call ended".to_string());
                            state.bump_revision();
                            return Err(msg);
                        }
                    }
                    state.status_banner = Some(msg.clone());
                    self.token_refresh_deadline = Some(Instant::now() + self.retry_refresh_delay());
                    state.bump_revision();
                    return Err(msg);
                }
                self.token_refresh_deadline =
                    Some(Instant::now() + self.compute_refresh_delay(resp.expires_in_secs));
                state.bump_revision();
                Ok(())
            }
            Err(err) => {
                let is_gone = err.api_code() == Some(ErrorCode::CallNotActive)
                    || err.api_code() == Some(ErrorCode::Forbidden)
                    || err.status() == Some(404)
                    || err.status() == Some(403)
                    || err.is_session_revoked();
                let msg = self.record_http_error("Call token refresh failed", err, state);
                if is_gone {
                    let _ = media.leave_room().await;
                    self.clear_active_call_local(media, notifications, state);
                } else {
                    if let Some(active) = state.active_call.as_mut() {
                        active.reconnecting = true;
                    }
                    self.token_refresh_deadline = Some(Instant::now() + self.retry_refresh_delay());
                    state.bump_revision();
                }
                Err(msg)
            }
        }
    }

    /// Handles the 45-second incoming DM ringing timeout.
    ///
    /// Returns `true` if an incoming call overlay was cleared.
    pub fn on_incoming_timeout(
        &mut self,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> bool {
        self.incoming_ring_deadline = None;
        if state.incoming_call.take().is_some() {
            notifications.stop_ringtone();
            state.bump_revision();
            true
        } else {
            false
        }
    }

    /// Reconciles active calls received in `HelloAck` (e.g. restores incoming ringing DM calls
    /// after reconnect or clears stale local active call if absent from server list).
    pub async fn on_hello_ack_calls(
        &mut self,
        active_calls: &[CallSummaryDto],
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        let my_user_id = state.me.as_ref().map(|u| u.id);

        // If our local active call is no longer present in server active_calls, leave locally.
        if let Some(active_id) = state.active_call.as_ref().map(|c| c.call_id) {
            if let Some(summary) = active_calls.iter().find(|c| c.id == active_id) {
                self.sync_active_call_from_summary(summary, state);
            } else {
                let _ = media.leave_room().await;
                self.clear_active_call_local(media, notifications, state);
            }
        }

        // If our incoming call is no longer ringing on server, stop ringtone.
        if let Some(inc_id) = state.incoming_call.as_ref().map(|c| c.call_id) {
            let still_ringing = active_calls
                .iter()
                .any(|c| c.id == inc_id && c.status == CallStatus::Ringing);
            if !still_ringing {
                self.clear_incoming_if_matches(inc_id, notifications, state);
            }
        }

        // Surface any ringing DM call initiated by another user.
        if state.incoming_call.is_none() {
            for call in active_calls {
                if call.kind == CallKind::Dm
                    && call.status == CallStatus::Ringing
                    && my_user_id.is_some_and(|me| call.started_by != me)
                    && state
                        .active_call
                        .as_ref()
                        .is_none_or(|a| a.call_id != call.id)
                {
                    self.start_incoming_ring(call, notifications, state);
                    break;
                }
            }
        }
    }

    /// Processes call-related WebSocket frames (`CallRinging`, `CallUpdated`, `CallEnded`).
    pub async fn on_ws_frame(
        &mut self,
        frame: &ServerWsFrame,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        match frame {
            ServerWsFrame::CallRinging { call } => {
                let my_user_id = state.me.as_ref().map(|u| u.id);
                if call.kind == CallKind::Dm
                    && call.status == CallStatus::Ringing
                    && my_user_id.is_some_and(|me| call.started_by != me)
                    && state
                        .active_call
                        .as_ref()
                        .is_none_or(|a| a.call_id != call.id)
                {
                    self.start_incoming_ring(call, notifications, state);
                }
            }
            ServerWsFrame::CallUpdated {
                call,
                accepted_session_id,
            } => {
                // Multidevice sync: if another session accepted the call (or status left Ringing),
                // immediately stop ringtone and hide the incoming overlay.
                if state
                    .incoming_call
                    .as_ref()
                    .is_some_and(|inc| inc.call_id == call.id)
                {
                    let accepted_elsewhere = accepted_session_id
                        .is_some_and(|sid| state.session_id.is_none_or(|mine| mine != sid));
                    if accepted_elsewhere || call.status != CallStatus::Ringing {
                        self.clear_incoming_if_matches(call.id, notifications, state);
                    }
                }

                if state
                    .active_call
                    .as_ref()
                    .is_some_and(|act| act.call_id == call.id)
                {
                    if call.status == CallStatus::Ended {
                        let _ = media.leave_room().await;
                        self.clear_active_call_local(media, notifications, state);
                    } else {
                        self.sync_active_call_from_summary(call, state);
                    }
                }
            }
            ServerWsFrame::CallEnded { call_id, .. } => {
                self.clear_incoming_if_matches(*call_id, notifications, state);
                if state
                    .active_call
                    .as_ref()
                    .is_some_and(|act| act.call_id == *call_id)
                {
                    let _ = media.leave_room().await;
                    self.clear_active_call_local(media, notifications, state);
                }
            }
            ServerWsFrame::CallPeerTelemetry {
                call_id,
                user_id,
                rtt_ms,
                vad_threshold_db_tenths,
                mic_gain_permille,
            } if state
                .active_call
                .as_ref()
                .is_some_and(|act| act.call_id == *call_id)
                && state.me.as_ref().is_none_or(|me| me.id != *user_id) =>
            {
                let valid_rtt =
                    (*rtt_ms > 0 && *rtt_ms <= CALL_TELEMETRY_MAX_RTT_MS).then_some(*rtt_ms);
                let vad_db = vad_threshold_db_tenths.and_then(vad_tenths_to_db);
                let mic_gain = mic_gain_permille.and_then(mic_gain_permille_to_f32);
                state.record_peer_telemetry_at(
                    *user_id,
                    valid_rtt,
                    vad_db,
                    mic_gain,
                    std::time::Instant::now(),
                );
            }
            ServerWsFrame::CallRemoteAudioControl {
                call_id,
                actor_user_id,
                target_user_id,
                vad_threshold_db_tenths,
                mic_gain_permille,
            } => {
                let Some(chat_id) = state
                    .active_call
                    .as_ref()
                    .filter(|act| act.call_id == *call_id)
                    .map(|act| act.chat_id)
                else {
                    return;
                };
                if state.me.as_ref().is_none_or(|me| me.id != *target_user_id) {
                    return;
                }
                let vad_db = vad_threshold_db_tenths.and_then(|tenths| {
                    let parsed = vad_tenths_to_db(tenths);
                    if parsed.is_none() {
                        tracing::warn!(
                            %call_id,
                            tenths,
                            "ignoring out-of-range remote VAD threshold override"
                        );
                    }
                    parsed
                });
                let mic_gain = mic_gain_permille.and_then(|permille| {
                    let parsed = mic_gain_permille_to_f32(permille);
                    if parsed.is_none() {
                        tracing::warn!(
                            %call_id,
                            permille,
                            "ignoring out-of-range remote mic gain override"
                        );
                    }
                    parsed
                });

                // Apply temporarily to current call media only; never mutate persisted settings
                // and never touch PushToTalk, muted, or deafened state.
                let is_vad_mode = matches!(state.settings.voice_mode, VoiceMode::Vad { .. });
                let applied_vad =
                    vad_db.filter(|_| is_vad_mode).and_then(|threshold_db| {
                        match media.set_voice_mode(VoiceMode::Vad { threshold_db }) {
                            Ok(()) => Some(threshold_db),
                            Err(err) => {
                                tracing::warn!(error = %err, "failed to apply remote VAD override");
                                None
                            }
                        }
                    });
                let applied_gain = mic_gain.and_then(|gain| match media.set_input_gain(gain) {
                    Ok(()) => Some(gain),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to apply remote mic gain override");
                        None
                    }
                });
                if applied_vad.is_none() && applied_gain.is_none() {
                    return;
                }

                let prev = state
                    .remote_audio_override
                    .as_ref()
                    .filter(|ov| ov.call_id == *call_id);
                let merged_vad = applied_vad.or_else(|| {
                    prev.and_then(|ov| ov.vad_threshold_db)
                        .filter(|_| is_vad_mode)
                });
                let merged_gain = applied_gain.or_else(|| prev.and_then(|ov| ov.mic_gain));
                let actor_display_name = resolve_actor_display_name(*actor_user_id, chat_id, state);
                state.remote_audio_override = Some(RemoteAudioOverrideView {
                    call_id: *call_id,
                    actor_user_id: *actor_user_id,
                    actor_display_name,
                    vad_threshold_db: merged_vad,
                    mic_gain: merged_gain,
                });
                state.refresh_active_call_participant_telemetry(std::time::Instant::now());
                state.bump_revision();
            }
            _ => {}
        }
    }

    /// Applies an asynchronous [`MediaEvent`] emitted by [`MediaEngine`].
    pub async fn on_media_event(
        &mut self,
        event: MediaEvent,
        http: Option<&HttpClient>,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        match event {
            MediaEvent::Connected => {
                self.worker_exit_recoveries = 0;
                if let Some(active) = state.active_call.as_mut() {
                    active.connected = true;
                    active.reconnecting = false;
                }
                state.bump_revision();
            }
            MediaEvent::Reconnecting => {
                let has_active = if let Some(active) = state.active_call.as_mut() {
                    active.connected = false;
                    active.reconnecting = true;
                    true
                } else {
                    false
                };
                state.bump_revision();
                if has_active && let Some(http_client) = http {
                    let _ = self
                        .refresh_active_token(http_client, media, notifications, state)
                        .await;
                }
            }
            MediaEvent::Disconnected { reason } => {
                self.clear_screen_share_state(state);
                let _ = self.clear_remote_audio_override_and_restore(media, state);
                if state.active_call.is_some() {
                    if reason == "local_leave" {
                        if let Some(active) = state.active_call.as_mut() {
                            active.connected = false;
                        }
                        state.bump_revision();
                        return;
                    }
                    let is_worker_exited = reason == "worker_exited";
                    if is_worker_exited {
                        if self.worker_exit_recoveries >= MAX_WORKER_EXIT_RECOVERIES {
                            if let Some(http_client) = http {
                                self.leave_call(http_client, media, notifications, state)
                                    .await;
                            } else {
                                let _ = media.leave_room().await;
                                self.clear_active_call_local(media, notifications, state);
                            }
                            state.status_banner =
                                Some("Media worker crashed repeatedly; call ended".to_string());
                            state.bump_revision();
                            return;
                        }
                        self.worker_exit_recoveries = self.worker_exit_recoveries.saturating_add(1);
                    }
                    if let Some(active) = state.active_call.as_mut() {
                        active.connected = false;
                        active.reconnecting = true;
                    }
                    state.bump_revision();
                    if let Some(http_client) = http {
                        let _ = self
                            .refresh_active_token_inner(
                                http_client,
                                media,
                                notifications,
                                state,
                                is_worker_exited,
                            )
                            .await;
                    }
                    return;
                }
                state.bump_revision();
            }
            MediaEvent::SpeakingChanged { user_id, speaking } => {
                // Use server ActiveSpeakersChanged only as a fallback when no 50ms level
                // events have been observed for this participant in the current call.
                if !self.vad_by_user.contains_key(&user_id) {
                    let is_local_muted = state.me.as_ref().is_some_and(|u| u.id == user_id)
                        && (state.local_muted
                            || state.active_call.as_ref().is_some_and(|c| c.muted));
                    let effective = speaking && !is_local_muted;
                    if set_participant_speaking(state, user_id, effective) {
                        state.bump_revision();
                    }
                }
            }
            MediaEvent::LocalMicLevel(level) => {
                let clamped = if level.is_finite() {
                    level.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                state.local_mic_level = clamped;
                if state.active_call.is_some()
                    && let Some(local_user_id) = state.me.as_ref().map(|u| u.id)
                {
                    let is_muted =
                        state.local_muted || state.active_call.as_ref().is_some_and(|c| c.muted);
                    if is_muted {
                        self.vad_by_user
                            .entry(local_user_id)
                            .and_modify(|v| v.hold_deadline = None)
                            .or_insert(LevelVadState {
                                hold_deadline: None,
                            });
                        let _ = set_participant_speaking(state, local_user_id, false);
                    } else {
                        let _ = self.apply_audio_level(
                            local_user_id,
                            clamped,
                            false,
                            Instant::now(),
                            state,
                        );
                    }
                }
                state.bump_revision();
            }
            MediaEvent::RemoteAudioLevel { user_id, level } => {
                if state.active_call.is_some() {
                    let clamped = if level.is_finite() {
                        level.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    if self.apply_audio_level(user_id, clamped, true, Instant::now(), state) {
                        state.bump_revision();
                    }
                }
            }
            MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
                screen_codec,
                screen_hw_encoder,
                screen_bitrate_kbps,
            } => {
                state.connection_quality = ConnectionQuality {
                    rtt_ms: Some(rtt_ms),
                    jitter_ms: Some(jitter_ms),
                    loss_pct: if loss_pct.is_finite() {
                        loss_pct.clamp(0.0, 100.0)
                    } else {
                        0.0
                    },
                    transport,
                    screen_codec,
                    screen_hw_encoder,
                    screen_bitrate_kbps,
                };
                state.refresh_active_call_participant_telemetry(std::time::Instant::now());
                state.bump_revision();
            }
            MediaEvent::PipelineTelemetry(mut stats) => {
                if stats.video_render_ms.is_none() {
                    stats.video_render_ms = state.call_pipeline_telemetry.video_render_ms;
                }
                state.call_pipeline_telemetry = stats;
                state.bump_revision();
            }
            MediaEvent::AudioInputSwitched(_)
            | MediaEvent::AudioOutputSwitched(_)
            | MediaEvent::ScreenSourcesUpdated { .. } => {}
            event @ (MediaEvent::ScreenShareStarted { .. }
            | MediaEvent::ScreenShareUpdated { .. }
            | MediaEvent::ScreenShareStopped { .. }
            | MediaEvent::ScreenAudioUnavailable { .. }
            | MediaEvent::RemoteScreenShareChanged { .. }
            | MediaEvent::RemoteScreenAudioChanged { .. }) => {
                self.on_screen_media_event(event, state);
            }
            MediaEvent::Error(err) => {
                state.status_banner = Some(err);
                state.bump_revision();
            }
        }
    }

    /// Toggles microphone mute, updating persistent user state, [`MediaEngine`], and
    /// `POST /calls/{id}/state` when in a call.
    pub async fn set_muted(
        &mut self,
        muted: bool,
        http: Option<&HttpClient>,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        let prev_muted = state.local_muted;
        if let Err(err) = media.set_mic_muted(muted) {
            state.status_banner = Some(format!("Failed to update mute: {err}"));
            state.bump_revision();
            return;
        }
        // Unmuting while deafened also clears deafen so audio state stays consistent.
        let mut undeafened = false;
        if !muted
            && (state.local_deafened || state.active_call.as_ref().is_some_and(|c| c.deafened))
        {
            let _ = media.set_deafened(false);
            undeafened = true;
        }
        state.local_muted = muted;
        if undeafened {
            state.local_deafened = false;
        }
        if muted {
            self.clear_local_speaking(state);
        }
        if let Some(active) = state.active_call.as_mut() {
            active.muted = muted;
            if undeafened {
                active.deafened = false;
            }
            let call_id = active.call_id;
            let req = UpdateCallStateRequest {
                muted: Some(muted),
                deafened: if undeafened { Some(false) } else { None },
                camera_on: None,
            };
            if let Some(client) = http {
                let _ = client.update_call_state(call_id, &req).await;
            }
        }
        if prev_muted != muted && state.settings.sounds_enabled {
            if muted {
                notifications.play_mute_sound();
            } else {
                notifications.play_unmute_sound();
            }
        }
        state.bump_revision();
    }

    /// Toggles deafen (which also enables mute when `deafened == true`), persisting outside calls.
    pub async fn set_deafened(
        &mut self,
        deafened: bool,
        http: Option<&HttpClient>,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        let prev_deafened = state.local_deafened;
        if let Err(err) = media.set_deafened(deafened) {
            state.status_banner = Some(format!("Failed to update deafen: {err}"));
            state.bump_revision();
            return;
        }
        state.local_deafened = deafened;
        if deafened {
            state.local_muted = true;
            self.clear_local_speaking(state);
        }
        if let Some(active) = state.active_call.as_mut() {
            active.deafened = deafened;
            if deafened {
                active.muted = true;
            }
            let call_id = active.call_id;
            let req = UpdateCallStateRequest {
                muted: if deafened { Some(true) } else { None },
                deafened: Some(deafened),
                camera_on: None,
            };
            if let Some(client) = http {
                let _ = client.update_call_state(call_id, &req).await;
            }
        }
        if prev_deafened != deafened && state.settings.sounds_enabled {
            if deafened {
                notifications.play_deafen_sound();
            } else {
                notifications.play_undeafen_sound();
            }
        }
        state.bump_revision();
    }

    /// Toggles local camera video track.
    pub async fn set_camera_enabled(
        &mut self,
        enabled: bool,
        http: Option<&HttpClient>,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        let camera = state.settings.selected_camera.clone();
        if let Err(err) = media.set_camera_enabled(enabled, camera) {
            state.status_banner = Some(format!("Failed to update camera: {err}"));
            state.bump_revision();
            return;
        }
        if let Some(active) = state.active_call.as_mut() {
            active.camera_on = enabled;
            let call_id = active.call_id;
            let req = UpdateCallStateRequest {
                muted: None,
                deafened: None,
                camera_on: Some(enabled),
            };
            if let Some(client) = http {
                let _ = client.update_call_state(call_id, &req).await;
            }
        }
        state.bump_revision();
    }

    /// Updates [`VoiceMode`] and keeps `ClientSettingsView.vad_threshold` in sync.
    pub fn set_voice_mode(
        &mut self,
        mode: VoiceMode,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        let sanitized = match mode {
            VoiceMode::Vad { threshold_db } => {
                let db = sanitize_vad_threshold(threshold_db);
                state.settings.vad_threshold = db;
                VoiceMode::Vad { threshold_db: db }
            }
            VoiceMode::PushToTalk { active } => VoiceMode::PushToTalk { active },
        };
        clear_override_vad(state);
        state.settings.voice_mode = sanitized;
        if let Err(err) = media.set_voice_mode(sanitized) {
            state.status_banner = Some(format!("Failed to update voice mode: {err}"));
        }
        state.refresh_active_call_participant_telemetry(std::time::Instant::now());
        state.bump_revision();
    }

    /// Updates `ClientSettingsView.vad_threshold` and syncs `VoiceMode::Vad` when active.
    pub fn set_vad_threshold(
        &mut self,
        threshold_db: f32,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        let db = sanitize_vad_threshold(threshold_db);
        state.settings.vad_threshold = db;
        clear_override_vad(state);
        if matches!(state.settings.voice_mode, VoiceMode::Vad { .. }) {
            let mode = VoiceMode::Vad { threshold_db: db };
            state.settings.voice_mode = mode;
            if let Err(err) = media.set_voice_mode(mode) {
                state.status_banner = Some(format!("Failed to update VAD threshold: {err}"));
            }
        }
        state.refresh_active_call_participant_telemetry(std::time::Instant::now());
        state.bump_revision();
    }

    /// Updates Push-To-Talk active state when in [`VoiceMode::PushToTalk`].
    ///
    /// Strictly a no-op when the user is in [`VoiceMode::Vad`].
    pub fn set_ptt_active(&mut self, active: bool, media: &dyn MediaEngine, state: &mut AppState) {
        if !matches!(state.settings.voice_mode, VoiceMode::PushToTalk { .. }) {
            return;
        }
        let mode = VoiceMode::PushToTalk { active };
        clear_override_vad(state);
        state.settings.voice_mode = mode;
        if let Err(err) = media.set_voice_mode(mode) {
            state.status_banner = Some(format!("Failed to update PTT state: {err}"));
        }
        state.refresh_active_call_participant_telemetry(std::time::Instant::now());
        state.bump_revision();
    }

    /// Updates local microphone input gain (`0.0..=2.0`, sanitizing `NaN`/`±Inf` to `1.0`).
    pub fn set_mic_gain(
        &mut self,
        gain: f32,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> f32 {
        let sanitized = sanitize_audio_gain(gain);
        state.settings.mic_gain = sanitized;
        clear_override_mic_gain(state);
        if let Err(err) = media.set_input_gain(sanitized) {
            state.status_banner = Some(format!("Failed to update microphone gain: {err}"));
        }
        state.refresh_active_call_participant_telemetry(std::time::Instant::now());
        state.bump_revision();
        sanitized
    }

    /// Updates master output volume (`0.0..=2.0`, sanitizing `NaN`/`±Inf` to `1.0`).
    pub fn set_master_output_volume(
        &mut self,
        gain: f32,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> f32 {
        let sanitized = sanitize_audio_gain(gain);
        state.settings.master_output_volume = sanitized;
        if let Err(err) = media.set_master_output_volume(sanitized) {
            state.status_banner = Some(format!("Failed to update master output volume: {err}"));
        }
        state.bump_revision();
        sanitized
    }

    /// Clears any active remote audio override and restores saved local VAD/gain to [`MediaEngine`].
    pub fn clear_remote_audio_override(
        &mut self,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> bool {
        let cleared = self.clear_remote_audio_override_and_restore(media, state);
        if cleared {
            state.bump_revision();
        }
        cleared
    }

    /// Sets per-peer playback volume gain, strictly clamped to `0.0..=2.0`.
    /// When `user_id` refers to the local user, routes to [`Self::set_mic_gain`] instead of
    /// writing into `peer_volumes` or calling `media.set_peer_volume`.
    pub fn set_peer_volume(
        &mut self,
        user_id: Uuid,
        gain: f32,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> f32 {
        if state.me.as_ref().is_some_and(|me| me.id == user_id) {
            return self.set_mic_gain(gain, media, state);
        }
        let clamped = clamp_peer_volume(gain);
        state.settings.peer_volumes.insert(user_id, clamped);
        if let Some(active) = state.active_call.as_mut() {
            for participant in &mut active.participants {
                if participant.user_id == user_id {
                    participant.local_volume = clamped;
                }
            }
        }
        if let Err(err) = media.set_peer_volume(user_id, clamped) {
            state.status_banner = Some(format!("Failed to set peer volume: {err}"));
        }
        state.bump_revision();
        clamped
    }

    /// Immediately terminates any local call/ringtone state (used on logout / `SessionRevoked`).
    pub async fn force_reset(
        &mut self,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        self.incoming_ring_deadline = None;
        self.token_refresh_deadline = None;
        self.worker_exit_recoveries = 0;
        self.vad_by_user.clear();
        self.remote_screens.clear();
        self.remote_screen_audio.clear();

        if state.incoming_call.take().is_some() {
            notifications.stop_ringtone();
        }
        if state.active_call.take().is_some() {
            let _ = media.leave_room().await;
        }
        reset_ptt_if_active(state, media);
        let _ = self.clear_remote_audio_override_and_restore(media, state);
        let _ = media.stop_mic_test();
        let _ = media.stop_camera_preview();
        state.mic_test_active = false;
        state.camera_preview_active = false;
        state.local_mic_level = 0.0;
        state.connection_quality = ConnectionQuality::default();
        state.call_pipeline_telemetry = CallPipelineTelemetry::default();
        state.peer_telemetry.clear();
        state.bump_revision();
    }

    /// Dispatches call & voice/video [`CoreCommand`] variants.
    ///
    /// Returns `true` when client settings changed and should be persisted to [`StateStorage`].
    pub async fn dispatch_command(
        &mut self,
        command: CoreCommand,
        http: Option<&HttpClient>,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> bool {
        match command {
            CoreCommand::StartCall {
                chat_id,
                with_video,
            } => {
                if let Some(client) = http {
                    let _ = self
                        .start_call(chat_id, with_video, client, media, notifications, state)
                        .await;
                } else {
                    state.status_banner = Some("Not authenticated".to_string());
                    state.bump_revision();
                }
                false
            }
            CoreCommand::AcceptCall {
                call_id,
                with_video,
            } => {
                if let Some(client) = http {
                    let _ = self
                        .accept_call(call_id, with_video, client, media, notifications, state)
                        .await;
                } else {
                    state.status_banner = Some("Not authenticated".to_string());
                    state.bump_revision();
                }
                false
            }
            CoreCommand::DeclineCall { call_id } => {
                if let Some(client) = http {
                    let _ = self
                        .decline_call(call_id, client, notifications, state)
                        .await;
                } else {
                    state.status_banner = Some("Not authenticated".to_string());
                    state.bump_revision();
                }
                false
            }
            CoreCommand::JoinCall {
                call_id,
                with_video,
            } => {
                if let Some(client) = http {
                    let _ = self
                        .join_call(call_id, with_video, client, media, notifications, state)
                        .await;
                } else {
                    state.status_banner = Some("Not authenticated".to_string());
                    state.bump_revision();
                }
                false
            }
            CoreCommand::LeaveCall => {
                if let Some(client) = http {
                    self.leave_call(client, media, notifications, state).await;
                } else {
                    self.force_reset(media, notifications, state).await;
                }
                false
            }
            CoreCommand::SetMuted(muted) => {
                self.set_muted(muted, http, media, notifications, state)
                    .await;
                false
            }
            CoreCommand::SetDeafened(deafened) => {
                self.set_deafened(deafened, http, media, notifications, state)
                    .await;
                false
            }
            CoreCommand::SetCameraEnabled(enabled) => {
                self.set_camera_enabled(enabled, http, media, state).await;
                false
            }
            CoreCommand::SetVoiceMode(mode) => {
                self.set_voice_mode(mode, media, state);
                true
            }
            CoreCommand::SetVadThreshold(threshold_db) => {
                self.set_vad_threshold(threshold_db, media, state);
                true
            }
            CoreCommand::SetPttActive(active) => {
                self.set_ptt_active(active, media, state);
                false
            }
            CoreCommand::SetMicGain(gain) => {
                self.set_mic_gain(gain, media, state);
                true
            }
            CoreCommand::SetMasterOutputVolume(gain) => {
                self.set_master_output_volume(gain, media, state);
                true
            }
            CoreCommand::SetPeerVolume { user_id, gain } => {
                self.set_peer_volume(user_id, gain, media, state);
                true
            }
            CoreCommand::StartScreenShare(_)
            | CoreCommand::UpdateScreenShare { .. }
            | CoreCommand::StopScreenShare
            | CoreCommand::DismissScreenAudioWarning
            | CoreCommand::SetScreenShareVolume { .. }
            | CoreCommand::ForcePttRelease => self.dispatch_screen_command(command, media, state),
            CoreCommand::ClearRemoteAudioOverride => {
                self.clear_remote_audio_override(media, state);
                false
            }
            _ => false,
        }
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    async fn leave_active_call(
        &mut self,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        self.worker_exit_recoveries = 0;
        self.vad_by_user.clear();
        self.remote_screens.clear();
        self.remote_screen_audio.clear();
        let Some(active) = state.active_call.take() else {
            self.token_refresh_deadline = None;
            reset_ptt_if_active(state, media);
            return;
        };
        self.token_refresh_deadline = None;
        let _ = media.leave_room().await;
        reset_ptt_if_active(state, media);
        let _ = self.clear_remote_audio_override_and_restore(media, state);
        let _ = http.leave_call(active.call_id).await;
        state.local_mic_level = 0.0;
        state.connection_quality = ConnectionQuality::default();
        state.call_pipeline_telemetry = CallPipelineTelemetry::default();
        state.peer_telemetry.clear();
        if state.settings.sounds_enabled {
            notifications.play_call_leave_sound();
        }
        state.bump_revision();
    }

    async fn enter_call_room(
        &mut self,
        resp: StartCallResponse,
        with_video: bool,
        http: &HttpClient,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) -> Result<(), String> {
        let Some(local_user_id) = state.me.as_ref().map(|u| u.id) else {
            let msg = "Cannot join call without authenticated user".to_string();
            state.status_banner = Some(msg.clone());
            state.bump_revision();
            return Err(msg);
        };

        self.clear_incoming_if_matches(resp.call.id, notifications, state);

        let join_params = JoinParams {
            url: resp.livekit_url,
            token: resp.token,
            local_user_id,
            with_video,
            audio_in: state.settings.selected_audio_input.clone(),
            audio_out: state.settings.selected_audio_output.clone(),
            camera: state.settings.selected_camera.clone(),
        };

        if let Err(err) = media.join_room(join_params).await {
            let _ = http.leave_call(resp.call.id).await;
            reset_ptt_if_active(state, media);
            let msg = format!("Failed to connect to media room: {err}");
            state.status_banner = Some(msg.clone());
            state.bump_revision();
            return Err(msg);
        }

        // Apply persistent user mute/deafen preferences, voice mode, gains, and per-peer volumes.
        state.remote_audio_override = None;
        state.peer_telemetry.clear();
        state.call_pipeline_telemetry = CallPipelineTelemetry::default();
        let initial_deafened = state.local_deafened;
        let initial_muted = state.local_muted || initial_deafened;
        state.local_muted = initial_muted;
        let _ = media.set_deafened(initial_deafened);
        let _ = media.set_mic_muted(initial_muted);
        let _ = media.set_voice_mode(state.settings.voice_mode);
        let _ = media.set_input_gain(sanitize_audio_gain(state.settings.mic_gain));
        let _ = media
            .set_master_output_volume(sanitize_audio_gain(state.settings.master_output_volume));
        for (&peer_id, &gain) in &state.settings.peer_volumes {
            if peer_id != local_user_id {
                let _ = media.set_peer_volume(peer_id, clamp_peer_volume(gain));
            }
        }
        for (&peer_id, &gain) in &state.settings.screen_volumes {
            let _ = media.set_screen_share_volume(peer_id, clamp_peer_volume(gain));
        }
        if initial_muted || initial_deafened {
            let req = UpdateCallStateRequest {
                muted: Some(initial_muted),
                deafened: Some(initial_deafened),
                camera_on: None,
            };
            let _ = http.update_call_state(resp.call.id, &req).await;
        }

        self.worker_exit_recoveries = 0;
        self.vad_by_user.clear();
        self.remote_screens.clear();
        self.remote_screen_audio.clear();

        let mut participants =
            self.build_participant_views(&resp.call.participants, &[], state, resp.call.chat_id);
        state.apply_peer_telemetry_to_participants(&mut participants, std::time::Instant::now());
        for p in &mut participants {
            if p.user_id == local_user_id {
                p.muted = initial_muted;
                p.deafened = initial_deafened;
            }
        }
        let active_state = ActiveCallState {
            call_id: resp.call.id,
            chat_id: resp.call.chat_id,
            kind: resp.call.kind,
            status: resp.call.status,
            started_at: resp.call.started_at,
            connected: false,
            reconnecting: false,
            muted: initial_muted,
            deafened: initial_deafened,
            camera_on: with_video,
            local_screen_share: None,
            participants,
        };

        // Ensure active_calls_by_chat reflects this call immediately.
        state
            .active_calls_by_chat
            .insert(resp.call.chat_id, call_dto_to_summary(&resp.call));
        if let Some(chat) = state.chats.get_mut(&resp.call.chat_id) {
            chat.active_call_id = Some(resp.call.id);
        }

        state.active_call = Some(active_state);
        self.token_refresh_deadline =
            Some(Instant::now() + self.compute_refresh_delay(resp.expires_in_secs));
        if state.settings.sounds_enabled {
            notifications.play_call_join_sound();
        }
        state.bump_revision();
        Ok(())
    }

    fn start_incoming_ring(
        &mut self,
        call: &CallSummaryDto,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        let caller_name = resolve_user_display_name(call.started_by, call.chat_id, state);
        let with_video = call
            .participants
            .iter()
            .find(|p| p.user_id == call.started_by)
            .is_some_and(|p| p.camera_on);

        state.incoming_call = Some(IncomingCallState {
            call_id: call.id,
            chat_id: call.chat_id,
            caller_id: call.started_by,
            caller_name: caller_name.clone(),
            with_video,
            received_at: Utc::now(),
        });
        self.incoming_ring_deadline = Some(Instant::now() + self.config.ringing_timeout);
        notifications.start_ringtone(call.id, &caller_name);
        state.bump_revision();
    }

    fn clear_incoming_if_matches(
        &mut self,
        call_id: Uuid,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        if state
            .incoming_call
            .as_ref()
            .is_some_and(|inc| inc.call_id == call_id)
        {
            state.incoming_call = None;
            self.incoming_ring_deadline = None;
            notifications.stop_ringtone();
            state.bump_revision();
        }
    }

    fn clear_active_call_local(
        &mut self,
        media: &dyn MediaEngine,
        notifications: &dyn NotificationSink,
        state: &mut AppState,
    ) {
        self.token_refresh_deadline = None;
        self.worker_exit_recoveries = 0;
        self.vad_by_user.clear();
        self.remote_screens.clear();
        self.remote_screen_audio.clear();
        let had_active = state.active_call.take().is_some();
        reset_ptt_if_active(state, media);
        let _ = self.clear_remote_audio_override_and_restore(media, state);
        state.local_mic_level = 0.0;
        state.connection_quality = ConnectionQuality::default();
        state.call_pipeline_telemetry = CallPipelineTelemetry::default();
        state.peer_telemetry.clear();
        if had_active && state.settings.sounds_enabled {
            notifications.play_call_leave_sound();
        }
        state.bump_revision();
    }

    fn clear_remote_audio_override_and_restore(
        &self,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> bool {
        let Some(prev) = state.remote_audio_override.take() else {
            return false;
        };
        if prev.vad_threshold_db.is_some()
            && matches!(state.settings.voice_mode, VoiceMode::Vad { .. })
        {
            let saved_vad = sanitize_vad_threshold(state.settings.vad_threshold);
            let _ = media.set_voice_mode(VoiceMode::Vad {
                threshold_db: saved_vad,
            });
        }
        if prev.mic_gain.is_some() {
            let saved_gain = sanitize_audio_gain(state.settings.mic_gain);
            let _ = media.set_input_gain(saved_gain);
        }
        state.refresh_active_call_participant_telemetry(std::time::Instant::now());
        true
    }

    fn apply_audio_level(
        &mut self,
        user_id: Uuid,
        level: f32,
        immediate_zero: bool,
        now: Instant,
        state: &mut AppState,
    ) -> bool {
        let entry = self.vad_by_user.entry(user_id).or_insert(LevelVadState {
            hold_deadline: None,
        });

        let speaking = if level > SPEAKING_LEVEL_THRESHOLD {
            entry.hold_deadline = Some(now + SPEAKING_HOLD_DURATION);
            true
        } else if immediate_zero && level <= 0.0 {
            entry.hold_deadline = None;
            false
        } else if let Some(deadline) = entry.hold_deadline {
            if now >= deadline {
                entry.hold_deadline = None;
                false
            } else {
                true
            }
        } else {
            false
        };

        set_participant_speaking(state, user_id, speaking)
    }

    fn clear_local_speaking(&mut self, state: &mut AppState) {
        if let Some(local_user_id) = state.me.as_ref().map(|u| u.id) {
            if let Some(vad) = self.vad_by_user.get_mut(&local_user_id) {
                vad.hold_deadline = None;
            }
            let _ = set_participant_speaking(state, local_user_id, false);
        }
    }

    fn sync_active_call_from_summary(&mut self, summary: &CallSummaryDto, state: &mut AppState) {
        let Some(prev_participants) = state.active_call.as_ref().map(|a| a.participants.clone())
        else {
            return;
        };
        let active_ids: HashSet<Uuid> = summary.participants.iter().map(|p| p.user_id).collect();
        self.vad_by_user.retain(|uid, _| active_ids.contains(uid));
        state
            .peer_telemetry
            .retain(|uid, _| active_ids.contains(uid));
        let mut participants = self.build_participant_views(
            &summary.participants,
            &prev_participants,
            state,
            summary.chat_id,
        );
        state.apply_peer_telemetry_to_participants(&mut participants, std::time::Instant::now());
        if let Some(active) = state.active_call.as_mut() {
            active.status = summary.status;
            active.participants = participants;
        }
        state.bump_revision();
    }

    fn compute_refresh_delay(&self, expires_in_secs: u64) -> Duration {
        if let Some(override_dur) = self.config.token_refresh_override {
            return override_dur;
        }
        // Refresh at ~75% of TTL (e.g., 450s = 7.5 min for a 600s = 10-min JWT).
        let secs = expires_in_secs.saturating_mul(3) / 4;
        Duration::from_secs(secs.max(1))
    }

    fn retry_refresh_delay(&self) -> Duration {
        self.config
            .token_refresh_override
            .unwrap_or(TOKEN_REFRESH_RETRY_DELAY)
    }

    fn record_http_error(&self, prefix: &str, err: HttpError, state: &mut AppState) -> String {
        if err.api_code() == Some(ErrorCode::LivekitUnavailable) {
            state.livekit_degraded = true;
        }
        let msg = format!("{prefix}: {err}");
        state.status_banner = Some(msg.clone());
        state.bump_revision();
        msg
    }
}

fn reset_ptt_if_active(state: &mut AppState, media: &dyn MediaEngine) {
    if matches!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: true }
    ) {
        let mode = VoiceMode::PushToTalk { active: false };
        state.settings.voice_mode = mode;
        let _ = media.set_voice_mode(mode);
        state.bump_revision();
    }
}

fn call_dto_to_summary(dto: &CallDto) -> CallSummaryDto {
    CallSummaryDto {
        id: dto.id,
        chat_id: dto.chat_id,
        kind: dto.kind,
        status: dto.status,
        started_by: dto.started_by,
        started_at: dto.started_at,
        participants: dto.participants.clone(),
    }
}

fn resolve_user_display_name(user_id: Uuid, chat_id: Uuid, state: &AppState) -> String {
    if let Some(me) = state.me.as_ref()
        && me.id == user_id
    {
        return me.display_name.clone();
    }
    if let Some(members) = state.chat_members.get(&chat_id)
        && let Some(member) = members.iter().find(|m| m.user_id == user_id)
    {
        return member.display_name.clone();
    }
    if let Some(user) = state.directory_users.iter().find(|u| u.id == user_id) {
        return user.display_name.clone();
    }
    if let Some(chat) = state.chats.get(&chat_id)
        && chat.peer_user_id == Some(user_id)
    {
        return chat.title.clone();
    }
    "Unknown".to_string()
}

fn set_participant_speaking(state: &mut AppState, user_id: Uuid, speaking: bool) -> bool {
    let mut changed = false;
    if let Some(active) = state.active_call.as_mut() {
        for participant in &mut active.participants {
            if participant.user_id == user_id && participant.speaking != speaking {
                participant.speaking = speaking;
                changed = true;
            }
        }
    }
    changed
}

#[path = "call_fsm_screen.rs"]
mod screen;

fn clear_override_vad(state: &mut AppState) {
    if let Some(ov) = state.remote_audio_override.as_mut() {
        ov.vad_threshold_db = None;
        if ov.mic_gain.is_none() {
            state.remote_audio_override = None;
        }
    }
}

fn clear_override_mic_gain(state: &mut AppState) {
    if let Some(ov) = state.remote_audio_override.as_mut() {
        ov.mic_gain = None;
        if ov.vad_threshold_db.is_none() {
            state.remote_audio_override = None;
        }
    }
}

fn resolve_actor_display_name(user_id: Uuid, chat_id: Uuid, state: &AppState) -> String {
    if let Some(active) = state.active_call.as_ref()
        && let Some(participant) = active.participants.iter().find(|p| p.user_id == user_id)
        && !participant.display_name.trim().is_empty()
    {
        return participant.display_name.clone();
    }
    if let Some(me) = state.me.as_ref()
        && me.id == user_id
    {
        return me.display_name.clone();
    }
    if let Some(members) = state.chat_members.get(&chat_id)
        && let Some(member) = members.iter().find(|m| m.user_id == user_id)
    {
        return member.display_name.clone();
    }
    if let Some(user) = state.directory_users.iter().find(|u| u.id == user_id) {
        return user.display_name.clone();
    }
    if let Some(user) = state.admin_users.iter().find(|u| u.id == user_id) {
        return user.display_name.clone();
    }
    "Администратор".to_string()
}

#[cfg(test)]
#[path = "call_fsm_tests.rs"]
mod tests;
