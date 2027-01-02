//! Low-bandwidth (`Survival`) chat savings, persistent FIFO outbox orchestration,
//! resumable chunked attachment uploads, and B4 non-blocking two-phase GIF/image preview
//! pipeline extracted from `runtime.rs`.

use std::collections::{HashMap, HashSet};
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

use crate::http_client::{
    AttachmentVariant, DownloadedAttachmentVariant, HttpClient, HttpError, ProbeMeasurement,
    ResumableUploadSpec,
};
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

/// Best-effort timeout for aborting an active server-side resumable upload slot on cancel/logout.
pub(super) const RESUMABLE_UPLOAD_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// Thresholds matching server-side small-image pass-through (`<= 480 px` and `<= 40 KiB`) when
/// `X-Rudis-Variant` is omitted by an older server.
const SMALL_IMAGE_MAX_DIM_PX: u32 = 480;
const SMALL_IMAGE_MAX_BYTES: i64 = 40 * 1024;

/// Active server-side resumable upload session tracked for best-effort `DELETE /api/v1/uploads/{id}`
/// cleanup when the client aborts or logs out before completion.
#[derive(Clone)]
pub(super) struct ActiveResumableUpload {
    pub http: HttpClient,
    pub upload_id: Uuid,
}

/// Synchronized tracker for active resumable uploads. `generation` is incremented under the mutex
/// on every `drain_and_abort_in_flight_uploads` call so late `on_upload_id` callbacks from
/// already-aborted tasks cannot leak into `entries` and instead immediately trigger server-side
/// cleanup.
#[derive(Default)]
pub(super) struct ActiveResumableUploadsState {
    pub generation: u64,
    pub entries: HashMap<u64, ActiveResumableUpload>,
}

/// Status banner shown while the survival arbiter temporarily pauses the local camera.
const CAMERA_PAUSED_LOW_BW_BANNER: &str =
    "Camera paused to preserve voice quality on low bandwidth";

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
        /// `true` when the decoded image is a 480 px preview rather than the full original.
        is_preview: bool,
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
    pub request_id: u64,
    pub attachment_id: Uuid,
    pub user_initiated: bool,
    pub is_original_request: bool,
    pub phase: ImagePreviewPhase,
    pub cache_total_bytes: Option<u64>,
}

