//! Low-bandwidth (`Survival`) chat savings, persistent FIFO outbox orchestration,
//! resumable chunked attachment uploads, and B4 non-blocking two-phase GIF/image preview
//! pipeline extracted from `runtime.rs`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use rudis_media::DecodedRgba;
use rudis_proto::{
    AttachmentUploadMode, EffectiveNetworkMode, SendMessageRequest, UpdateCallStateRequest,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::http_client::{HttpClient, HttpError, ProbeMeasurement, ResumableUploadSpec};
use crate::network_mode::{NetworkModeTransition, ProbeReason};
use crate::outbox::{DiskOutbox, DiskOutboxEntry, OutboxRetryOutcome, classify_outbox_error};
use crate::store::AttachmentCache;
use crate::survival_arbiter::ArbiterAction;
use crate::traits::MediaEvent;
use crate::ui_contract::{AttachmentLoadState, AuthPhase};

use super::{
    AttachmentOpOutcome, AttachmentUploadOutcome, CoreWorker, OutboxDrainResult,
    fallback_temp_download_path, read_cached_bytes,
};

/// REST message resync page size in `Normal` network mode.
pub const RESYNC_LIMIT_NORMAL: u32 = 50;
/// REST message resync page size in `Survival` (`12–15 KB/s`) network mode.
pub const RESYNC_LIMIT_SURVIVAL: u32 = 20;

/// Minimum interval between outgoing `Typing` frames in `Normal` mode.
pub const TYPING_SEND_THROTTLE_NORMAL: Duration = Duration::from_secs(3);
/// Minimum interval between outgoing `Typing` frames in `Survival` mode.
pub const TYPING_SEND_THROTTLE_SURVIVAL: Duration = Duration::from_secs(6);

/// Payload size threshold (`>= 2 MiB`) at which `Normal` mode switches to resumable chunked upload.
pub const RESUMABLE_UPLOAD_THRESHOLD_BYTES: usize = 2 * 1024 * 1024;
/// Chunk size (`16 KiB`) for resumable uploads in `Survival` mode.
pub const SURVIVAL_UPLOAD_CHUNK_BYTES: usize = 16 * 1024;
/// Chunk size (`256 KiB`) for resumable uploads in `Normal` mode.
pub const NORMAL_UPLOAD_CHUNK_BYTES: usize = 256 * 1024;

/// Auto-retry backoff schedule (`2s -> 5s -> 15s`) for transient image/GIF preview failures.
pub const IMAGE_PREVIEW_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

/// Error detail produced by an image preview fetch/decode task.
pub(super) struct ImagePreviewError {
    pub message: String,
    pub transient: bool,
}

/// Lifecycle phase emitted by a background image/GIF preview task.
pub(super) enum ImagePreviewPhase {
    /// Phase 1 of an animated GIF: static first frame is ready while full animation continues
    /// decoding in the background. Entry MUST stay in `in_flight_image_previews` until Phase 2.
    FirstFrameStatic {
        decoded: Arc<DecodedRgba>,
        local_path: Option<String>,
    },
    /// Terminal phase: static image decoded, Phase 2 full GIF decoded, or error.
    Complete {
        result: Result<(Arc<DecodedRgba>, Option<String>), ImagePreviewError>,
    },
    /// Task was cancelled due to chat switch or session change.
    Cancelled,
}

/// Result emitted by a background `GET /api/v1/network/probe` task.
pub(super) struct NetworkProbeOutcome {
    pub session_epoch: u64,
    pub probe_gen: u64,
    pub reason: ProbeReason,
    pub result: Result<ProbeMeasurement, ()>,
}

/// Message sent from a background image preview task back to `CoreWorker`.
pub(super) struct ImagePreviewOutcome {
    pub session_epoch: u64,
    pub chat_generation: u64,
    pub attachment_id: Uuid,
    pub user_initiated: bool,
    pub phase: ImagePreviewPhase,
    pub cache_total_bytes: Option<u64>,
}

/// Scheduled auto-retry entry for a transiently failed image/GIF preview.
#[derive(Clone, Copy, Debug)]
pub(super) struct ImagePreviewRetryEntry {
    pub next_retry_at: tokio::time::Instant,
    pub user_initiated: bool,
    pub chat_generation: u64,
}

enum PreviewDownloadFailure {
    Cancelled,
    Error(ImagePreviewError),
}

fn is_transient_preview_http_error(err: &HttpError) -> bool {
    match err {
        HttpError::Transport(_) => true,
        HttpError::Api { status, .. } | HttpError::HttpStatus { status, .. } => {
            *status >= 500 || *status == 408 || *status == 429
        }
        HttpError::InvalidUrl(_)
        | HttpError::InvalidJson { .. }
        | HttpError::NoSession
        | HttpError::Validation(_) => false,
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

async fn download_preview_cancellable(
    http: &HttpClient,
    attachment_id: Uuid,
    session_epoch: u64,
    epoch_rx: &mut watch::Receiver<u64>,
    chat_cancel: &CancellationToken,
) -> Result<Vec<u8>, PreviewDownloadFailure> {
    if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
        return Err(PreviewDownloadFailure::Cancelled);
    }
    let outcome = tokio::select! {
        biased;
        _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
        () = chat_cancel.cancelled() => None,
        res = http.download_attachment(attachment_id) => Some(res),
    };
    match outcome {
        None => Err(PreviewDownloadFailure::Cancelled),
        Some(Ok(bytes)) => Ok(bytes),
        Some(Err(err)) => Err(PreviewDownloadFailure::Error(ImagePreviewError {
            transient: is_transient_preview_http_error(&err),
            message: err.to_string(),
        })),
    }
}

async fn ensure_preview_cached_cancellable(
    http: &HttpClient,
    cache: &AttachmentCache,
    attachment_id: Uuid,
    session_epoch: u64,
    epoch_rx: &mut watch::Receiver<u64>,
    chat_cancel: &CancellationToken,
) -> Result<(String, Option<u64>), PreviewDownloadFailure> {
    if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
        return Err(PreviewDownloadFailure::Cancelled);
    }
    let check_cache = cache.clone();
    let hit = tokio::task::spawn_blocking(move || check_cache.has_cached(attachment_id))
        .await
        .unwrap_or(false);
    if hit {
        let total = cache.total_bytes_background().await.ok();
        return Ok((cache.rel_path_for(attachment_id), total));
    }

    let tmp_path = cache
        .temp_download_path(attachment_id)
        .unwrap_or_else(|| fallback_temp_download_path(attachment_id));
    let download_res = tokio::select! {
        biased;
        _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
        () = chat_cancel.cancelled() => None,
        res = http.download_attachment_to_path(attachment_id, &tmp_path) => Some(res),
    };
    match download_res {
        None => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(PreviewDownloadFailure::Cancelled);
        }
        Some(Err(err)) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(PreviewDownloadFailure::Error(ImagePreviewError {
                transient: is_transient_preview_http_error(&err),
                message: err.to_string(),
            }));
        }
        Some(Ok(_)) => {}
    }

    if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(PreviewDownloadFailure::Cancelled);
    }

    match cache
        .commit_streamed_file_background(attachment_id, tmp_path)
        .await
    {
        Ok((rel_path, total)) => Ok((rel_path, Some(total))),
        Err(err) => Err(PreviewDownloadFailure::Error(ImagePreviewError {
            message: err.to_string(),
            transient: false,
        })),
    }
}