/// Scheduled auto-retry entry for a transiently failed image/GIF preview or original fetch.
#[derive(Clone, Copy, Debug)]
pub(super) struct ImagePreviewRetryEntry {
    pub next_retry_at: tokio::time::Instant,
    pub user_initiated: bool,
    pub chat_generation: u64,
    pub force_original: bool,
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
    use_preview_variant: bool,
    session_epoch: u64,
    epoch_rx: &mut watch::Receiver<u64>,
    chat_cancel: &CancellationToken,
) -> Result<DownloadedAttachmentVariant, PreviewDownloadFailure> {
    if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
        return Err(PreviewDownloadFailure::Cancelled);
    }
    let outcome = if use_preview_variant {
        tokio::select! {
            biased;
            _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
            () = chat_cancel.cancelled() => None,
            res = http.download_attachment_preview_with_variant(attachment_id) => Some(res),
        }
    } else {
        tokio::select! {
            biased;
            _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
            () = chat_cancel.cancelled() => None,
            res = http.download_attachment(attachment_id) => Some(res.map(|bytes| {
                DownloadedAttachmentVariant {
                    bytes,
                    variant: Some(AttachmentVariant::Original),
                }
            })),
        }
    };
    match outcome {
        None => Err(PreviewDownloadFailure::Cancelled),
        Some(Ok(downloaded)) => Ok(downloaded),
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
        for action in actions {
            match action {
                ArbiterAction::PauseLocalCamera => {
                    if let Err(err) = self.media.set_camera_enabled(false, cam.clone()) {
                        tracing::warn!("survival arbiter failed to pause local camera: {err}");
                    }
                    if let Some(active) = self.state.active_call.as_mut() {
                        active.camera_on = false;
                        let call_id = active.call_id;
                        if let Some(http) = self.http.clone() {
                            let req = UpdateCallStateRequest {
                                muted: None,
                                deafened: None,
                                camera_on: Some(false),
                            };
                            self.call_fsm.enqueue_call_state_update(&http, call_id, req);
                        }
                    }
                    self.state
                        .set_status_banner(Some(CAMERA_PAUSED_LOW_BW_BANNER.to_string()));
                }
                ArbiterAction::ResumeLocalCamera => {
                    match self.media.set_camera_enabled(true, cam.clone()) {
                        Ok(()) => {
                            if let Some(active) = self.state.active_call.as_mut() {
                                active.camera_on = true;
                                let call_id = active.call_id;
                                if let Some(http) = self.http.clone() {
                                    let req = UpdateCallStateRequest {
                                        muted: None,
                                        deafened: None,
                                        camera_on: Some(true),
                                    };
                                    self.call_fsm.enqueue_call_state_update(&http, call_id, req);
                                }
                            }
                            if self.state.status_banner.as_deref()
                                == Some(CAMERA_PAUSED_LOW_BW_BANNER)
                            {
                                self.state.set_status_banner(None);
                            } else {
                                self.state.bump_revision();
                            }
                        }
                        Err(err) => {
                            tracing::warn!("survival arbiter failed to resume local camera: {err}");
                        }
                    }
                }
                other => {
                    self.survival_arbiter.apply_actions(
                        std::slice::from_ref(other),
                        self.media.as_ref(),
                        cam.clone(),
                    );
                }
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
                                    let req = UpdateCallStateRequest {
                                        muted: None,
                                        deafened: None,
                                        camera_on: Some(true),
                                    };
                                    self.call_fsm.enqueue_call_state_update(&http, call_id, req);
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

    /// Aborts all in-flight upload tasks and drains tracked server-side resumable upload sessions
    /// so the caller can release them via `DELETE /api/v1/uploads/{upload_id}`.
    pub(super) fn drain_and_abort_in_flight_uploads(&mut self) -> Vec<ActiveResumableUpload> {
        for (_, handle) in self.in_flight_upload_tasks.drain() {
            handle.abort();
        }
        let mut guard = self
            .active_resumable_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.generation = guard.generation.wrapping_add(1);
        guard.entries.drain().map(|(_, entry)| entry).collect()
    }

    pub(super) fn current_resumable_upload_generation(&self) -> u64 {
        self.active_resumable_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    pub(super) fn track_resumable_upload_id(
        active_uploads: &std::sync::Mutex<ActiveResumableUploadsState>,
        upload_generation: u64,
        task_id: u64,
        http: &HttpClient,
        upload_id: Option<Uuid>,
    ) {
        let stale_abort = {
            let mut guard = active_uploads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match upload_id {
                Some(id) => {
                    if guard.generation != upload_generation {
                        Some(ActiveResumableUpload {
                            http: http.clone(),
                            upload_id: id,
                        })
                    } else {
                        guard.entries.insert(
                            task_id,
                            ActiveResumableUpload {
                                http: http.clone(),
                                upload_id: id,
                            },
                        );
                        None
                    }
                }
                None => {
                    if guard.generation == upload_generation {
                        guard.entries.remove(&task_id);
                    }
                    None
                }
            }
        };
        if let Some(active) = stale_abort {
            Self::spawn_abort_resumable_uploads(vec![active]);
        }
    }

    /// Spawns detached best-effort `DELETE /api/v1/uploads/{upload_id}` calls with a short timeout.
    pub(super) fn spawn_abort_resumable_uploads(uploads: Vec<ActiveResumableUpload>) {
        for active in uploads {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    RESUMABLE_UPLOAD_ABORT_TIMEOUT,
                    active.http.abort_resumable_upload(active.upload_id),
                )
                .await;
            });
        }
    }

    /// Aborts all in-flight upload tasks and spawns best-effort server-side cleanup for any active
    /// resumable uploads.
    pub(super) fn abort_in_flight_uploads(&mut self) {
        let uploads = self.drain_and_abort_in_flight_uploads();
        Self::spawn_abort_resumable_uploads(uploads);
    }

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
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let tx = self.attachment_upload_tx.clone();
        let active_uploads = Arc::clone(&self.active_resumable_uploads);
        let upload_generation = self.current_resumable_upload_generation();
        let net_mode = self.effective_network_mode;
        let use_resumable = net_mode == EffectiveNetworkMode::Survival
            || bytes.len() >= RESUMABLE_UPLOAD_THRESHOLD_BYTES;
        let chunk_size = if net_mode == EffectiveNetworkMode::Survival {
            SURVIVAL_UPLOAD_CHUNK_BYTES
        } else {
            NORMAL_UPLOAD_CHUNK_BYTES
        };

        let handle = tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = epoch_rx.wait_for(|&e| e != session_epoch) => None,
                result = async {
                    if use_resumable {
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
                        let tracker_map = Arc::clone(&active_uploads);
                        let tracker_http = http.clone();
                        http.upload_attachment_resumable_tracked(
                            &spec,
                            &bytes,
                            |_, _| {},
                            move |upload_id| {
                                Self::track_resumable_upload_id(
                                    &tracker_map,
                                    upload_generation,
                                    task_id,
                                    &tracker_http,
                                    upload_id,
                                );
                            },
                        )
                        .await
                    } else {
                        http.upload_attachment(chat_id, &filename, &mime_type, bytes, mode)
                            .await
                    }
                } => Some(result),
            };
            let removed = {
                let mut guard = active_uploads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.generation == upload_generation {
                    guard.entries.remove(&task_id)
                } else {
                    None
                }
            };
            if let Some(result) = outcome {
                let _ = tx.send(AttachmentUploadOutcome {
                    session_epoch,
                    task_id,
                    result,
                });
            } else if let Some(active) = removed {
                Self::spawn_abort_resumable_uploads(vec![active]);
            }
        });

        self.in_flight_upload_tasks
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
        let task_id = self.next_attachment_task_id;
        self.next_attachment_task_id = self.next_attachment_task_id.wrapping_add(1);
        let tx = self.attachment_op_tx.clone();
        let active_uploads = Arc::clone(&self.active_resumable_uploads);
        let upload_generation = self.current_resumable_upload_generation();
        let session_epoch = self.session_epoch;
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let net_mode = self.effective_network_mode;
        let chunk_size = if net_mode == EffectiveNetworkMode::Survival {
            SURVIVAL_UPLOAD_CHUNK_BYTES
        } else {
            NORMAL_UPLOAD_CHUNK_BYTES
        };

        struct DeleteSourceOnDrop(Option<std::path::PathBuf>);

        impl Drop for DeleteSourceOnDrop {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = std::fs::remove_file(p);
                }
            }
        }

        let mut delete_guard = DeleteSourceOnDrop(delete_source.then(|| path.clone()));

        let handle = tokio::spawn(async move {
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
                        let spec = ResumableUploadSpec {
                            chat_id,
                            client_upload_id: Uuid::new_v4(),
                            mode,
                            filename: &filename,
                            mime_type: &mime_type,
                            sha256_expected: None,
                            chunk_size,
                        };
                        let tracker_map = Arc::clone(&active_uploads);
                        let tracker_http = http.clone();
                        http.upload_attachment_resumable_from_file(
                            &spec,
                            &path,
                            |_, _| {},
                            move |upload_id| {
                                Self::track_resumable_upload_id(
                                    &tracker_map,
                                    upload_generation,
                                    task_id,
                                    &tracker_http,
                                    upload_id,
                                );
                            },
                        )
                        .await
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
            if let Some(p) = delete_guard.0.take() {
                let _ = tokio::fs::remove_file(&p).await;
            }
            let removed = {
                let mut guard = active_uploads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.generation == upload_generation {
                    guard.entries.remove(&task_id)
                } else {
                    None
                }
            };
            if let Some(result) = outcome {
                let _ = tx.send(AttachmentOpOutcome::UploadFromPath {
                    session_epoch,
                    task_id,
                    result,
                });
            } else if let Some(active) = removed {
                Self::spawn_abort_resumable_uploads(vec![active]);
            }
        });

        self.in_flight_upload_tasks
            .insert(task_id, handle.abort_handle());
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
        for (_, (_, handle)) in self.in_flight_image_preview_tasks.drain() {
            handle.abort();
        }
        for (_, (_, handle)) in self.in_flight_image_original_tasks.drain() {
            handle.abort();
        }
        self.image_preview_retries.clear();
        self.image_preview_attempts.clear();
        self.transient_failed_image_originals.clear();

        let cancelled_ids: Vec<Uuid> = self
            .in_flight_image_previews
            .drain()
            .chain(self.in_flight_image_originals.drain())
            .collect();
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

    /// Cancels any in-flight preview or original image load for `attachment_id`, clears pending
    /// retry/transient-failure tracking, and reverts `AttachmentLoadState::Loading` back to `Idle`.
    pub(super) fn cancel_image_preview_lowbw(&mut self, attachment_id: Uuid) {
        if let Some((_, handle)) = self.in_flight_image_preview_tasks.remove(&attachment_id) {
            handle.abort();
        }
        if let Some((_, handle)) = self.in_flight_image_original_tasks.remove(&attachment_id) {
            handle.abort();
        }
        self.in_flight_image_previews.remove(&attachment_id);
        self.in_flight_image_originals.remove(&attachment_id);
        self.image_preview_retries.remove(&attachment_id);
        self.image_preview_attempts.remove(&attachment_id);
        self.transient_failed_image_previews.remove(&attachment_id);
        self.transient_failed_image_originals.remove(&attachment_id);

        if matches!(
            self.state.attachment_states.get(&attachment_id),
            Some(AttachmentLoadState::Loading { .. })
        ) {
            self.state
                .attachment_states
                .insert(attachment_id, AttachmentLoadState::Idle);
            self.commit();
        }
    }

    /// Resets transiently failed image/GIF preview states to `Idle` upon `HelloAck` so previously
    /// failed GIFs immediately recover without staying stuck on ThumbHash, and re-triggers any
    /// transiently failed full-original Lightbox upgrades.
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

        if !self.is_suspended()
            && let Some(http) = self.http.clone()
        {
            let transient_original_ids: Vec<Uuid> =
                self.transient_failed_image_originals.drain().collect();
            for att_id in transient_original_ids {
                if !self.state.has_full_original_decoded_image(att_id) {
                    self.spawn_request_image_preview_inner(
                        http.clone(),
                        att_id,
                        true,
                        false,
                        false,
                        true,
                    );
                }
            }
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
            let cache_only = !entry.force_original
                && self.effective_network_mode == EffectiveNetworkMode::Survival
                && !entry.user_initiated;
            self.spawn_request_image_preview_inner(
                http.clone(),
                att_id,
                entry.user_initiated,
                true,
                cache_only,
                entry.force_original,
            );
        }
    }

    pub(super) fn spawn_request_image_preview_lowbw(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
        user_initiated: bool,
    ) {
        let is_degraded_promotion = self.state.has_decoded_image(attachment_id)
            && !self.state.has_full_decoded_image(attachment_id);
        if self.effective_network_mode == EffectiveNetworkMode::Survival
            && !user_initiated
            && !is_degraded_promotion
        {
            return;
        }
        if user_initiated {
            self.image_preview_attempts.remove(&attachment_id);
            self.image_preview_retries.remove(&attachment_id);
        }
        let cache_only =
            self.effective_network_mode == EffectiveNetworkMode::Survival && !user_initiated;
        self.spawn_request_image_preview_inner(
            http,
            attachment_id,
            user_initiated,
            false,
            cache_only,
            false,
        );
    }

    pub(super) fn spawn_request_image_original_lowbw(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
    ) {
        self.spawn_request_image_preview_inner(http, attachment_id, true, false, false, true);
    }

    fn is_gif_attachment(&self, attachment_id: Uuid) -> bool {
        let is_gif = |mime: &str| mime.trim().eq_ignore_ascii_case("image/gif");
        if self
            .state
            .pending_uploads
            .iter()
            .any(|att| att.id == attachment_id && is_gif(&att.mime_type))
        {
            return true;
        }
        self.state
            .messages_by_chat
            .values()
            .flat_map(|msgs| msgs.iter())
            .flat_map(|msg| msg.attachments.iter())
            .any(|att| att.id == attachment_id && is_gif(&att.mime_type))
    }

    fn is_small_original_image_attachment(&self, attachment_id: Uuid) -> bool {
        let is_small = |att: &rudis_proto::AttachmentDto| {
            att.id == attachment_id
                && att.size_bytes > 0
                && att.size_bytes <= SMALL_IMAGE_MAX_BYTES
                && matches!(
                    (att.width, att.height),
                    (Some(w), Some(h))
                        if w > 0
                            && h > 0
                            && w <= SMALL_IMAGE_MAX_DIM_PX
                            && h <= SMALL_IMAGE_MAX_DIM_PX
                )
        };
        if self.state.pending_uploads.iter().any(is_small) {
            return true;
        }
        self.state
            .messages_by_chat
            .values()
            .flat_map(|msgs| msgs.iter())
            .flat_map(|msg| msg.attachments.iter())
            .any(is_small)
    }

    fn spawn_request_image_preview_inner(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
        user_initiated: bool,
        is_retry: bool,
        cache_only: bool,
        force_original: bool,
    ) {
        if force_original {
            if self.state.has_full_original_decoded_image(attachment_id) {
                let _ = self.state.get_decoded_image(attachment_id);
                return;
            }
            if !self.in_flight_image_originals.insert(attachment_id) {
                return;
            }
            if !is_retry {
                self.image_preview_retries.remove(&attachment_id);
                self.image_preview_attempts.remove(&attachment_id);
                self.transient_failed_image_originals.remove(&attachment_id);
            }
        } else {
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
        }
        if !self.state.has_decoded_image(attachment_id) {
            self.state.attachment_states.insert(
                attachment_id,
                AttachmentLoadState::Loading { progress_pct: None },
            );
            self.commit();
        }

        self.next_image_preview_request_id = self.next_image_preview_request_id.wrapping_add(1);
        if self.next_image_preview_request_id == 0 {
            self.next_image_preview_request_id = 1;
        }
        let request_id = self.next_image_preview_request_id;

        let tx = self.image_preview_tx.clone();
        let sem = Arc::clone(&self.image_preview_sem);
        let session_epoch = self.session_epoch;
        let chat_generation = self.chat_generation;
        let mut epoch_rx = self.session_epoch_tx.subscribe();
        let chat_cancel = self.active_chat_cancel.clone();
        let attachment_cache = self.state.attachment_cache.clone();
        let use_preview_variant = !force_original && !self.is_gif_attachment(attachment_id);
        let metadata_is_small_original = self.is_small_original_image_attachment(attachment_id);
        let max_dim = self.config.max_decoded_image_dim;
        let max_bytes = Some(self.state.decoded_image_max_bytes());

        let handle = tokio::spawn(async move {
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
                    request_id,
                    attachment_id,
                    user_initiated,
                    is_original_request: force_original,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes: None,
                });
                return;
            };
            if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    request_id,
                    attachment_id,
                    user_initiated,
                    is_original_request: force_original,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes: None,
                });
                return;
            }

            let cached_original = if let Some(cache) = attachment_cache.clone() {
                let rel_path = cache.rel_path_for(attachment_id);
                match tokio::task::spawn_blocking(move || cache.get(attachment_id)).await {
                    Ok(Ok(Some(bytes))) => Some((bytes, Some(rel_path))),
                    _ => None,
                }
            } else {
                None
            };

            let cached_preview = if cached_original.is_none()
                && use_preview_variant
                && let Some(cache) = attachment_cache.clone()
            {
                match tokio::task::spawn_blocking(move || cache.get_preview(attachment_id)).await {
                    Ok(Ok(Some(bytes))) => Some(bytes),
                    _ => None,
                }
            } else {
                None
            };

            let mut cache_total_bytes = None;
            let (fetched, from_cache, from_preview_cache, mut is_preview) = if let Some(hit) =
                cached_original
            {
                (Ok(hit), true, false, false)
            } else if let Some(bytes) = cached_preview {
                // Keep `local_path: None` so saving/lightbox never mistakes the 480px
                // preview for the full original attachment.
                (Ok((bytes, None)), true, true, true)
            } else if cache_only {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    request_id,
                    attachment_id,
                    user_initiated,
                    is_original_request: force_original,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes,
                });
                return;
            } else if use_preview_variant {
                match download_preview_cancellable(
                    &http,
                    attachment_id,
                    true,
                    session_epoch,
                    &mut epoch_rx,
                    &chat_cancel,
                )
                .await
                {
                    Ok(downloaded) => {
                        if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                            let _ = tx.send(ImagePreviewOutcome {
                                session_epoch,
                                chat_generation,
                                request_id,
                                attachment_id,
                                user_initiated,
                                is_original_request: force_original,
                                phase: ImagePreviewPhase::Cancelled,
                                cache_total_bytes,
                            });
                            return;
                        }
                        let served_original = match downloaded.variant {
                            Some(AttachmentVariant::Original) => true,
                            Some(AttachmentVariant::Preview) => false,
                            None => metadata_is_small_original,
                        };
                        let bytes = downloaded.bytes;
                        if served_original {
                            let stored = if let Some(cache) = attachment_cache.as_ref() {
                                let stored = cache
                                    .put_background(attachment_id, bytes.clone())
                                    .await
                                    .ok();
                                cache_total_bytes = cache.total_bytes_background().await.ok();
                                stored
                            } else {
                                None
                            };
                            (Ok((bytes, stored)), false, false, false)
                        } else {
                            if let Some(cache) = attachment_cache.as_ref() {
                                let _ = cache
                                    .put_preview_background(attachment_id, bytes.clone())
                                    .await;
                                cache_total_bytes = cache.total_bytes_background().await.ok();
                            }
                            (Ok((bytes, None)), false, false, true)
                        }
                    }
                    Err(PreviewDownloadFailure::Cancelled) => {
                        let _ = tx.send(ImagePreviewOutcome {
                            session_epoch,
                            chat_generation,
                            request_id,
                            attachment_id,
                            user_initiated,
                            is_original_request: force_original,
                            phase: ImagePreviewPhase::Cancelled,
                            cache_total_bytes,
                        });
                        return;
                    }
                    Err(PreviewDownloadFailure::Error(err)) => (Err(err), false, false, true),
                }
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
                            Ok(Some(bytes)) => (Ok((bytes, Some(rel_path))), false, false, false),
                            Ok(None) => (
                                Err(ImagePreviewError {
                                    message: "cached attachment missing".to_string(),
                                    transient: false,
                                }),
                                false,
                                false,
                                false,
                            ),
                            Err(err) => (
                                Err(ImagePreviewError {
                                    message: err,
                                    transient: false,
                                }),
                                false,
                                false,
                                false,
                            ),
                        }
                    }
                    Err(PreviewDownloadFailure::Cancelled) => {
                        let _ = tx.send(ImagePreviewOutcome {
                            session_epoch,
                            chat_generation,
                            request_id,
                            attachment_id,
                            user_initiated,
                            is_original_request: force_original,
                            phase: ImagePreviewPhase::Cancelled,
                            cache_total_bytes,
                        });
                        return;
                    }
                    Err(PreviewDownloadFailure::Error(err)) => (Err(err), false, false, false),
                }
            } else {
                match download_preview_cancellable(
                    &http,
                    attachment_id,
                    false,
                    session_epoch,
                    &mut epoch_rx,
                    &chat_cancel,
                )
                .await
                {
                    Ok(downloaded) => (Ok((downloaded.bytes, None)), false, false, false),
                    Err(PreviewDownloadFailure::Cancelled) => {
                        let _ = tx.send(ImagePreviewOutcome {
                            session_epoch,
                            chat_generation,
                            request_id,
                            attachment_id,
                            user_initiated,
                            is_original_request: force_original,
                            phase: ImagePreviewPhase::Cancelled,
                            cache_total_bytes,
                        });
                        return;
                    }
                    Err(PreviewDownloadFailure::Error(err)) => (Err(err), false, false, false),
                }
            };

            if *epoch_rx.borrow() != session_epoch || chat_cancel.is_cancelled() {
                let _ = tx.send(ImagePreviewOutcome {
                    session_epoch,
                    chat_generation,
                    request_id,
                    attachment_id,
                    user_initiated,
                    is_original_request: force_original,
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
                                        request_id,
                                        attachment_id,
                                        user_initiated,
                                        is_original_request: force_original,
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
                                        request_id,
                                        attachment_id,
                                        user_initiated,
                                        is_original_request: force_original,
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
                            Err(_) if from_preview_cache && !cache_only => {
                                decode_after_preview_cache_heal(
                                    PreviewCacheHealContext {
                                        http: &http,
                                        attachment_cache: attachment_cache.as_ref(),
                                        attachment_id,
                                        session_epoch,
                                        epoch_rx: &mut epoch_rx,
                                        chat_cancel: &chat_cancel,
                                        max_dim,
                                        max_bytes,
                                        metadata_is_small_original,
                                    },
                                    &mut cache_total_bytes,
                                    &mut is_preview,
                                )
                                .await
                            }
                            Err(_) if from_cache && !cache_only => {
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
                                if is_preview {
                                    if let Some(cache) = attachment_cache.as_ref() {
                                        let _ =
                                            cache.remove_preview_background(attachment_id).await;
                                        cache_total_bytes =
                                            cache.total_bytes_background().await.ok();
                                    }
                                } else if let Some(cache) = attachment_cache.as_ref() {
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
                            Err(_) if from_preview_cache && !cache_only => {
                                decode_after_preview_cache_heal(
                                    PreviewCacheHealContext {
                                        http: &http,
                                        attachment_cache: attachment_cache.as_ref(),
                                        attachment_id,
                                        session_epoch,
                                        epoch_rx: &mut epoch_rx,
                                        chat_cancel: &chat_cancel,
                                        max_dim,
                                        max_bytes,
                                        metadata_is_small_original,
                                    },
                                    &mut cache_total_bytes,
                                    &mut is_preview,
                                )
                                .await
                            }
                            Err(_) if from_cache && !cache_only => {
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
                                if is_preview {
                                    if let Some(cache) = attachment_cache.as_ref() {
                                        let _ =
                                            cache.remove_preview_background(attachment_id).await;
                                        cache_total_bytes =
                                            cache.total_bytes_background().await.ok();
                                    }
                                } else if let Some(cache) = attachment_cache.as_ref() {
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
                    request_id,
                    attachment_id,
                    user_initiated,
                    is_original_request: force_original,
                    phase: ImagePreviewPhase::Cancelled,
                    cache_total_bytes,
                });
                return;
            }

            let _ = tx.send(ImagePreviewOutcome {
                session_epoch,
                chat_generation,
                request_id,
                attachment_id,
                user_initiated,
                is_original_request: force_original,
                phase: ImagePreviewPhase::Complete {
                    result: final_result,
                    is_preview,
                },
                cache_total_bytes,
            });
        });
        if force_original {
            if let Some((_, prev)) = self
                .in_flight_image_original_tasks
                .insert(attachment_id, (request_id, handle.abort_handle()))
            {
                prev.abort();
            }
        } else if let Some((_, prev)) = self
            .in_flight_image_preview_tasks
            .insert(attachment_id, (request_id, handle.abort_handle()))
        {
            prev.abort();
        }
    }

    pub(super) fn handle_image_preview_outcome_lowbw(&mut self, outcome: ImagePreviewOutcome) {
        // Double guard: discard stale outcomes from prior sessions or prior chats.
        if outcome.session_epoch != self.session_epoch
            || outcome.chat_generation != self.chat_generation
        {
            return;
        }
        // Guard against ABA races (Request -> Cancel -> Request): ignore any outcome whose
        // request_id does not match the currently tracked in-flight task for this attachment.
        let is_current_request = if outcome.is_original_request {
            self.in_flight_image_original_tasks
                .get(&outcome.attachment_id)
                .is_some_and(|(id, _)| *id == outcome.request_id)
        } else {
            self.in_flight_image_preview_tasks
                .get(&outcome.attachment_id)
                .is_some_and(|(id, _)| *id == outcome.request_id)
        };
        if !is_current_request {
            return;
        }
        if self.http.is_none() {
            if outcome.is_original_request {
                self.in_flight_image_originals
                    .remove(&outcome.attachment_id);
                self.in_flight_image_original_tasks
                    .remove(&outcome.attachment_id);
            } else {
                self.in_flight_image_previews.remove(&outcome.attachment_id);
                self.in_flight_image_preview_tasks
                    .remove(&outcome.attachment_id);
            }
            return;
        }
        if let Some(total) = outcome.cache_total_bytes {
            self.state.media_cache_bytes = total;
        }

        match outcome.phase {
            ImagePreviewPhase::Cancelled => {
                if outcome.is_original_request {
                    self.in_flight_image_originals
                        .remove(&outcome.attachment_id);
                    self.in_flight_image_original_tasks
                        .remove(&outcome.attachment_id);
                } else {
                    self.in_flight_image_previews.remove(&outcome.attachment_id);
                    self.in_flight_image_preview_tasks
                        .remove(&outcome.attachment_id);
                }
                if !self
                    .in_flight_image_previews
                    .contains(&outcome.attachment_id)
                    && !self
                        .in_flight_image_originals
                        .contains(&outcome.attachment_id)
                    && matches!(
                        self.state.attachment_states.get(&outcome.attachment_id),
                        Some(AttachmentLoadState::Loading { .. })
                    )
                {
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
                let still_tracked = if outcome.is_original_request {
                    self.in_flight_image_originals
                        .contains(&outcome.attachment_id)
                } else {
                    self.in_flight_image_previews
                        .contains(&outcome.attachment_id)
                };
                if !still_tracked {
                    return;
                }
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
            ImagePreviewPhase::Complete { result, is_preview } => {
                let was_tracked = if outcome.is_original_request {
                    self.in_flight_image_original_tasks
                        .remove(&outcome.attachment_id);
                    self.in_flight_image_originals
                        .remove(&outcome.attachment_id)
                } else {
                    self.in_flight_image_preview_tasks
                        .remove(&outcome.attachment_id);
                    self.in_flight_image_previews.remove(&outcome.attachment_id)
                };
                if !was_tracked {
                    return;
                }
                match result {
                    Ok((decoded, stored)) => {
                        if !is_preview {
                            self.image_preview_retries.remove(&outcome.attachment_id);
                            self.image_preview_attempts.remove(&outcome.attachment_id);
                            self.transient_failed_image_originals
                                .remove(&outcome.attachment_id);
                        } else if self
                            .image_preview_retries
                            .get(&outcome.attachment_id)
                            .is_some_and(|entry| !entry.force_original)
                        {
                            self.image_preview_retries.remove(&outcome.attachment_id);
                            self.image_preview_attempts.remove(&outcome.attachment_id);
                        }
                        self.transient_failed_image_previews
                            .remove(&outcome.attachment_id);
                        if is_preview
                            && self
                                .state
                                .has_full_original_decoded_image(outcome.attachment_id)
                        {
                            // A full original already landed; never downgrade it to a 480 px preview.
                        } else {
                            let inserted = if is_preview {
                                self.state
                                    .cache_decoded_image_preview(outcome.attachment_id, decoded)
                            } else {
                                self.state
                                    .cache_decoded_image(outcome.attachment_id, decoded)
                            };
                            if inserted {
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
                    }
                    Err(err) => {
                        if !self.state.has_decoded_image(outcome.attachment_id) {
                            self.state.attachment_states.insert(
                                outcome.attachment_id,
                                AttachmentLoadState::Failed(err.message),
                            );
                        }
                        if err.transient {
                            if outcome.is_original_request {
                                self.transient_failed_image_originals
                                    .insert(outcome.attachment_id);
                            } else {
                                self.transient_failed_image_previews
                                    .insert(outcome.attachment_id);
                            }
                            let keep_existing_original_retry = !outcome.is_original_request
                                && self
                                    .image_preview_retries
                                    .get(&outcome.attachment_id)
                                    .is_some_and(|entry| entry.force_original);
                            if !keep_existing_original_retry {
                                let attempts = self
                                    .image_preview_attempts
                                    .get(&outcome.attachment_id)
                                    .copied()
                                    .unwrap_or(0);
                                if usize::from(attempts)
                                    < self.config.image_preview_retry_delays.len()
                                {
                                    let delay = self.config.image_preview_retry_delays
                                        [usize::from(attempts)];
                                    self.image_preview_attempts
                                        .insert(outcome.attachment_id, attempts.saturating_add(1));
                                    self.image_preview_retries.insert(
                                        outcome.attachment_id,
                                        ImagePreviewRetryEntry {
                                            next_retry_at: tokio::time::Instant::now() + delay,
                                            user_initiated: outcome.user_initiated,
                                            chat_generation: outcome.chat_generation,
                                            force_original: outcome.is_original_request,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
                self.commit();
            }
        }
    }
}

struct PreviewCacheHealContext<'a> {
    http: &'a HttpClient,
    attachment_cache: Option<&'a AttachmentCache>,
    attachment_id: Uuid,
    session_epoch: u64,
    epoch_rx: &'a mut watch::Receiver<u64>,
    chat_cancel: &'a CancellationToken,
    max_dim: Option<u32>,
    max_bytes: Option<usize>,
    metadata_is_small_original: bool,
}

async fn decode_after_preview_cache_heal(
    ctx: PreviewCacheHealContext<'_>,
    cache_total_bytes: &mut Option<u64>,
    is_preview: &mut bool,
) -> Result<(Arc<DecodedRgba>, Option<String>), ImagePreviewError> {
    if let Some(cache) = ctx.attachment_cache {
        let _ = cache.remove_preview_background(ctx.attachment_id).await;
    }
    match download_preview_cancellable(
        ctx.http,
        ctx.attachment_id,
        true,
        ctx.session_epoch,
        ctx.epoch_rx,
        ctx.chat_cancel,
    )
    .await
    {
        Ok(downloaded) => {
            let served_original = match downloaded.variant {
                Some(AttachmentVariant::Original) => true,
                Some(AttachmentVariant::Preview) => false,
                None => ctx.metadata_is_small_original,
            };
            let fresh_bytes = downloaded.bytes;
            let stored = if served_original {
                *is_preview = false;
                if let Some(cache) = ctx.attachment_cache {
                    let stored = cache
                        .put_background(ctx.attachment_id, fresh_bytes.clone())
                        .await
                        .ok();
                    *cache_total_bytes = cache.total_bytes_background().await.ok();
                    stored
                } else {
                    None
                }
            } else {
                if let Some(cache) = ctx.attachment_cache {
                    let _ = cache
                        .put_preview_background(ctx.attachment_id, fresh_bytes.clone())
                        .await;
                    *cache_total_bytes = cache.total_bytes_background().await.ok();
                }
                None
            };
            match AttachmentCache::decode_image_background(fresh_bytes, ctx.max_dim, ctx.max_bytes)
                .await
            {
                Ok(decoded) => Ok((decoded, stored)),
                Err(retry_err) => {
                    if let Some(cache) = ctx.attachment_cache {
                        if served_original {
                            let _ = cache.remove_background(ctx.attachment_id).await;
                        } else {
                            let _ = cache.remove_preview_background(ctx.attachment_id).await;
                        }
                        *cache_total_bytes = cache.total_bytes_background().await.ok();
                    }
                    Err(ImagePreviewError {
                        message: retry_err.to_string(),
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
            if let Some(cache) = ctx.attachment_cache {
                *cache_total_bytes = cache.total_bytes_background().await.ok();
            }
            Err(retry_err)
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_media::DecodedRgba;
    use rudis_proto::{CallKind, CallStatus, EffectiveNetworkMode, UpdateCallStateRequest};
    use tokio::net::TcpListener;
    use tokio::sync::{broadcast, mpsc, watch};
    use uuid::Uuid;

    use super::{
        CAMERA_PAUSED_LOW_BW_BANNER, ImagePreviewError, ImagePreviewOutcome, ImagePreviewPhase,
        ImagePreviewRetryEntry,
    };
    use crate::http_client::{HttpClient, SessionTokens};
    use crate::runtime::{CoreRuntimeConfig, CoreWorker, SharedRenderTelemetry, WorkerDeps};
    use crate::store::{AppState, AttachmentCache};
    use crate::survival_arbiter::ArbiterAction;
    use crate::telemetry::DEFAULT_TELEMETRY_RETRY_BASE_DELAY;
    use crate::traits::{
        BoxFuture, CountingUiWaker, DeviceId, FrameSink, InMemorySecretStore, InMemoryStorage,
        JoinParams, MediaDevice, MediaEngine, MediaEngineError, MediaEvent, MockMediaEngine,
        NoopNotificationSink, VoiceMode,
    };
    use crate::ui_contract::{ActiveCallState, AttachmentLoadState, CoreCommand};

    struct ToggleFailCameraMedia {
        inner: MockMediaEngine,
        fail_enable: AtomicBool,
        camera_calls: Mutex<Vec<bool>>,
    }

    impl ToggleFailCameraMedia {
        fn new() -> Self {
            Self {
                inner: MockMediaEngine::new(),
                fail_enable: AtomicBool::new(false),
                camera_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl MediaEngine for ToggleFailCameraMedia {
        fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_audio_inputs()
        }

        fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_audio_outputs()
        }

        fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_cameras()
        }

        fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.inner.set_audio_input(device_id)
        }

        fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.inner.set_audio_output(device_id)
        }

        fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.inner.start_mic_test(device_id)
        }

        fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
            self.inner.stop_mic_test()
        }

        fn start_camera_preview(
            &self,
            device_id: Option<DeviceId>,
        ) -> Result<(), MediaEngineError> {
            self.inner.start_camera_preview(device_id)
        }

        fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
            self.inner.stop_camera_preview()
        }

        fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.join_room(params)
        }

        fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.refresh_token(token)
        }

        fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.leave_room()
        }

        fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
            self.inner.set_mic_muted(muted)
        }

        fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
            self.inner.set_deafened(deafened)
        }

        fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
            self.inner.set_voice_mode(mode)
        }

        fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
            self.inner.set_peer_volume(user_id, gain)
        }

        fn set_camera_enabled(
            &self,
            enabled: bool,
            device_id: Option<DeviceId>,
        ) -> Result<(), MediaEngineError> {
            self.camera_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(enabled);
            if enabled && self.fail_enable.load(Ordering::SeqCst) {
                return Err(MediaEngineError::OperationFailed(
                    "camera hardware busy".to_string(),
                ));
            }
            self.inner.set_camera_enabled(enabled, device_id)
        }

        fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
            self.inner.subscribe_events()
        }

        fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
            self.inner.poll_video_frames(sink);
        }
    }

    fn make_worker_with_media(media: Arc<dyn MediaEngine>) -> CoreWorker {
        let state = AppState::new();
        let initial_snapshot = Arc::new(state.snapshot());
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, _snapshot_rx) = watch::channel(initial_snapshot);
        CoreWorker::new(
            state,
            WorkerDeps {
                storage: Arc::new(InMemoryStorage::new()),
                secret_store: Arc::new(InMemorySecretStore::new()),
                media,
                notifications: Arc::new(NoopNotificationSink),
                waker: Arc::new(CountingUiWaker::new()),
                snapshot_tx,
                cmd_rx,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        )
    }

    fn encode_minimal_animated_gif(w: u16, h: u16, frame_count: usize) -> Vec<u8> {
        let mut lzw_bytes = Vec::new();
        let mut bit_buf: u32 = 0;
        let mut bit_count: u32 = 0;
        let mut push_code = |code: u16, size: u32| {
            bit_buf |= u32::from(code) << bit_count;
            bit_count += size;
            while bit_count >= 8 {
                lzw_bytes.push((bit_buf & 0xFF) as u8);
                bit_buf >>= 8;
                bit_count -= 8;
            }
        };

        let mut rem = usize::from(w) * usize::from(h);
        let mut code_size: u32 = 3;
        let mut next_code: u16 = 6;
        let mut cur_len: usize = 1;
        let mut first_after_clear = true;
        push_code(4, code_size);

        while rem > 0 {
            let take = rem.min(cur_len);
            let code = if take == 1 { 0 } else { (take + 4) as u16 };
            push_code(code, code_size);
            rem -= take;
            if first_after_clear {
                first_after_clear = false;
            } else {
                next_code += 1;
                if next_code == (1 << code_size) && code_size < 12 {
                    code_size += 1;
                }
            }
            if rem > 0 {
                if next_code >= 4096 {
                    push_code(4, code_size);
                    code_size = 3;
                    next_code = 6;
                    cur_len = 1;
                    first_after_clear = true;
                } else {
                    cur_len += 1;
                }
            }
        }
        push_code(5, code_size);
        if bit_count > 0 {
            lzw_bytes.push((bit_buf & 0xFF) as u8);
        }

        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&[0x80, 0x00, 0x00]);
        out.extend_from_slice(&[0x20, 0xD0, 0x80, 0x00, 0x00, 0x00]);

        for _ in 0..frame_count {
            out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
            out.push(0x2C);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.push(0x00);
            out.push(2);
            for chunk in lzw_bytes.chunks(255) {
                out.push(chunk.len() as u8);
                out.extend_from_slice(chunk);
            }
            out.push(0x00);
        }
        out.push(0x3B);
        out
    }

    #[tokio::test]
    async fn survival_arbiter_pause_resume_syncs_call_state_and_manages_banner() {
        let recorded = Arc::new(Mutex::new(Vec::<Option<bool>>::new()));
        let recorded_srv = Arc::clone(&recorded);
        let app = Router::new().route(
            "/api/v1/calls/{call_id}/state",
            post(move |Json(req): Json<UpdateCallStateRequest>| {
                let recorded_srv = Arc::clone(&recorded_srv);
                async move {
                    recorded_srv
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(req.camera_on);
                    StatusCode::NO_CONTENT
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind call state mock server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = HttpClient::new(&format!("http://{addr}")).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let media = Arc::new(ToggleFailCameraMedia::new());
        let mut worker = make_worker_with_media(Arc::clone(&media) as Arc<dyn MediaEngine>);
        worker.http = Some(http);
        let call_id = Uuid::new_v4();
        worker.state.active_call = Some(ActiveCallState {
            call_id,
            chat_id: Uuid::new_v4(),
            kind: CallKind::Dm,
            status: CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: true,
            local_screen_share: None,
            participants: Vec::new(),
        });

        // 1. PauseLocalCamera disables camera, sets banner, and syncs camera_on=false to server.
        worker.apply_arbiter_actions(&[ArbiterAction::PauseLocalCamera]);
        assert!(
            !worker
                .state
                .active_call
                .as_ref()
                .expect("active call")
                .camera_on
        );
        assert_eq!(
            worker.state.status_banner.as_deref(),
            Some(CAMERA_PAUSED_LOW_BW_BANNER)
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !recorded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pause call state sync delivered");
        assert_eq!(
            *recorded.lock().unwrap_or_else(|e| e.into_inner()),
            vec![Some(false)]
        );

        // 2. ResumeLocalCamera failure must NOT flip camera_on, must NOT sync true, and must NOT clear banner.
        media.fail_enable.store(true, Ordering::SeqCst);
        worker.apply_arbiter_actions(&[ArbiterAction::ResumeLocalCamera]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !worker
                .state
                .active_call
                .as_ref()
                .expect("active call")
                .camera_on
        );
        assert_eq!(
            worker.state.status_banner.as_deref(),
            Some(CAMERA_PAUSED_LOW_BW_BANNER)
        );
        assert_eq!(
            *recorded.lock().unwrap_or_else(|e| e.into_inner()),
            vec![Some(false)]
        );

        // 3. ResumeLocalCamera success enables camera, clears pause banner, and syncs camera_on=true.
        media.fail_enable.store(false, Ordering::SeqCst);
        worker.apply_arbiter_actions(&[ArbiterAction::ResumeLocalCamera]);
        assert!(
            worker
                .state
                .active_call
                .as_ref()
                .expect("active call")
                .camera_on
        );
        assert!(worker.state.status_banner.is_none());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if recorded.lock().unwrap_or_else(|e| e.into_inner()).len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("resume call state sync delivered");
        assert_eq!(
            *recorded.lock().unwrap_or_else(|e| e.into_inner()),
            vec![Some(false), Some(true)]
        );

        // 4. ResumeLocalCamera must not clobber an unrelated status banner.
        worker
            .state
            .set_status_banner(Some("Unrelated error".to_string()));
        worker.apply_arbiter_actions(&[ArbiterAction::ResumeLocalCamera]);
        assert_eq!(
            worker.state.status_banner.as_deref(),
            Some("Unrelated error")
        );
        assert_eq!(
            *media.camera_calls.lock().unwrap_or_else(|e| e.into_inner()),
            vec![false, true, true, true]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn survival_degraded_gif_promotes_from_cache_after_chat_switch_a_b_a() {
        let http_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_srv = Arc::clone(&http_hits);
        let app = Router::new().fallback(move || {
            let http_hits_srv = Arc::clone(&http_hits_srv);
            async move {
                http_hits_srv.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fallback server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        worker.effective_network_mode = EffectiveNetworkMode::Survival;

        let cache = AttachmentCache::new(
            Arc::new(InMemoryStorage::new()),
            &server_url,
            Uuid::new_v4(),
        );
        let gif_id = Uuid::new_v4();
        let gif_bytes = encode_minimal_animated_gif(4, 4, 2);
        let rel_path = cache.put(gif_id, &gif_bytes).expect("cache gif bytes");
        worker.state.attachment_cache = Some(cache);

        // Simulate Phase 1 (FirstFrameStatic) completed in Chat A while Phase 2 is still in flight.
        worker.in_flight_image_previews.insert(gif_id);
        let dummy_task = tokio::spawn(std::future::pending::<()>());
        worker
            .in_flight_image_preview_tasks
            .insert(gif_id, (1, dummy_task.abort_handle()));
        let static_frame = Arc::new(DecodedRgba {
            w: 4,
            h: 4,
            has_alpha: false,
            rgba: vec![255; 4 * 4 * 4],
            frames: Vec::new(),
        });
        worker.handle_image_preview_outcome_lowbw(ImagePreviewOutcome {
            session_epoch: worker.session_epoch,
            chat_generation: worker.chat_generation,
            request_id: 1,
            attachment_id: gif_id,
            user_initiated: true,
            is_original_request: false,
            phase: ImagePreviewPhase::FirstFrameStatic {
                decoded: static_frame,
                local_path: Some(rel_path),
            },
            cache_total_bytes: None,
        });
        assert!(worker.state.has_decoded_image(gif_id));
        assert!(!worker.state.has_full_decoded_image(gif_id));
        assert!(matches!(
            worker.state.attachment_states.get(&gif_id),
            Some(AttachmentLoadState::Ready { .. })
        ));

        // Switch Chat A -> B (cancels Phase 2 and clears in_flight_image_previews), then B -> A.
        worker.on_chat_switched_for_previews();
        assert!(worker.in_flight_image_previews.is_empty());
        worker.on_chat_switched_for_previews();

        // Unloaded attachments must still be blocked from auto-loading in Survival.
        let unloaded_id = Uuid::new_v4();
        worker.spawn_request_image_preview_lowbw(http.clone(), unloaded_id, false);
        assert!(!worker.in_flight_image_previews.contains(&unloaded_id));

        // Returning to Chat A emits PromoteStatic (user_initiated: false) for the degraded GIF.
        worker.spawn_request_image_preview_lowbw(http, gif_id, false);
        assert!(worker.in_flight_image_previews.contains(&gif_id));

        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("degraded gif promotion completes");

        assert!(worker.state.has_full_decoded_image(gif_id));
        let promoted = worker
            .state
            .get_decoded_image(gif_id)
            .expect("promoted gif cached");
        assert!(
            promoted.is_animated(),
            "degraded GIF must promote back to animated after A->B->A in Survival"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "cache-only degraded GIF promotion must not spend Survival network bandwidth"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn inline_raster_preview_uses_variant_preview_and_keeps_original_cache_separate() {
        use axum::extract::Query;
        use axum::routing::get;
        use rudis_proto::{AttachmentDto, AttachmentKind};
        use std::collections::HashMap;

        let raster_id = Uuid::new_v4();
        let gif_id = Uuid::new_v4();
        let preview_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(4, 4, 1), 16, 256, 4)
                .expect("encode test webp")
                .webp_bytes;
        let gif_bytes = encode_minimal_animated_gif(4, 4, 2);

        type SeenQueries = Arc<Mutex<Vec<(Uuid, Option<String>)>>>;
        let seen: SeenQueries = Arc::new(Mutex::new(Vec::new()));
        let seen_r = Arc::clone(&seen);
        let seen_g = Arc::clone(&seen);
        let preview_webp_srv = preview_webp.clone();
        let gif_bytes_srv = gif_bytes.clone();

        let app = Router::new()
            .route(
                &format!("/api/v1/attachments/{raster_id}"),
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let seen_r = Arc::clone(&seen_r);
                    let body = preview_webp_srv.clone();
                    async move {
                        seen_r
                            .lock()
                            .unwrap()
                            .push((raster_id, params.get("variant").cloned()));
                        (StatusCode::OK, body)
                    }
                }),
            )
            .route(
                &format!("/api/v1/attachments/{gif_id}"),
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let seen_g = Arc::clone(&seen_g);
                    let body = gif_bytes_srv.clone();
                    async move {
                        seen_g
                            .lock()
                            .unwrap()
                            .push((gif_id, params.get("variant").cloned()));
                        (StatusCode::OK, body)
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let cache = AttachmentCache::new(Arc::clone(&worker.storage), &server_url, Uuid::new_v4());
        worker.state.attachment_cache = Some(cache.clone());

        let chat_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        worker.state.pending_uploads.push(AttachmentDto {
            id: raster_id,
            chat_id,
            uploader_id: user_id,
            kind: AttachmentKind::Image,
            original_filename: "photo.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 500_000,
            width: Some(1920),
            height: Some(1080),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });
        worker.state.pending_uploads.push(AttachmentDto {
            id: gif_id,
            chat_id,
            uploader_id: user_id,
            kind: AttachmentKind::Image,
            original_filename: "anim.gif".to_string(),
            mime_type: "image/gif".to_string(),
            size_bytes: 120_000,
            width: Some(320),
            height: Some(240),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });

        // 1. Inline raster image preview requests `?variant=preview` and does NOT populate
        // the original `AttachmentCache` entry or set `local_path: Some(...)`.
        worker.spawn_request_image_preview_lowbw(http.clone(), raster_id, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("raster preview completes");

        assert!(worker.state.has_full_decoded_image(raster_id));
        assert!(worker.state.is_decoded_image_preview(raster_id));
        assert!(
            worker
                .state
                .snapshot()
                .decoded_image_is_preview
                .contains(&raster_id)
        );
        assert!(matches!(
            worker.state.attachment_states.get(&raster_id),
            Some(AttachmentLoadState::Ready { local_path: None })
        ));
        assert!(
            !cache.has_cached(raster_id),
            "480px preview must never shadow the original AttachmentCache entry"
        );
        let preview_rel = cache.preview_rel_path_for(raster_id);
        assert_ne!(preview_rel, cache.rel_path_for(raster_id));
        assert!(
            cache
                .get_preview(raster_id)
                .expect("read preview cache")
                .is_some(),
            "480px preview should be stored in AttachmentCache preview path"
        );

        // 2. GIF inline preview must NOT pass `?variant=preview` and uses original cache.
        worker.spawn_request_image_preview_lowbw(http, gif_id, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("gif preview completes");
        assert!(cache.has_cached(gif_id));
        assert!(!worker.state.is_decoded_image_preview(gif_id));

        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![(raster_id, Some("preview".to_string())), (gif_id, None),]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn request_image_original_upgrades_preview_and_deduplicates_in_flight() {
        use axum::extract::Query;
        use axum::routing::get;
        use rudis_proto::{AttachmentDto, AttachmentKind};
        use std::collections::HashMap;

        let raster_id = Uuid::new_v4();
        let preview_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(4, 4, 1), 16, 256, 4)
                .expect("encode 4x4 preview webp")
                .webp_bytes;
        let original_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(8, 8, 1), 16, 256, 8)
                .expect("encode 8x8 original webp")
                .webp_bytes;

        let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let preview_srv = preview_webp.clone();
        let original_srv = original_webp.clone();

        let app = Router::new().route(
            &format!("/api/v1/attachments/{raster_id}"),
            get(move |Query(params): Query<HashMap<String, String>>| {
                let seen_srv = Arc::clone(&seen_srv);
                let preview_srv = preview_srv.clone();
                let original_srv = original_srv.clone();
                async move {
                    let variant = params.get("variant").cloned();
                    let body = if variant.as_deref() == Some("preview") {
                        preview_srv
                    } else {
                        original_srv
                    };
                    seen_srv.lock().unwrap().push(variant);
                    (StatusCode::OK, body)
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let cache = AttachmentCache::new(Arc::clone(&worker.storage), &server_url, Uuid::new_v4());
        worker.state.attachment_cache = Some(cache.clone());
        worker.state.pending_uploads.push(AttachmentDto {
            id: raster_id,
            chat_id: Uuid::new_v4(),
            uploader_id: Uuid::new_v4(),
            kind: AttachmentKind::Image,
            original_filename: "photo.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 500_000,
            width: Some(8),
            height: Some(8),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });

        // 1. Load inline 480px preview.
        worker.spawn_request_image_preview_lowbw(http.clone(), raster_id, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("preview completes");

        let snap_preview = worker.state.snapshot();
        assert!(snap_preview.decoded_image_is_preview.contains(&raster_id));
        assert_eq!(
            snap_preview.decoded_images.get(&raster_id).map(|d| d.w),
            Some(4)
        );

        // 2. Request original twice concurrently -> deduplicated to 1 HTTP request without `?variant=preview`.
        worker.spawn_request_image_original_lowbw(http.clone(), raster_id);
        worker.spawn_request_image_original_lowbw(http, raster_id);
        assert!(worker.in_flight_image_originals.contains(&raster_id));
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("original completes");

        let snap_full = worker.state.snapshot();
        assert!(!snap_full.decoded_image_is_preview.contains(&raster_id));
        assert_eq!(
            snap_full.decoded_images.get(&raster_id).map(|d| d.w),
            Some(8)
        );
        assert!(cache.has_cached(raster_id));
        assert!(matches!(
            worker.state.attachment_states.get(&raster_id),
            Some(AttachmentLoadState::Ready {
                local_path: Some(_)
            })
        ));
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![Some("preview".to_string()), None]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn corrupt_cached_original_self_heal_removes_original_not_preview() {
        use rudis_proto::{AttachmentDto, AttachmentKind};

        let raster_id = Uuid::new_v4();
        let preview_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(4, 4, 1), 16, 256, 4)
                .expect("encode 4x4 preview webp")
                .webp_bytes;

        let http = HttpClient::new("http://127.0.0.1:1").expect("http client");
        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let cache = AttachmentCache::new(
            Arc::clone(&worker.storage),
            "http://127.0.0.1:1",
            Uuid::new_v4(),
        );
        cache
            .put(raster_id, b"corrupt-original-bytes")
            .expect("seed corrupt original");
        cache
            .put_preview(raster_id, &preview_webp)
            .expect("seed valid preview");
        worker.state.attachment_cache = Some(cache.clone());
        worker.state.pending_uploads.push(AttachmentDto {
            id: raster_id,
            chat_id: Uuid::new_v4(),
            uploader_id: Uuid::new_v4(),
            kind: AttachmentKind::Image,
            original_filename: "photo.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 500_000,
            width: Some(8),
            height: Some(8),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });

        // `cache_only = true` hits corrupt `cached_original`, fails decode, and must evict
        // the corrupt original entry without touching the separate preview cache entry.
        worker.spawn_request_image_preview_inner(http, raster_id, false, false, true, false);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("corrupt original decode completes");

        assert!(
            cache.get(raster_id).expect("read original").is_none(),
            "corrupt cached original must be removed on decode failure"
        );
        assert!(
            cache
                .get_preview(raster_id)
                .expect("read preview")
                .is_some(),
            "preview cache entry must not be deleted when cached original fails to decode"
        );
    }

    #[tokio::test]
    async fn resumable_upload_aborts_server_slot_on_session_epoch_bump_and_logout() {
        use axum::extract::Path as AxumPath;
        use axum::routing::{delete, put};
        use rudis_proto::{
            AttachmentUploadMode, ResumableUploadInitResponse, ResumableUploadStatus,
        };
        use tokio::sync::Notify;

        let chat_id = Uuid::new_v4();
        let upload_id_cancel = Uuid::new_v4();
        let upload_id_logout = Uuid::new_v4();
        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_calls_srv = Arc::clone(&init_calls);
        let chunk_started = Arc::new(Notify::new());
        let chunk_started_srv = Arc::clone(&chunk_started);
        let delete_notified = Arc::new(Notify::new());
        let delete_notified_srv = Arc::clone(&delete_notified);
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_del = Arc::clone(&events);
        let events_logout = Arc::clone(&events);

        let app = Router::new()
            .route(
                &format!("/api/v1/chats/{chat_id}/uploads/init"),
                post(move || {
                    let init_calls_srv = Arc::clone(&init_calls_srv);
                    async move {
                        let idx = init_calls_srv.fetch_add(1, Ordering::SeqCst);
                        let upload_id = if idx == 0 {
                            upload_id_cancel
                        } else {
                            upload_id_logout
                        };
                        (
                            StatusCode::OK,
                            Json(ResumableUploadInitResponse {
                                upload_id,
                                chunk_size: 16 * 1024,
                                received_bytes: 0,
                                status: ResumableUploadStatus::Uploading,
                                attachment: None,
                            }),
                        )
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/chunk",
                put(move || {
                    let chunk_started_srv = Arc::clone(&chunk_started_srv);
                    async move {
                        chunk_started_srv.notify_one();
                        std::future::pending::<StatusCode>().await
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}",
                delete(move |AxumPath(id): AxumPath<Uuid>| {
                    let events_del = Arc::clone(&events_del);
                    let delete_notified_srv = Arc::clone(&delete_notified_srv);
                    async move {
                        events_del.lock().unwrap().push(format!("delete:{id}"));
                        delete_notified_srv.notify_one();
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/v1/auth/logout",
                post(move || {
                    let events_logout = Arc::clone(&events_logout);
                    async move {
                        events_logout.lock().unwrap().push("logout".to_string());
                        StatusCode::NO_CONTENT
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        worker.effective_network_mode = EffectiveNetworkMode::Survival;

        // 1. Session epoch bump aborts in-flight resumable upload and sends DELETE /uploads/{id}.
        worker.spawn_upload_attachment_lowbw(
            http.clone(),
            chat_id,
            "file1.bin".to_string(),
            "application/octet-stream".to_string(),
            vec![7u8; 64],
            AttachmentUploadMode::File,
        );
        tokio::time::timeout(Duration::from_secs(3), chunk_started.notified())
            .await
            .expect("first upload entered chunk phase");
        assert_eq!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .len(),
            1
        );

        worker.bump_session_epoch();
        assert!(worker.in_flight_upload_tasks.is_empty());
        assert!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .is_empty()
        );

        tokio::time::timeout(Duration::from_secs(3), delete_notified.notified())
            .await
            .expect("DELETE sent on session epoch bump");
        assert_eq!(
            *events.lock().unwrap(),
            vec![format!("delete:{upload_id_cancel}")]
        );

        // 2. Explicit logout sends DELETE /uploads/{id} BEFORE POST /api/v1/auth/logout.
        worker.spawn_upload_attachment_lowbw(
            http,
            chat_id,
            "file2.bin".to_string(),
            "application/octet-stream".to_string(),
            vec![9u8; 64],
            AttachmentUploadMode::File,
        );
        tokio::time::timeout(Duration::from_secs(3), chunk_started.notified())
            .await
            .expect("second upload entered chunk phase");
        assert_eq!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .len(),
            1
        );

        worker.handle_logout().await;
        assert!(worker.in_flight_upload_tasks.is_empty());
        assert!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .is_empty()
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                format!("delete:{upload_id_cancel}"),
                format!("delete:{upload_id_logout}"),
                "logout".to_string(),
            ]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn late_resumable_upload_id_registration_after_drain_aborts_without_leaking() {
        use axum::extract::Path as AxumPath;
        use axum::routing::delete;
        use tokio::sync::Notify;

        let stale_upload_id = Uuid::new_v4();
        let fresh_upload_id = Uuid::new_v4();
        let delete_notified = Arc::new(Notify::new());
        let delete_notified_srv = Arc::clone(&delete_notified);
        let deleted_ids: Arc<Mutex<Vec<Uuid>>> = Arc::new(Mutex::new(Vec::new()));
        let deleted_ids_srv = Arc::clone(&deleted_ids);

        let app = Router::new().route(
            "/api/v1/uploads/{id}",
            delete(move |AxumPath(id): AxumPath<Uuid>| {
                let deleted_ids_srv = Arc::clone(&deleted_ids_srv);
                let delete_notified_srv = Arc::clone(&delete_notified_srv);
                async move {
                    deleted_ids_srv.lock().unwrap().push(id);
                    delete_notified_srv.notify_one();
                    StatusCode::NO_CONTENT
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = HttpClient::new(&format!("http://{addr}")).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        let stale_gen = worker.current_resumable_upload_generation();
        let stale_task_id = worker.next_attachment_task_id;

        let drained = worker.drain_and_abort_in_flight_uploads();
        assert!(drained.is_empty());

        // Simulate TOCTOU race: aborted upload task invokes `on_upload_id(Some(id))` after drain.
        CoreWorker::track_resumable_upload_id(
            &worker.active_resumable_uploads,
            stale_gen,
            stale_task_id,
            &http,
            Some(stale_upload_id),
        );
        assert!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .is_empty(),
            "late registration for drained generation must not leak into entries"
        );

        tokio::time::timeout(Duration::from_secs(3), delete_notified.notified())
            .await
            .expect("DELETE sent for late-registered upload");
        assert_eq!(*deleted_ids.lock().unwrap(), vec![stale_upload_id]);

        // Current generation registrations still track and clear normally.
        let current_gen = worker.current_resumable_upload_generation();
        CoreWorker::track_resumable_upload_id(
            &worker.active_resumable_uploads,
            current_gen,
            stale_task_id + 1,
            &http,
            Some(fresh_upload_id),
        );
        assert_eq!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .len(),
            1
        );
        CoreWorker::track_resumable_upload_id(
            &worker.active_resumable_uploads,
            current_gen,
            stale_task_id + 1,
            &http,
            None,
        );
        assert!(
            worker
                .active_resumable_uploads
                .lock()
                .unwrap()
                .entries
                .is_empty()
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn preview_with_rudis_variant_original_caches_as_original_and_skips_lightbox_refetch() {
        use axum::http::HeaderValue;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use rudis_proto::{AttachmentDto, AttachmentKind};

        let header_small_id = Uuid::new_v4();
        let meta_small_id = Uuid::new_v4();
        let small_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(4, 4, 1), 16, 256, 4)
                .expect("encode 4x4 webp")
                .webp_bytes;

        let header_hits = Arc::new(AtomicUsize::new(0));
        let meta_hits = Arc::new(AtomicUsize::new(0));
        let header_hits_srv = Arc::clone(&header_hits);
        let meta_hits_srv = Arc::clone(&meta_hits);
        let body_hdr = small_webp.clone();
        let body_meta = small_webp;

        let app = Router::new()
            .route(
                &format!("/api/v1/attachments/{header_small_id}"),
                get(move || {
                    let header_hits_srv = Arc::clone(&header_hits_srv);
                    let body = body_hdr.clone();
                    async move {
                        header_hits_srv.fetch_add(1, Ordering::SeqCst);
                        let mut resp = (StatusCode::OK, body).into_response();
                        resp.headers_mut()
                            .insert("x-rudis-variant", HeaderValue::from_static("original"));
                        resp
                    }
                }),
            )
            .route(
                &format!("/api/v1/attachments/{meta_small_id}"),
                get(move || {
                    let meta_hits_srv = Arc::clone(&meta_hits_srv);
                    let body = body_meta.clone();
                    async move {
                        meta_hits_srv.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, body).into_response()
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let cache = AttachmentCache::new(Arc::clone(&worker.storage), &server_url, Uuid::new_v4());
        worker.state.attachment_cache = Some(cache.clone());

        let chat_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        worker.state.pending_uploads.push(AttachmentDto {
            id: header_small_id,
            chat_id,
            uploader_id: user_id,
            kind: AttachmentKind::Image,
            original_filename: "hdr_small.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 500_000,
            width: Some(1200),
            height: Some(900),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });
        worker.state.pending_uploads.push(AttachmentDto {
            id: meta_small_id,
            chat_id,
            uploader_id: user_id,
            kind: AttachmentKind::Image,
            original_filename: "meta_small.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 20_000,
            width: Some(320),
            height: Some(240),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });

        for att_id in [header_small_id, meta_small_id] {
            worker.spawn_request_image_preview_lowbw(http.clone(), att_id, true);
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(outcome) = worker.image_preview_rx.recv().await {
                    let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                    worker.handle_image_preview_outcome_lowbw(outcome);
                    if done {
                        break;
                    }
                }
            })
            .await
            .expect("small image preview completes");

            assert!(!worker.state.is_decoded_image_preview(att_id));
            assert!(worker.state.has_full_original_decoded_image(att_id));
            assert!(cache.has_cached(att_id));
            assert!(cache.get_preview(att_id).expect("read preview").is_none());
            assert!(matches!(
                worker.state.attachment_states.get(&att_id),
                Some(AttachmentLoadState::Ready {
                    local_path: Some(_)
                })
            ));

            // Opening Lightbox must NOT download the small image a second time.
            worker.spawn_request_image_original_lowbw(http.clone(), att_id);
            assert!(!worker.in_flight_image_originals.contains(&att_id));
        }

        assert_eq!(header_hits.load(Ordering::SeqCst), 1);
        assert_eq!(meta_hits.load(Ordering::SeqCst), 1);

        server_task.abort();
    }

    #[tokio::test]
    async fn request_image_original_transient_error_retries_and_recovers_on_hello_ack() {
        use axum::extract::Query;
        use axum::http::HeaderValue;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use rudis_proto::{AttachmentDto, AttachmentKind};
        use std::collections::HashMap;

        let raster_id = Uuid::new_v4();
        let preview_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(4, 4, 1), 16, 256, 4)
                .expect("encode 4x4 preview webp")
                .webp_bytes;
        let original_webp =
            rudis_media::transcode_to_webp(&encode_minimal_animated_gif(8, 8, 1), 16, 256, 8)
                .expect("encode 8x8 original webp")
                .webp_bytes;

        let original_attempts = Arc::new(AtomicUsize::new(0));
        let original_attempts_srv = Arc::clone(&original_attempts);
        let preview_srv = preview_webp.clone();
        let original_srv = original_webp.clone();

        let app = Router::new().route(
            &format!("/api/v1/attachments/{raster_id}"),
            get(move |Query(params): Query<HashMap<String, String>>| {
                let original_attempts_srv = Arc::clone(&original_attempts_srv);
                let preview_srv = preview_srv.clone();
                let original_srv = original_srv.clone();
                async move {
                    if params.get("variant").map(String::as_str) == Some("preview") {
                        let mut resp = (StatusCode::OK, preview_srv).into_response();
                        resp.headers_mut()
                            .insert("x-rudis-variant", HeaderValue::from_static("preview"));
                        resp
                    } else {
                        let attempt = original_attempts_srv.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            (StatusCode::SERVICE_UNAVAILABLE, "transient").into_response()
                        } else {
                            let mut resp = (StatusCode::OK, original_srv).into_response();
                            resp.headers_mut()
                                .insert("x-rudis-variant", HeaderValue::from_static("original"));
                            resp
                        }
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.config.image_preview_retry_delays = [
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(5),
        ];
        worker.http = Some(http.clone());
        let cache = AttachmentCache::new(Arc::clone(&worker.storage), &server_url, Uuid::new_v4());
        worker.state.attachment_cache = Some(cache.clone());
        worker.state.pending_uploads.push(AttachmentDto {
            id: raster_id,
            chat_id: Uuid::new_v4(),
            uploader_id: Uuid::new_v4(),
            kind: AttachmentKind::Image,
            original_filename: "photo.webp".to_string(),
            mime_type: "image/webp".to_string(),
            size_bytes: 500_000,
            width: Some(1920),
            height: Some(1080),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        });

        // 1. Load inline 480px preview first.
        worker.spawn_request_image_preview_lowbw(http.clone(), raster_id, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("preview completes");
        assert!(worker.state.is_decoded_image_preview(raster_id));

        // 2. First RequestImageOriginal hits 503 -> preview stays intact, retry is scheduled with
        //    `force_original: true`, and `in_flight_image_originals` is released.
        worker.spawn_request_image_original_lowbw(http, raster_id);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("first original attempt fails transiently");
        assert!(worker.state.is_decoded_image_preview(raster_id));
        assert!(!worker.in_flight_image_originals.contains(&raster_id));
        assert!(worker.transient_failed_image_originals.contains(&raster_id));
        assert!(
            worker
                .image_preview_retries
                .get(&raster_id)
                .is_some_and(|entry| entry.force_original)
        );

        // 3. Backoff retry fires and hits 503 again (attempt 2).
        tokio::time::sleep(Duration::from_millis(15)).await;
        worker.process_due_image_preview_retries();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("second original attempt fails transiently");
        assert_eq!(original_attempts.load(Ordering::SeqCst), 2);
        assert!(worker.transient_failed_image_originals.contains(&raster_id));

        // 4. WS HelloAck immediately recovers the transiently failed original (attempt 3 -> 200 OK).
        worker.reset_transient_failed_previews_on_hello_ack();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(outcome) = worker.image_preview_rx.recv().await {
                let done = matches!(outcome.phase, ImagePreviewPhase::Complete { .. });
                worker.handle_image_preview_outcome_lowbw(outcome);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("hello_ack original recovery completes");

        assert_eq!(original_attempts.load(Ordering::SeqCst), 3);
        assert!(!worker.state.is_decoded_image_preview(raster_id));
        assert!(worker.state.has_full_original_decoded_image(raster_id));
        assert!(worker.transient_failed_image_originals.is_empty());
        assert!(cache.has_cached(raster_id));
        assert_eq!(
            worker
                .state
                .snapshot()
                .decoded_images
                .get(&raster_id)
                .map(|d| d.w),
            Some(8)
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn cancel_image_preview_aborts_in_flight_task_and_reverts_loading_to_idle() {
        use axum::response::IntoResponse;
        use axum::routing::get;

        let att_id = Uuid::new_v4();
        let request_started = Arc::new(tokio::sync::Notify::new());
        let release_response = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&request_started);
        let release_srv = Arc::clone(&release_response);

        let app = Router::new().route(
            &format!("/api/v1/attachments/{att_id}"),
            get(move || {
                let started_srv = Arc::clone(&started_srv);
                let release_srv = Arc::clone(&release_srv);
                async move {
                    started_srv.notify_one();
                    release_srv.notified().await;
                    (StatusCode::OK, Vec::<u8>::new()).into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let snapshot_rx = worker.snapshot_tx.subscribe();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // Start an in-flight preview download and seed retry / transient-failure tracking.
        worker.spawn_request_image_preview_lowbw(http, att_id, true);
        tokio::time::timeout(Duration::from_secs(3), request_started.notified())
            .await
            .expect("preview HTTP request started");

        worker.image_preview_retries.insert(
            att_id,
            ImagePreviewRetryEntry {
                next_retry_at: tokio::time::Instant::now() + Duration::from_secs(30),
                user_initiated: true,
                chat_generation: worker.chat_generation,
                force_original: false,
            },
        );
        worker.transient_failed_image_originals.insert(att_id);

        assert!(worker.in_flight_image_previews.contains(&att_id));
        assert!(worker.in_flight_image_preview_tasks.contains_key(&att_id));
        assert!(matches!(
            snapshot_rx.borrow().attachment_states.get(&att_id),
            Some(AttachmentLoadState::Loading { .. })
        ));
        let rev_before = snapshot_rx.borrow().revision;

        // Cancel via CoreCommand::CancelImagePreview.
        worker
            .handle_command(
                CoreCommand::CancelImagePreview {
                    attachment_id: att_id,
                },
                &mut shutdown_rx,
            )
            .await;

        assert!(!worker.in_flight_image_previews.contains(&att_id));
        assert!(!worker.in_flight_image_originals.contains(&att_id));
        assert!(!worker.in_flight_image_preview_tasks.contains_key(&att_id));
        assert!(!worker.in_flight_image_original_tasks.contains_key(&att_id));
        assert!(!worker.image_preview_retries.contains_key(&att_id));
        assert!(!worker.transient_failed_image_originals.contains(&att_id));
        assert_eq!(
            worker.state.attachment_states.get(&att_id),
            Some(&AttachmentLoadState::Idle)
        );
        assert_eq!(
            snapshot_rx.borrow().attachment_states.get(&att_id),
            Some(&AttachmentLoadState::Idle)
        );
        assert!(snapshot_rx.borrow().revision > rev_before);

        // Even if the server is released, the aborted task must not send a completion outcome.
        release_response.notify_waiters();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(worker.image_preview_rx.try_recv().is_err());

        server_task.abort();
    }

    #[tokio::test]
    async fn cancel_and_restart_image_preview_ignores_stale_outcome_aba_race() {
        use axum::response::IntoResponse;
        use axum::routing::get;

        let att_id = Uuid::new_v4();
        let request_started = Arc::new(tokio::sync::Notify::new());
        let release_response = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&request_started);
        let release_srv = Arc::clone(&release_response);

        let app = Router::new().route(
            &format!("/api/v1/attachments/{att_id}"),
            get(move || {
                let started_srv = Arc::clone(&started_srv);
                let release_srv = Arc::clone(&release_srv);
                async move {
                    started_srv.notify_one();
                    release_srv.notified().await;
                    (StatusCode::OK, Vec::<u8>::new()).into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let mut worker = make_worker_with_media(Arc::new(MockMediaEngine::new()));
        worker.http = Some(http.clone());
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // Task 1 starts (req1).
        worker.spawn_request_image_preview_lowbw(http.clone(), att_id, true);
        tokio::time::timeout(Duration::from_secs(3), request_started.notified())
            .await
            .expect("task 1 HTTP request started");
        let req1 = worker
            .in_flight_image_preview_tasks
            .get(&att_id)
            .expect("task 1 tracked")
            .0;
        assert!(req1 > 0);

        // Cancel Task 1.
        worker
            .handle_command(
                CoreCommand::CancelImagePreview {
                    attachment_id: att_id,
                },
                &mut shutdown_rx,
            )
            .await;
        assert!(!worker.in_flight_image_previews.contains(&att_id));
        assert!(!worker.in_flight_image_preview_tasks.contains_key(&att_id));

        // Task 2 starts (req2) for the same attachment.
        worker.spawn_request_image_preview_lowbw(http, att_id, true);
        tokio::time::timeout(Duration::from_secs(3), request_started.notified())
            .await
            .expect("task 2 HTTP request started");
        let (req2, task2_handle) = {
            let entry = worker
                .in_flight_image_preview_tasks
                .get(&att_id)
                .expect("task 2 tracked");
            (entry.0, entry.1.clone())
        };
        assert!(req2 > req1);

        // Stale Cancelled outcome from Task 1 (req1) must be ignored.
        worker.handle_image_preview_outcome_lowbw(ImagePreviewOutcome {
            session_epoch: worker.session_epoch,
            chat_generation: worker.chat_generation,
            request_id: req1,
            attachment_id: att_id,
            user_initiated: true,
            is_original_request: false,
            phase: ImagePreviewPhase::Cancelled,
            cache_total_bytes: None,
        });
        assert!(worker.in_flight_image_previews.contains(&att_id));
        assert_eq!(
            worker
                .in_flight_image_preview_tasks
                .get(&att_id)
                .map(|(id, _)| *id),
            Some(req2)
        );
        assert!(matches!(
            worker.state.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Loading { .. })
        ));

        // Stale transient failure from Task 1 (req1) must not clear Task 2 or schedule retries.
        worker.handle_image_preview_outcome_lowbw(ImagePreviewOutcome {
            session_epoch: worker.session_epoch,
            chat_generation: worker.chat_generation,
            request_id: req1,
            attachment_id: att_id,
            user_initiated: true,
            is_original_request: false,
            phase: ImagePreviewPhase::Complete {
                result: Err(ImagePreviewError {
                    message: "stale timeout".to_string(),
                    transient: true,
                }),
                is_preview: true,
            },
            cache_total_bytes: None,
        });
        assert!(worker.in_flight_image_previews.contains(&att_id));
        assert_eq!(
            worker
                .in_flight_image_preview_tasks
                .get(&att_id)
                .map(|(id, _)| *id),
            Some(req2)
        );
        assert!(matches!(
            worker.state.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Loading { .. })
        ));
        assert!(!worker.image_preview_retries.contains_key(&att_id));
        assert!(!worker.transient_failed_image_previews.contains(&att_id));

        // Stale Ok outcome from Task 1 (req1) must not overwrite decoded image or untrack Task 2.
        let stale_decoded = Arc::new(DecodedRgba {
            w: 2,
            h: 2,
            has_alpha: false,
            rgba: vec![1; 2 * 2 * 4],
            frames: Vec::new(),
        });
        worker.handle_image_preview_outcome_lowbw(ImagePreviewOutcome {
            session_epoch: worker.session_epoch,
            chat_generation: worker.chat_generation,
            request_id: req1,
            attachment_id: att_id,
            user_initiated: true,
            is_original_request: false,
            phase: ImagePreviewPhase::Complete {
                result: Ok((stale_decoded, None)),
                is_preview: true,
            },
            cache_total_bytes: None,
        });
        assert!(worker.in_flight_image_previews.contains(&att_id));
        assert!(!worker.state.has_decoded_image(att_id));

        // Current outcome from Task 2 (req2) completes cleanly and releases tracking.
        let fresh_decoded = Arc::new(DecodedRgba {
            w: 6,
            h: 6,
            has_alpha: false,
            rgba: vec![200; 6 * 6 * 4],
            frames: Vec::new(),
        });
        worker.handle_image_preview_outcome_lowbw(ImagePreviewOutcome {
            session_epoch: worker.session_epoch,
            chat_generation: worker.chat_generation,
            request_id: req2,
            attachment_id: att_id,
            user_initiated: true,
            is_original_request: false,
            phase: ImagePreviewPhase::Complete {
                result: Ok((fresh_decoded, None)),
                is_preview: true,
            },
            cache_total_bytes: None,
        });
        assert!(!worker.in_flight_image_previews.contains(&att_id));
        assert!(!worker.in_flight_image_preview_tasks.contains_key(&att_id));
        assert!(worker.state.has_decoded_image(att_id));
        assert_eq!(
            worker
                .state
                .snapshot()
                .decoded_images
                .get(&att_id)
                .map(|d| d.w),
            Some(6)
        );
        assert!(matches!(
            worker.state.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Ready { local_path: None })
        ));

        task2_handle.abort();
        server_task.abort();
    }
}