async fn decode_first_frame_scaled_background(
    bytes: Vec<u8>,
    max_dim: Option<u32>,
) -> Result<rudis_media::DecodedFirstFrame, rudis_media::MediaError> {
    tokio::task::spawn_blocking(move || match max_dim {
        Some(limit) => rudis_media::decode_image_first_frame_premul_scaled(&bytes, limit),
        None => rudis_media::decode_image_first_frame_premul(&bytes),
    })
    .await
    .map_err(|_| rudis_media::MediaError::DecodeFailed)?
}

impl CoreWorker {
    /// Applies a new [`EffectiveNetworkMode`] to runtime savings knobs (`ws_sync` resync limit
    /// and `AppStateSnapshot`).
    pub(super) fn apply_effective_network_mode(&mut self, mode: EffectiveNetworkMode) {
        self.effective_network_mode = mode;
        *self
            .shared_effective_network_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mode;
        if self.state.effective_network_mode != mode {
            self.state.effective_network_mode = mode;
            self.state.bump_revision();
        }
        let limit = self.current_resync_limit();
        if let Some(ws) = self.ws_handle.as_ref() {
            ws.set_resync_limit(limit);
        }
    }

    pub(super) fn cancel_in_flight_network_probe(&mut self) {
        self.network_probe_gen = self.network_probe_gen.saturating_add(1);
        self.network_probe_cancel.cancel();
        self.network_probe_cancel = CancellationToken::new();
    }

    pub(super) fn spawn_network_probe(&mut self, reason: ProbeReason) {
        let Some(http) = self.http.clone() else {
            // No HTTP client available -> fail closed immediately.
            let tr = self
                .network_mode
                .on_probe_result(reason, Err(()), Instant::now());
            self.apply_network_mode_transition(tr);
            return;
        };
        self.cancel_in_flight_network_probe();
        let probe_gen = self.network_probe_gen;
        let session_epoch = self.session_epoch;
        let cancel = self.network_probe_cancel.clone();
        let tx = self.network_probe_tx.clone();
        let timeout = reason.timeout();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                res = http.network_probe(timeout) => res.map_err(|_| ()),
            };
            let _ = tx.send(NetworkProbeOutcome {
                session_epoch,
                probe_gen,
                reason,
                result,
            });
        });
    }

    pub(super) fn apply_arbiter_actions(&mut self, actions: &[ArbiterAction]) {
        if actions.is_empty() {
            return;
        }
        let cam = self.state.settings.selected_camera.clone();
        self.survival_arbiter
            .apply_actions(actions, self.media.as_ref(), cam);
        for action in actions {
            match action {
                ArbiterAction::PauseLocalCamera => {
                    if let Some(active) = self.state.active_call.as_mut() {
                        active.camera_on = false;
                    }
                    self.state.set_status_banner(Some(
                        "Camera paused to preserve voice quality on low bandwidth".to_string(),
                    ));
                }
                ArbiterAction::ResumeLocalCamera => {
                    if let Some(active) = self.state.active_call.as_mut() {
                        active.camera_on = true;
                    }
                    self.state.bump_revision();
                }
                _ => {}
            }
        }
    }

    pub(super) fn sync_arbiter_status_to_state(&mut self) {
        let status = self.survival_arbiter.status();
        if self.state.survival_video_status != status {
            self.state.survival_video_status = status;
            self.state.bump_revision();
        }
    }

    pub(super) fn apply_network_mode_transition(&mut self, tr: NetworkModeTransition) {
        if tr.cancel_probe {
            self.cancel_in_flight_network_probe();
        }
        self.apply_effective_network_mode(tr.effective_mode);
        let transport = self.network_mode.transport();
        self.call_fsm
            .set_network_join_context(tr.effective_mode, transport, tr.probe_pending);

        if tr.profile_changed {
            let _ = self
                .media
                .set_network_profile(tr.effective_mode, transport, tr.probe_pending);
        }

        let in_call = self.state.active_call.is_some();
        if in_call {
            let actions =
                self.survival_arbiter
                    .set_mode(tr.effective_mode, tr.probe_pending, Instant::now());
            self.apply_arbiter_actions(&actions);
            self.sync_arbiter_status_to_state();

            // If Probe just resolved (probe_pending became false), start deferred local camera
            // unless the arbiter immediately suspended video for voice.
            if !tr.probe_pending && self.call_fsm.take_deferred_camera_after_probe() {
                if self.survival_arbiter.is_local_camera_auto_paused() {
                    if let Some(active) = self.state.active_call.as_mut()
                        && active.camera_on
                    {
                        active.camera_on = false;
                        self.state.bump_revision();
                        self.publish_snapshot();
                    }
                } else {
                    let cam = self.state.settings.selected_camera.clone();
                    match self.media.set_camera_enabled(true, cam) {
                        Ok(()) => {
                            if let Some(active) = self.state.active_call.as_mut() {
                                active.camera_on = true;
                                let call_id = active.call_id;
                                self.state.bump_revision();
                                if let Some(http) = self.http.clone() {
                                    let session_epoch = self.session_epoch;
                                    let mut epoch_rx = self.session_epoch_tx.subscribe();
                                    let req = UpdateCallStateRequest {
                                        muted: None,
                                        deafened: None,
                                        camera_on: Some(true),
                                    };
                                    tokio::spawn(async move {
                                        if *epoch_rx.borrow() != session_epoch {
                                            return;
                                        }
                                        tokio::select! {
                                            biased;
                                            _ = epoch_rx.wait_for(|&e| e != session_epoch) => {}
                                            _ = http.update_call_state(call_id, &req) => {}
                                        }
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            if let Some(active) = self.state.active_call.as_mut()
                                && active.camera_on
                            {
                                active.camera_on = false;
                            }
                            self.state
                                .set_status_banner(Some(format!("Failed to update camera: {err}")));
                            self.state.bump_revision();
                            self.publish_snapshot();
                        }
                    }
                }
            }
        } else {
            self.sync_arbiter_status_to_state();
        }

        if let Some(reason) = tr.start_probe {
            self.spawn_network_probe(reason);
        }
    }

    pub(super) fn handle_network_probe_outcome(&mut self, outcome: NetworkProbeOutcome) {
        if outcome.session_epoch != self.session_epoch
            || outcome.probe_gen != self.network_probe_gen
        {
            return;
        }
        let tr = self
            .network_mode
            .on_probe_result(outcome.reason, outcome.result, Instant::now());
        self.apply_network_mode_transition(tr);
        self.publish_snapshot();
    }

    pub(super) fn handle_set_network_mode_preference(
        &mut self,
        pref: rudis_proto::NetworkModePreference,
    ) {
        self.state.settings.network_mode_pref = pref;
        self.persist_settings();
        let in_call = self.state.active_call.is_some();
        let tr = self
            .network_mode
            .set_preference(pref, in_call, Instant::now());
        self.apply_network_mode_transition(tr);
        self.state.bump_revision();
        self.publish_snapshot();
    }

    pub(super) fn handle_set_screen_audio_override(&mut self, enabled: bool) {
        self.state.screen_audio_override = enabled;
        let actions = self
            .survival_arbiter
            .set_screen_audio_override(enabled, Instant::now());
        self.apply_arbiter_actions(&actions);
        self.sync_arbiter_status_to_state();
        self.state.bump_revision();
        self.publish_snapshot();
    }

    pub(super) fn handle_set_hw_h264_disabled(&mut self, disabled: bool) {
        self.state.settings.hw_h264_disabled = disabled;
        self.persist_settings();
        let _ = self.media.set_hw_h264_disabled(disabled);
        self.state.bump_revision();
        self.publish_snapshot();
    }

    pub(super) fn on_call_starting_network_mode(&mut self, with_video: bool) {
        self.survival_arbiter.reset_call();
        self.survival_arbiter.set_local_camera_wanted(with_video);
        self.state.screen_audio_override = false;
        let tr = self.network_mode.on_call_starting(Instant::now());
        if tr.cancel_probe {
            self.cancel_in_flight_network_probe();
        }
        self.apply_effective_network_mode(tr.effective_mode);
        let transport = self.network_mode.transport();
        self.call_fsm
            .set_network_join_context(tr.effective_mode, transport, tr.probe_pending);
        let actions =
            self.survival_arbiter
                .set_mode(tr.effective_mode, tr.probe_pending, Instant::now());
        self.apply_arbiter_actions(&actions);
        self.sync_arbiter_status_to_state();
        if let Some(reason) = tr.start_probe {
            self.spawn_network_probe(reason);
        }
        self.sync_ws_ping_cadence();
    }

    pub(super) fn on_call_ended_network_mode(&mut self) {
        self.cancel_in_flight_network_probe();
        self.survival_arbiter.reset_call();
        self.state.screen_audio_override = false;
        let tr = self.network_mode.on_call_ended(Instant::now());
        self.apply_network_mode_transition(tr);
        self.sync_arbiter_status_to_state();
        self.sync_ws_ping_cadence();
    }

    pub(super) fn handle_media_event_lowbw(&mut self, event: &MediaEvent) {
        let now = Instant::now();
        match event {
            MediaEvent::Connected => {
                let actions = self.survival_arbiter.on_reconnected();
                self.apply_arbiter_actions(&actions);
            }
            MediaEvent::RemoteTrackPublished {
                user_id,
                source,
                track_sid,
                ..
            } => {
                let actions = self.survival_arbiter.on_remote_track_published(
                    *user_id,
                    *source,
                    track_sid.clone(),
                    now,
                );
                self.apply_arbiter_actions(&actions);
                self.sync_arbiter_status_to_state();
            }
            MediaEvent::RemoteTrackUnpublished {
                user_id,
                source,
                track_sid,
            } => {
                let actions = self
                    .survival_arbiter
                    .on_remote_track_unpublished(*user_id, *source, track_sid, now);
                self.apply_arbiter_actions(&actions);
                self.sync_arbiter_status_to_state();
            }
            MediaEvent::ParticipantDisconnected { user_id } => {
                let actions = self
                    .survival_arbiter
                    .on_participant_disconnected(*user_id, now);
                self.apply_arbiter_actions(&actions);
                self.sync_arbiter_status_to_state();
            }
            MediaEvent::SpeakingChanged { user_id, speaking } => {
                let actions = self
                    .survival_arbiter
                    .on_speaking_changed(*user_id, *speaking, now);
                self.apply_arbiter_actions(&actions);
                self.sync_arbiter_status_to_state();
                if !self.survival_arbiter.has_active_speech()
                    && let Some(reason) = self.network_mode.on_speech_pause(now)
                {
                    self.spawn_network_probe(reason);
                }
            }
            MediaEvent::RoomDataReceived {
                sender_id,
                topic,
                payload,
            } => {
                self.survival_arbiter
                    .on_room_data_received(*sender_id, topic, payload);
            }
            MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                loss_pct,
                available_incoming_bitrate_kbps,
                ..
            } => {
                let has_active_video = self.survival_arbiter.has_any_remote_video()
                    || self
                        .state
                        .active_call
                        .as_ref()
                        .is_some_and(|c| c.camera_on || c.local_screen_share.is_some());
                let speech_active = self.survival_arbiter.has_active_speech();
                let tr = self.network_mode.on_rtc_quality(
                    *rtt_ms,
                    *loss_pct,
                    *available_incoming_bitrate_kbps,
                    has_active_video,
                    speech_active,
                    now,
                );
                self.apply_network_mode_transition(tr);
                let actions = self.survival_arbiter.on_rtc_quality(
                    *available_incoming_bitrate_kbps,
                    *loss_pct,
                    now,
                );
                self.apply_arbiter_actions(&actions);
                self.sync_arbiter_status_to_state();
            }
            _ => {}
        }
    }

    /// Returns the REST history/resync limit for the current [`EffectiveNetworkMode`].
    #[must_use]
    pub(super) const fn current_resync_limit(&self) -> u32 {
        match self.effective_network_mode {
            EffectiveNetworkMode::Normal => RESYNC_LIMIT_NORMAL,
            EffectiveNetworkMode::Survival => RESYNC_LIMIT_SURVIVAL,
        }
    }

    /// Returns the outgoing `Typing` throttle interval for the current [`EffectiveNetworkMode`].
    #[must_use]
    pub(super) const fn typing_send_throttle(&self) -> Duration {
        match self.effective_network_mode {
            EffectiveNetworkMode::Normal => TYPING_SEND_THROTTLE_NORMAL,
            EffectiveNetworkMode::Survival => TYPING_SEND_THROTTLE_SURVIVAL,
        }
    }

    // -----------------------------------------------------------------------
    // Persistent FIFO DiskOutbox orchestration
    // -----------------------------------------------------------------------

    pub(super) fn sync_outbox_to_state(&mut self, persist: bool) {
        if let Some(outbox) = self.disk_outbox.as_ref() {
            self.state.outbox = outbox.to_store_entries();
            self.state.bump_revision();
            if persist {
                let _ = outbox.save(self.storage.as_ref());
            }
        } else if !self.state.outbox.is_empty() {
            self.state.outbox.clear();
            self.state.bump_revision();
        }
    }

    pub(super) fn load_outbox_for_session(&mut self, server_url: &str, user_id: Uuid) {
        let outbox = DiskOutbox::load(self.storage.as_ref(), server_url, user_id);
        self.state.outbox = outbox.to_store_entries();
        self.disk_outbox = Some(outbox);
        self.state.bump_revision();
    }

    pub(super) fn clear_outbox_for_session(&mut self) {
        self.disk_outbox = None;
        self.state.outbox.clear();
        DiskOutbox::clear_storage(self.storage.as_ref());
    }

    pub(super) fn reconcile_outbox_on_chat_removed(&mut self, chat_id: Uuid) {
        let changed = self
            .disk_outbox
            .as_mut()
            .is_some_and(|outbox| outbox.remove_chat(chat_id));
        if changed {
            self.sync_outbox_to_state(true);
        }
    }

    pub(super) fn reconcile_outbox_on_ws_message(&mut self, chat_id: Uuid, client_msg_id: Uuid) {
        let mut set = HashSet::with_capacity(1);
        set.insert(client_msg_id);
        let changed = self
            .disk_outbox
            .as_mut()
            .is_some_and(|outbox| outbox.retain_not_delivered(chat_id, &set));
        if changed {
            self.sync_outbox_to_state(true);
            self.maybe_spawn_outbox_drain();
        }
    }

    pub(super) fn reconcile_outbox_after_resync(&mut self, chat_id: Uuid) {
        let Some(msgs) = self.state.messages_by_chat.get(&chat_id) else {
            return;
        };
        let my_id = self.state.me.as_ref().map(|u| u.id);
        let delivered: HashSet<Uuid> = msgs
            .iter()
            .filter(|m| my_id.is_none_or(|me| m.sender_id == me))
            .map(|m| m.client_msg_id)
            .collect();
        let changed = self
            .disk_outbox
            .as_mut()
            .is_some_and(|outbox| outbox.retain_not_delivered(chat_id, &delivered));
        if changed {
            self.sync_outbox_to_state(true);
            self.maybe_spawn_outbox_drain();
        }
    }

    pub(super) fn handle_send_message_outbox(
        &mut self,
        chat_id: Uuid,
        body: String,
        reply_to_id: Option<Uuid>,
        attachment_ids: Vec<Uuid>,
    ) {
        self.last_typing_sent.remove(&chat_id);
        let client_msg_id = Uuid::new_v4();
        let entry =
            DiskOutboxEntry::new_queued(client_msg_id, chat_id, body, reply_to_id, attachment_ids);
        if self.disk_outbox.is_none()
            && let Some(me) = self.state.me.as_ref()
        {
            self.disk_outbox = Some(DiskOutbox::new(&self.state.server_url, me.id));
        }
        if let Some(outbox) = self.disk_outbox.as_mut() {
            if !entry.attachment_ids.is_empty() {
                self.state
                    .pending_uploads
                    .retain(|u| !entry.attachment_ids.contains(&u.id));
            }
            outbox.enqueue(entry);
            self.sync_outbox_to_state(true);
            self.publish_snapshot();
            self.maybe_spawn_outbox_drain();
        }
    }

    pub(super) fn handle_retry_outbox(&mut self, client_msg_id: Uuid) {
        if self.is_suspended() || self.state.auth_phase != AuthPhase::Authenticated {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        let outcome = self
            .disk_outbox
            .as_mut()
            .map_or(OutboxRetryOutcome::Noop, |outbox| {
                outbox.retry_explicit(client_msg_id)
            });
        match outcome {
            OutboxRetryOutcome::DispatchNow(entry) => {
                self.sync_outbox_to_state(true);
                self.publish_snapshot();
                self.spawn_single_outbox_entry(http, entry);
            }
            OutboxRetryOutcome::RequeuedBehindHead => {
                self.sync_outbox_to_state(true);
                self.publish_snapshot();
                self.maybe_spawn_outbox_drain();
            }
            OutboxRetryOutcome::Noop => {}
        }
    }

    pub(super) fn trigger_outbox_reconnect_drain(&mut self) {
        if let Some(outbox) = self.disk_outbox.as_mut()
            && outbox.reset_retry_timers_for_reconnect()
        {
            self.sync_outbox_to_state(true);
        }
        self.maybe_spawn_outbox_drain();
    }

    pub(super) fn next_outbox_retry_deadline(&self) -> Option<tokio::time::Instant> {
        let next_utc = self.disk_outbox.as_ref()?.next_retry_at()?;
        let now_utc = Utc::now();
        let remaining = (next_utc - now_utc).to_std().unwrap_or(Duration::ZERO);
        Some(tokio::time::Instant::now() + remaining)
    }

    pub(super) fn maybe_spawn_outbox_drain(&mut self) {
        if self.is_suspended() || self.state.auth_phase != AuthPhase::Authenticated {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        let dispatched = self
            .disk_outbox
            .as_mut()
            .map(|outbox| outbox.take_next_ready(Utc::now()))
            .unwrap_or_default();
        if dispatched.is_empty() {
            return;
        }
        self.sync_outbox_to_state(false);
        self.publish_snapshot();
        for entry in dispatched {
            self.spawn_single_outbox_entry(http.clone(), entry);
        }
    }

    fn spawn_single_outbox_entry(&self, http: HttpClient, entry: DiskOutboxEntry) {
        let chat_id = entry.chat_id;
        let attachment_ids = entry.attachment_ids.clone();
        let req = SendMessageRequest {
            client_msg_id: entry.client_msg_id,
            body: entry.body,
            reply_to_id: entry.reply_to_id,
            attachment_ids: entry.attachment_ids,
        };
        let session_epoch = self.session_epoch;
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let tx = self.outbox_drain_tx.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let outcome = tokio::select! {
                biased;
                _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
                res = http.send_message(chat_id, &req) => Some(res),
            };
            let Some(result) = outcome else {
                return;
            };
            let elapsed_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let _ = tx.send(OutboxDrainResult {
                session_epoch,
                chat_id,
                client_msg_id: req.client_msg_id,
                attachment_ids,
                elapsed_ms,
                result,
            });
        });
    }

    pub(super) async fn handle_outbox_drain_result(&mut self, ev: OutboxDrainResult) {
        if ev.session_epoch != self.session_epoch {
            return;
        }
        match ev.result {
            Ok(msg) => {
                if let Some(outbox) = self.disk_outbox.as_mut() {
                    outbox.on_ack(ev.client_msg_id);
                }
                self.telemetry.record_message_e2e(ev.elapsed_ms);
                self.schedule_telemetry_flush();
                self.state.on_send_message_ack(msg);
                self.sync_outbox_to_state(true);
                if !ev.attachment_ids.is_empty() {
                    self.state
                        .pending_uploads
                        .retain(|u| !ev.attachment_ids.contains(&u.id));
                }
                if self
                    .state
                    .has_newer_by_chat
                    .get(&ev.chat_id)
                    .copied()
                    .unwrap_or(false)
                    && let Some(http) = self.http.clone()
                {
                    self.jump_to_latest(&http, ev.chat_id).await;
                } else {
                    self.publish_snapshot();
                }
                self.maybe_spawn_outbox_drain();
            }
            Err(err) if err.is_session_revoked() => {
                self.handle_session_revoked(err.to_string()).await;
            }
            Err(err) => {
                let (display_err, retryable) = classify_outbox_error(&err);
                if let Some(outbox) = self.disk_outbox.as_mut() {
                    outbox.on_failure(ev.client_msg_id, display_err, retryable, Utc::now());
                }
                self.sync_outbox_to_state(true);
                self.publish_snapshot();
                self.maybe_spawn_outbox_drain();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Resumable chunked attachment uploads (Survival or >= 2 MiB)
    // -----------------------------------------------------------------------

    pub(super) fn spawn_upload_attachment_lowbw(
        &mut self,
        http: HttpClient,
        chat_id: Uuid,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
        mode: AttachmentUploadMode,
    ) {
        let task_id = self.next_attachment_task_id;
        self.next_attachment_task_id = self.next_attachment_task_id.wrapping_add(1);
        let session_epoch = self.session_epoch;
        let tx = self.attachment_upload_tx.clone();
        let net_mode = self.effective_network_mode;
        let use_resumable = net_mode == EffectiveNetworkMode::Survival
            || bytes.len() >= RESUMABLE_UPLOAD_THRESHOLD_BYTES;
        let chunk_size = if net_mode == EffectiveNetworkMode::Survival {
            SURVIVAL_UPLOAD_CHUNK_BYTES
        } else {
            NORMAL_UPLOAD_CHUNK_BYTES
        };

        let handle = tokio::spawn(async move {
            let result = if use_resumable {
                let sha256 = hex_sha256(&bytes);
                let spec = ResumableUploadSpec {
                    chat_id,
                    client_upload_id: Uuid::new_v4(),
                    mode,
                    filename: &filename,
                    mime_type: &mime_type,
                    sha256_expected: Some(&sha256),
                    chunk_size,
                };
                http.upload_attachment_resumable(&spec, &bytes, |_, _| {})
                    .await
            } else {
                http.upload_attachment(chat_id, &filename, &mime_type, bytes, mode)
                    .await
            };
            let _ = tx.send(AttachmentUploadOutcome {
                session_epoch,
                task_id,
                result,
            });
        });

        self.in_flight_attachment_tasks
            .insert(task_id, handle.abort_handle());
    }

    pub(super) fn spawn_upload_attachment_from_path_lowbw(
        &mut self,
        chat_id: Uuid,
        path: PathBuf,
        filename: String,
        mime_type: String,
        mode: AttachmentUploadMode,
        delete_source: bool,
    ) {
        let Some(http) = self.require_http() else {
            if delete_source {
                tokio::spawn(async move {
                    let _ = tokio::fs::remove_file(&path).await;
                });
            }
            return;
        };
        let tx = self.attachment_op_tx.clone();
        let session_epoch = self.session_epoch;
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let net_mode = self.effective_network_mode;
        let chunk_size = if net_mode == EffectiveNetworkMode::Survival {
            SURVIVAL_UPLOAD_CHUNK_BYTES
        } else {
            NORMAL_UPLOAD_CHUNK_BYTES
        };

        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
                result = async {
                    let file_len = tokio::fs::metadata(&path)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let use_resumable = net_mode == EffectiveNetworkMode::Survival
                        || file_len >= RESUMABLE_UPLOAD_THRESHOLD_BYTES as u64;
                    if use_resumable {
                        let bytes = tokio::fs::read(&path).await.map_err(|err| {
                            HttpError::Transport(format!("failed to read upload file: {err}"))
                        })?;
                        let sha256 = hex_sha256(&bytes);
                        let spec = ResumableUploadSpec {
                            chat_id,
                            client_upload_id: Uuid::new_v4(),
                            mode,
                            filename: &filename,
                            mime_type: &mime_type,
                            sha256_expected: Some(&sha256),
                            chunk_size,
                        };
                        http.upload_attachment_resumable(&spec, &bytes, |_, _| {}).await
                    } else {
                        http.upload_attachment_from_path(
                            chat_id,
                            &path,
                            &filename,
                            &mime_type,
                            mode,
                        )
                        .await
                    }
                } => Some(result),
            };
            if delete_source {
                let _ = tokio::fs::remove_file(&path).await;
            }
            if let Some(result) = outcome {
                let _ = tx.send(AttachmentOpOutcome::UploadFromPath {
                    session_epoch,
                    result,
                });
            }
        });
    }

    // -----------------------------------------------------------------------
    // B4 GIF / Image Preview pipeline
    // -----------------------------------------------------------------------

    /// Cancels all in-flight image/GIF preview tasks belonging to the previous chat and reverts
    /// any `Loading` entries cleanly back to `Idle` (never `Failed` and never stuck in `Loading`).
    pub(super) fn on_chat_switched_for_previews(&mut self) {
        self.chat_generation = self.chat_generation.saturating_add(1);
        self.active_chat_cancel.cancel();
        self.active_chat_cancel = CancellationToken::new();
        self.image_preview_retries.clear();
        self.image_preview_attempts.clear();

        let cancelled_ids: Vec<Uuid> = self.in_flight_image_previews.drain().collect();
        let mut state_changed = false;
        for att_id in cancelled_ids {
            if matches!(
                self.state.attachment_states.get(&att_id),
                Some(AttachmentLoadState::Loading { .. })
            ) {
                self.state
                    .attachment_states
                    .insert(att_id, AttachmentLoadState::Idle);
                state_changed = true;
            }
        }
        if state_changed {
            self.state.bump_revision();
        }
    }

    /// Resets transiently failed image/GIF preview states to `Idle` upon `HelloAck` so previously
    /// failed GIFs immediately recover without staying stuck on ThumbHash.
    pub(super) fn reset_transient_failed_previews_on_hello_ack(&mut self) {
        self.image_preview_retries.clear();
        self.image_preview_attempts.clear();
        let transient_ids: Vec<Uuid> = self.transient_failed_image_previews.drain().collect();
        let mut changed = false;
        for att_id in transient_ids {
            if matches!(
                self.state.attachment_states.get(&att_id),
                Some(AttachmentLoadState::Failed(_))
            ) {
                self.state
                    .attachment_states
                    .insert(att_id, AttachmentLoadState::Idle);
                changed = true;
            }
        }
        if changed {
            self.state.bump_revision();
        }
    }

    pub(super) fn next_image_preview_retry_deadline(&self) -> Option<tokio::time::Instant> {
        self.image_preview_retries
            .values()
            .map(|entry| entry.next_retry_at)
            .min()
    }

    pub(super) fn process_due_image_preview_retries(&mut self) {
        if self.is_suspended() {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        let now = tokio::time::Instant::now();
        let due: Vec<(Uuid, ImagePreviewRetryEntry)> = self
            .image_preview_retries
            .iter()
            .filter(|(_, entry)| entry.next_retry_at <= now)
            .map(|(&id, &entry)| (id, entry))
            .collect();
        for (att_id, entry) in due {
            self.image_preview_retries.remove(&att_id);
            if entry.chat_generation != self.chat_generation {
                continue;
            }
            self.spawn_request_image_preview_inner(
                http.clone(),
                att_id,
                entry.user_initiated,
                true,
            );
        }
    }

    pub(super) fn spawn_request_image_preview_lowbw(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
        user_initiated: bool,
    ) {
        if self.effective_network_mode == EffectiveNetworkMode::Survival && !user_initiated {
            return;
        }
        if user_initiated {
            self.image_preview_attempts.remove(&attachment_id);
            self.image_preview_retries.remove(&attachment_id);
        }
        self.spawn_request_image_preview_inner(http, attachment_id, user_initiated, false);
    }

    fn spawn_request_image_preview_inner(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
        user_initiated: bool,
        is_retry: bool,
    ) {
        if self.state.has_full_decoded_image(attachment_id) {
            let _ = self.state.get_decoded_image(attachment_id);
            return;
        }
        if !self.in_flight_image_previews.insert(attachment_id) {
            return;
        }
        if !is_retry {
            self.image_preview_retries.remove(&attachment_id);
        }
        if !self.state.has_decoded_image(attachment_id) {
            self.state.attachment_states.insert(
                attachment_id,
                AttachmentLoadState::Loading { progress_pct: None },
            );
            self.commit();
        }

        let tx = self.image_preview_tx.clone();
        let sem = Arc::clone(&self.image_preview_sem);
        let session_epoch = self.session_epoch;
        let chat_generation = self.chat_generation;
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let chat_cancel = self.active_chat_cancel.clone();
        let attachment_cache = self.state.attachment_cache.clone();
        let max_dim = self.config.max_decoded_image_dim;
        let max_bytes = Some(self.state.decoded_image_max_bytes());

        tokio::spawn(async move {
            let permit = tokio::select! {
                biased;
                _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
                () = chat_cancel.cancelled() => None,
                res = sem.acquire_owned() => res.ok(),
            };
            let Some(_permit) = permit else {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    attachment_id,
                    user_initiated,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes: None,
                });
                return;
            };
            if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    attachment_id,
                    user_initiated,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes: None,
                });
                return;
            }

            let cached = if let Some(cache) = attachment_cache.clone() {
                let rel_path = cache.rel_path_for(attachment_id);
                match tokio::task::spawn_blocking(move || cache.get(attachment_id)).await {
                    Ok(Ok(Some(bytes))) => Some((bytes, Some(rel_path))),
                    _ => None,
                }
            } else {
                None
            };

            let mut cache_total_bytes = None;
            let (fetched, from_cache) = if let Some(hit) = cached {
                (Ok(hit), true)
            } else if let Some(cache) = attachment_cache.as_ref() {
                match ensure_preview_cached_cancellable(
                    &http,
                    cache,
                    attachment_id,
                    session_epoch,
                    &mut epoch_rx,
                    &chat_cancel,
                )
                .await
                {
                    Ok((rel_path, total)) => {
                        cache_total_bytes = total;
                        match read_cached_bytes(cache, attachment_id).await {
                            Ok(Some(bytes)) => (Ok((bytes, Some(rel_path))), false),
                            Ok(None) => (
                                Err(ImagePreviewError {
                                    message: "cached attachment missing".to_string(),
                                    transient: false,
                                }),
                                false,
                            ),
                            Err(err) => (
                                Err(ImagePreviewError {
                                    message: err,
                                    transient: false,
                                }),
                                false,
                            ),
                        }
                    }
                    Err(PreviewDownloadFailure::Cancelled) => {
                        let _ = tx.send(ImagePreviewOutcome {
                            session_epoch,
                            chat_generation,
                            attachment_id,
                            user_initiated,
                            phase: ImagePreviewPhase::Cancelled,
                            cache_total_bytes,
                        });
                        return;
                    }
                    Err(PreviewDownloadFailure::Error(err)) => (Err(err), false),
                }
            } else {
                match download_preview_cancellable(
                    &http,
                    attachment_id,
                    session_epoch,
                    &mut epoch_rx,
                    &chat_cancel,
                )
                .await
                {
                    Ok(bytes) => (Ok((bytes, None)), false),
                    Err(PreviewDownloadFailure::Cancelled) => {
                        let _ = tx.send(ImagePreviewOutcome {
                            session_epoch,
                            chat_generation,
                            attachment_id,
                            user_initiated,
                            phase: ImagePreviewPhase::Cancelled,
                            cache_total_bytes,
                        });
                        return;
                    }
                    Err(PreviewDownloadFailure::Error(err)) => (Err(err), false),
                }
            };

            if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    attachment_id,
                    user_initiated,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes,
                });
                return;
            }

            let final_result = match fetched {
                Ok((bytes, stored)) => {
                    let is_gif = rudis_media::detect_image_format(&bytes)
                        == Some(rudis_media::ImageFormat::Gif);
                    if is_gif {
                        match decode_first_frame_scaled_background(bytes.clone(), max_dim).await {
                            Ok(first) => {
                                if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled()
                                {
                                    let _ = tx.send(ImagePreviewOutcome {
                                        session_epoch,
                                        chat_generation,
                                        attachment_id,
                                        user_initiated,
                                        phase: ImagePreviewPhase::Cancelled,
                                        cache_total_bytes,
                                    });
                                    return;
                                }
                                if !first.is_animated {
                                    Ok((Arc::new(first.first_frame), stored))
                                } else {
                                    // Phase 1: deliver crisp static first frame while keeping
                                    // attachment_id in `in_flight_image_previews`.
                                    let _ = tx.send(ImagePreviewOutcome {
                                        session_epoch,
                                        chat_generation,
                                        attachment_id,
                                        user_initiated,
                                        phase: ImagePreviewPhase::FirstFrameStatic {
                                            decoded: Arc::new(first.first_frame),
                                            local_path: stored.clone(),
                                        },
                                        cache_total_bytes,
                                    });
                                    // Phase 2: decode full animation frames.
                                    match AttachmentCache::decode_image_background(
                                        bytes, max_dim, max_bytes,
                                    )
                                    .await
                                    {
                                        Ok(decoded) => Ok((decoded, stored)),
                                        Err(err) => Err(ImagePreviewError {
                                            message: err.to_string(),
                                            transient: false,
                                        }),
                                    }
                                }
                            }
                            Err(_) if from_cache => {
                                decode_after_cache_heal(
                                    CacheHealContext {
                                        http: &http,
                                        attachment_cache: attachment_cache.as_ref(),
                                        attachment_id,
                                        session_epoch,
                                        epoch_rx: &mut epoch_rx,
                                        chat_cancel: &chat_cancel,
                                        max_dim,
                                        max_bytes,
                                    },
                                    &mut cache_total_bytes,
                                )
                                .await
                            }
                            Err(err) => {
                                if let Some(cache) = attachment_cache.as_ref() {
                                    let _ = cache.remove_background(attachment_id).await;
                                    cache_total_bytes = cache.total_bytes_background().await.ok();
                                }
                                Err(ImagePreviewError {
                                    message: err.to_string(),
                                    transient: false,
                                })
                            }
                        }
                    } else {
                        match AttachmentCache::decode_image_background(bytes, max_dim, max_bytes)
                            .await
                        {
                            Ok(decoded) => Ok((decoded, stored)),
                            Err(_) if from_cache => {
                                decode_after_cache_heal(
                                    CacheHealContext {
                                        http: &http,
                                        attachment_cache: attachment_cache.as_ref(),
                                        attachment_id,
                                        session_epoch,
                                        epoch_rx: &mut epoch_rx,
                                        chat_cancel: &chat_cancel,
                                        max_dim,
                                        max_bytes,
                                    },
                                    &mut cache_total_bytes,
                                )
                                .await
                            }
                            Err(err) => {
                                if let Some(cache) = attachment_cache.as_ref() {
                                    let _ = cache.remove_background(attachment_id).await;
                                    cache_total_bytes = cache.total_bytes_background().await.ok();
                                }
                                Err(ImagePreviewError {
                                    message: err.to_string(),
                                    transient: false,
                                })
                            }
                        }
                    }
                }
                Err(err) => Err(err),
            };

            if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    attachment_id,
                    user_initiated,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes,
                });
                return;
            }

            let _ = tx.send(ImagePreviewOutcome {
                session_epoch,
                chat_generation,
                attachment_id,
                user_initiated,
                phase: ImagePreviewPhase::Complete {
                    result: final_result,
                },
                cache_total_bytes,
            });
        });
    }

    pub(super) fn handle_image_preview_outcome_lowbw(&mut self, outcome: ImagePreviewOutcome) {
        // Double guard: discard stale outcomes from prior sessions or prior chats.
        if outcome.session_epoch != self.session_epoch
            || outcome.chat_generation != self.chat_generation
        {
            return;
        }
        if self.http.is_none() {
            self.in_flight_image_previews.remove(&outcome.attachment_id);
            return;
        }
        if let Some(total) = outcome.cache_total_bytes {
            self.state.media_cache_bytes = total;
        }

        match outcome.phase {
            ImagePreviewPhase::Cancelled => {
                self.in_flight_image_previews.remove(&outcome.attachment_id);
                if matches!(
                    self.state.attachment_states.get(&outcome.attachment_id),
                    Some(AttachmentLoadState::Loading { .. })
                ) {
                    self.state
                        .attachment_states
                        .insert(outcome.attachment_id, AttachmentLoadState::Idle);
                    self.commit();
                }
            }
            ImagePreviewPhase::FirstFrameStatic {
                decoded,
                local_path,
            } => {
                // Intentionally keep `outcome.attachment_id` in `in_flight_image_previews`
                // until Phase 2 finishes so `reconcile_requested_attachments` cannot trigger
                // a duplicate `RequestImagePreview`.
                if self
                    .state
                    .cache_decoded_image_degraded(outcome.attachment_id, decoded)
                {
                    self.state.attachment_states.insert(
                        outcome.attachment_id,
                        AttachmentLoadState::Ready { local_path },
                    );
                    self.commit();
                }
            }
            ImagePreviewPhase::Complete { result } => {
                self.in_flight_image_previews.remove(&outcome.attachment_id);
                match result {
                    Ok((decoded, stored)) => {
                        self.image_preview_retries.remove(&outcome.attachment_id);
                        self.image_preview_attempts.remove(&outcome.attachment_id);
                        self.transient_failed_image_previews
                            .remove(&outcome.attachment_id);
                        if self
                            .state
                            .cache_decoded_image(outcome.attachment_id, decoded)
                        {
                            self.state.attachment_states.insert(
                                outcome.attachment_id,
                                AttachmentLoadState::Ready { local_path: stored },
                            );
                        } else if !self.state.has_decoded_image(outcome.attachment_id) {
                            self.state.attachment_states.insert(
                                outcome.attachment_id,
                                AttachmentLoadState::Failed(
                                    "decoded image exceeds cache budget".to_string(),
                                ),
                            );
                        }
                    }
                    Err(err) => {
                        if !self.state.has_decoded_image(outcome.attachment_id) {
                            self.state.attachment_states.insert(
                                outcome.attachment_id,
                                AttachmentLoadState::Failed(err.message),
                            );
                        }
                        if err.transient {
                            self.transient_failed_image_previews
                                .insert(outcome.attachment_id);
                            let attempts = self
                                .image_preview_attempts
                                .get(&outcome.attachment_id)
                                .copied()
                                .unwrap_or(0);
                            if usize::from(attempts) < self.config.image_preview_retry_delays.len()
                            {
                                let delay =
                                    self.config.image_preview_retry_delays[usize::from(attempts)];
                                self.image_preview_attempts
                                    .insert(outcome.attachment_id, attempts.saturating_add(1));
                                self.image_preview_retries.insert(
                                    outcome.attachment_id,
                                    ImagePreviewRetryEntry {
                                        next_retry_at: tokio::time::Instant::now() + delay,
                                        user_initiated: outcome.user_initiated,
                                        chat_generation: outcome.chat_generation,
                                    },
                                );
                            }
                        }
                    }
                }
                self.commit();
            }
        }
    }
}

struct CacheHealContext<'a> {
    http: &'a HttpClient,
    attachment_cache: Option<&'a AttachmentCache>,
    attachment_id: Uuid,
    session_epoch: u64,
    epoch_rx: &'a mut watch::Receiver<u64>,
    chat_cancel: &'a CancellationToken,
    max_dim: Option<u32>,
    max_bytes: Option<usize>,
}

async fn decode_after_cache_heal(
    ctx: CacheHealContext<'_>,
    cache_total_bytes: &mut Option<u64>,
) -> Result<(Arc<DecodedRgba>, Option<String>), ImagePreviewError> {
    let Some(cache) = ctx.attachment_cache else {
        return Err(ImagePreviewError {
            message: "corrupted image cache entry".to_string(),
            transient: false,
        });
    };
    let _ = cache.remove_background(ctx.attachment_id).await;
    match ensure_preview_cached_cancellable(
        ctx.http,
        cache,
        ctx.attachment_id,
        ctx.session_epoch,
        ctx.epoch_rx,
        ctx.chat_cancel,
    )
    .await
    {
        Ok((fresh_rel_path, total)) => {
            *cache_total_bytes = total;
            match read_cached_bytes(cache, ctx.attachment_id).await {
                Ok(Some(fresh_bytes)) => {
                    match AttachmentCache::decode_image_background(
                        fresh_bytes,
                        ctx.max_dim,
                        ctx.max_bytes,
                    )
                    .await
                    {
                        Ok(decoded) => Ok((decoded, Some(fresh_rel_path))),
                        Err(retry_err) => {
                            let _ = cache.remove_background(ctx.attachment_id).await;
                            *cache_total_bytes = cache.total_bytes_background().await.ok();
                            Err(ImagePreviewError {
                                message: retry_err.to_string(),
                                transient: false,
                            })
                        }
                    }
                }
                Ok(None) => {
                    *cache_total_bytes = cache.total_bytes_background().await.ok();
                    Err(ImagePreviewError {
                        message: "cached attachment missing".to_string(),
                        transient: false,
                    })
                }
                Err(retry_err) => {
                    let _ = cache.remove_background(ctx.attachment_id).await;
                    *cache_total_bytes = cache.total_bytes_background().await.ok();
                    Err(ImagePreviewError {
                        message: retry_err,
                        transient: false,
                    })
                }
            }
        }
        Err(PreviewDownloadFailure::Cancelled) => Err(ImagePreviewError {
            message: "image preview cancelled".to_string(),
            transient: false,
        }),
        Err(PreviewDownloadFailure::Error(retry_err)) => {
            *cache_total_bytes = cache.total_bytes_background().await.ok();
            Err(retry_err)
        }
    }
}
