//! Auto-update lifecycle integration for [`CoreWorker`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rudis_proto::{
    DependencyStatus, ServerInfoDto, UpdateEvaluation, UpdateManifestDto, UpdateTargetDto,
    evaluate_update,
};
use tokio::sync::{mpsc, watch};
use url::Url;
use uuid::Uuid;

use crate::http_client::HttpClient;
use crate::store::AppState;
use crate::traits::{
    CorePreparedUpdate, CoreStagedArtifactKind, CoreUpdateTargetAccess, NotificationSink,
};
use crate::ui_contract::{AuthPhase, UpdateOfferView, UpdateUiState};
use crate::updater::{
    ArtifactDownloadSpec, ManifestFetchOutcome, UpdateHttpClient, normalize_update_server_url,
};

use super::CoreWorker;

const STARTUP_MANIFEST_TIMEOUT: Duration = Duration::from_secs(8);
const PRE_LOGIN_MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Wrapper around [`NotificationSink`] that suppresses incoming call ringtones
/// while a mandatory or active update workflow is in progress.
pub(super) struct RingtoneMutedNotificationSink(pub(super) Arc<dyn NotificationSink>);

impl NotificationSink for RingtoneMutedNotificationSink {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str) {
        self.0.notify_message(chat_id, title, body);
    }

    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}

    fn stop_ringtone(&self) {
        self.0.stop_ringtone();
    }

    fn play_message_sound(&self) {
        self.0.play_message_sound();
    }

    fn set_unread_badge(&self, count: u32) {
        self.0.set_unread_badge(count);
    }

    fn play_mute_sound(&self) {
        self.0.play_mute_sound();
    }

    fn play_unmute_sound(&self) {
        self.0.play_unmute_sound();
    }

    fn play_deafen_sound(&self) {
        self.0.play_deafen_sound();
    }

    fn play_undeafen_sound(&self) {
        self.0.play_undeafen_sound();
    }

    fn play_call_join_sound(&self) {
        self.0.play_call_join_sound();
    }

    fn play_call_leave_sound(&self) {
        self.0.play_call_leave_sound();
    }
}

/// Outcome of the pre-login manifest gate for `Login` / `Register` / `GuestLogin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreLoginCheckResult {
    Proceed,
    Blocked,
    Shutdown,
}

#[derive(Clone, Debug)]
struct ActiveUpdateOffer {
    server_url: String,
    target: UpdateTargetDto,
    info: UpdateOfferView,
}

/// Events produced by background startup checks, startup probes, and download tasks.
pub(super) enum UpdateBgEvent {
    StartupProbeResult {
        generation: u64,
        server_info: Option<ServerInfoDto>,
        livekit_degraded: bool,
    },
    StartupManifestResult {
        generation: u64,
        server_url: String,
        outcome: ManifestFetchOutcome,
    },
    DownloadStarted {
        download_id: u64,
        info: UpdateOfferView,
        total_bytes: u64,
    },
    DownloadProgress {
        download_id: u64,
        info: UpdateOfferView,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    DownloadVerifying {
        download_id: u64,
        info: UpdateOfferView,
    },
    DownloadReadyToPrepare {
        download_id: u64,
        info: UpdateOfferView,
        staged_path: PathBuf,
        install_mode: InstallMode,
    },
    DownloadManualAction {
        download_id: u64,
        info: UpdateOfferView,
        message: String,
        archive_path: Option<String>,
    },
    DownloadPrepared {
        download_id: u64,
        info: UpdateOfferView,
        prepared: CorePreparedUpdate,
    },
    DownloadFailed {
        download_id: u64,
        info: UpdateOfferView,
        message: String,
    },
    DownloadCancelled {
        download_id: u64,
        info: UpdateOfferView,
    },
}

/// Update-specific runtime state owned by [`CoreWorker`].
pub(super) struct UpdateWorkerState {
    http_client: Option<UpdateHttpClient>,
    checked_server_url: Option<String>,
    check_generation: u64,
    bg_check_cancel: Option<watch::Sender<bool>>,
    bg_probe_cancel: Option<watch::Sender<bool>>,
    bg_event_tx: mpsc::UnboundedSender<UpdateBgEvent>,
    pub(super) bg_event_rx: mpsc::UnboundedReceiver<UpdateBgEvent>,
    download_id: u64,
    download_cancel: Option<watch::Sender<bool>>,
    download_active: bool,
    active_offer: Option<ActiveUpdateOffer>,
    last_offer_server_url: Option<String>,
    last_offer_can_switch_server: bool,
    pending_last_update_error: Option<String>,
    last_error_in_auth_error: bool,
    last_error_in_status_banner: bool,
}

impl UpdateWorkerState {
    pub(super) fn new() -> Self {
        let http_client = match UpdateHttpClient::new() {
            Ok(client) => Some(client),
            Err(err) => {
                tracing::warn!(error = %err, "failed to initialize UpdateHttpClient");
                None
            }
        };
        let (bg_event_tx, bg_event_rx) = mpsc::unbounded_channel();
        Self {
            http_client,
            checked_server_url: None,
            check_generation: 0,
            bg_check_cancel: None,
            bg_probe_cancel: None,
            bg_event_tx,
            bg_event_rx,
            download_id: 0,
            download_cancel: None,
            download_active: false,
            active_offer: None,
            last_offer_server_url: None,
            last_offer_can_switch_server: false,
            pending_last_update_error: None,
            last_error_in_auth_error: false,
            last_error_in_status_banner: false,
        }
    }

    pub(super) fn shutdown(&mut self) {
        if let Some(tx) = self.bg_check_cancel.take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.bg_probe_cancel.take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.download_cancel.take() {
            let _ = tx.send(true);
        }
        self.download_active = false;
    }
}

impl CoreWorker {
    pub(super) fn should_mute_ringtone(&self) -> bool {
        match &self.state.update {
            UpdateUiState::Available { info, .. }
            | UpdateUiState::Failed { info, .. }
            | UpdateUiState::ManualActionRequired { info, .. } => info.mandatory,
            UpdateUiState::MandatoryUnsupported { .. }
            | UpdateUiState::Downloading { .. }
            | UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. }
            | UpdateUiState::ReadyToRestart { .. } => true,
            UpdateUiState::Idle => false,
        }
    }

    fn set_update_state(&mut self, next: UpdateUiState) {
        if let UpdateUiState::Failed { info, message } = &next {
            self.record_update_error(
                "update_failed",
                message,
                Some(serde_json::json!({
                    "latest_version": info.latest_version,
                    "mandatory": info.mandatory,
                })),
            );
        }
        self.state.update = next;
        if self.should_mute_ringtone() {
            self.notifications.stop_ringtone();
        }
    }

    pub(super) fn cancel_background_startup_checks(&mut self) {
        self.update.check_generation = self.update.check_generation.wrapping_add(1);
        if let Some(tx) = self.update.bg_check_cancel.take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.update.bg_probe_cancel.take() {
            let _ = tx.send(true);
        }
    }

    fn cancel_active_download_internal(&mut self) {
        if let Some(tx) = self.update.download_cancel.take() {
            let _ = tx.send(true);
        }
        self.update.download_active = false;
        self.update.download_id = self.update.download_id.wrapping_add(1);
    }

    /// Runs startup staging cleanup, last-error retrieval, and either the stored-session
    /// update gate + session restore or background startup check + probe.
    ///
    /// Returns `false` if `shutdown_rx` fired before startup completed.
    pub(super) async fn run_startup_sequence(
        &mut self,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        if *shutdown_rx.borrow() {
            return false;
        }

        let installer = Arc::clone(&self.config.update_installer);
        let last_err = tokio::select! {
            biased;
            () = wait_for_shutdown(shutdown_rx) => return false,
            res = tokio::task::spawn_blocking(move || {
                installer.cleanup_stale_staging();
                installer.take_last_update_error()
            }) => res.ok().flatten(),
        };
        self.update.pending_last_update_error = last_err;

        if let Some(Ok(Some(stored))) = self.startup_stored_session.as_ref() {
            let server_url = stored.server_url.clone();
            return self
                .run_stored_session_startup(&server_url, shutdown_rx)
                .await;
        }
        if let Some(Err(crate::traits::SecretStoreError::Corrupted(_))) =
            self.startup_stored_session.take()
            && self.state.secret_store_warning.is_none()
        {
            self.state.secret_store_warning =
                Some(crate::store::SECRET_STORE_CORRUPTED_WARNING.to_string());
            self.commit();
        }

        if self.state.restoring_session {
            self.state.restoring_session = false;
            self.commit();
        }

        self.surface_pending_last_error_for_logged_out();

        if let Some(default_url) = self.config.default_server_url.clone() {
            if self.state.server_url.is_empty() {
                self.state.server_url = default_url.clone();
                self.commit();
            }
            self.spawn_background_startup_tasks(default_url);
        } else {
            self.update.pending_last_update_error = None;
        }

        true
    }

    async fn run_stored_session_startup(
        &mut self,
        server_url: &str,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        self.state.server_url = server_url.to_string();

        let outcome = match self
            .fetch_manifest_cancellable(server_url, STARTUP_MANIFEST_TIMEOUT, shutdown_rx)
            .await
        {
            Some(outcome) => outcome,
            None => return false,
        };

        let mut blocked = false;
        match outcome {
            ManifestFetchOutcome::Manifest(manifest) => {
                match evaluate_update(
                    self.config.current_version,
                    &manifest,
                    &self.config.target_platform,
                ) {
                    UpdateEvaluation::Available { mandatory, target } => {
                        if mandatory {
                            blocked = true;
                            self.state.restoring_session = false;
                            self.state.auth_phase = AuthPhase::LoggedOut;
                            self.apply_available_offer(server_url, &manifest, target, true, false);
                            self.commit();
                        } else {
                            self.update.checked_server_url = normalize_server_key(server_url);
                            self.apply_available_offer(server_url, &manifest, target, false, false);
                            self.commit();
                        }
                    }
                    UpdateEvaluation::MandatoryUnsupportedPlatform => {
                        blocked = true;
                        self.state.restoring_session = false;
                        self.state.auth_phase = AuthPhase::LoggedOut;
                        self.apply_mandatory_unsupported(server_url, &manifest, false);
                        self.surface_pending_last_error_for_logged_out();
                        self.update.pending_last_update_error = None;
                        self.commit();
                    }
                    UpdateEvaluation::UpToDate => {
                        self.update.checked_server_url = normalize_server_key(server_url);
                    }
                }
            }
            ManifestFetchOutcome::NotConfigured => {
                self.update.checked_server_url = normalize_server_key(server_url);
            }
            ManifestFetchOutcome::SkippedInsecureHttp => {}
            ManifestFetchOutcome::Failed(reason) => {
                tracing::warn!(
                    server_url = %server_url,
                    reason = %reason,
                    "startup update manifest check failed open"
                );
                self.record_update_error("update_manifest_failed", &reason, None);
            }
        }

        if blocked {
            return true;
        }

        tokio::select! {
            biased;
            () = wait_for_shutdown(shutdown_rx) => return false,
            () = self.restore_stored_session() => {}
        }

        self.surface_pending_last_error_post_restore();
        true
    }

    fn spawn_background_startup_tasks(&mut self, default_url: String) {
        self.cancel_background_startup_checks();
        let generation = self.update.check_generation;

        if let Some(http_client) = self.update.http_client.clone() {
            let (cancel_tx, mut cancel_rx) = watch::channel(false);
            self.update.bg_check_cancel = Some(cancel_tx);
            let tx = self.update.bg_event_tx.clone();
            let url = default_url.clone();
            tokio::spawn(async move {
                let outcome = tokio::select! {
                    biased;
                    () = wait_for_cancel(&mut cancel_rx) => return,
                    res = http_client.fetch_manifest(&url, STARTUP_MANIFEST_TIMEOUT) => res,
                };
                if *cancel_rx.borrow() {
                    return;
                }
                let _ = tx.send(UpdateBgEvent::StartupManifestResult {
                    generation,
                    server_url: url,
                    outcome,
                });
            });
        } else {
            self.update.pending_last_update_error = None;
        }

        let (probe_cancel_tx, mut probe_cancel_rx) = watch::channel(false);
        self.update.bg_probe_cancel = Some(probe_cancel_tx);
        let probe_tx = self.update.bg_event_tx.clone();
        tokio::spawn(async move {
            let Ok(client) = HttpClient::new(&default_url) else {
                return;
            };
            let info_res = tokio::select! {
                biased;
                () = wait_for_cancel(&mut probe_cancel_rx) => return,
                res = client.server_info() => res,
            };
            let Ok(info) = info_res else {
                return;
            };
            let degraded = tokio::select! {
                biased;
                () = wait_for_cancel(&mut probe_cancel_rx) => return,
                res = client.readyz() => {
                    res.is_ok_and(|ready| ready.livekit != DependencyStatus::Ok)
                }
            };
            if *probe_cancel_rx.borrow() {
                return;
            }
            let _ = probe_tx.send(UpdateBgEvent::StartupProbeResult {
                generation,
                server_info: Some(info),
                livekit_degraded: degraded,
            });
        });
    }

    pub(super) async fn pre_login_update_check(
        &mut self,
        server_url: &str,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> PreLoginCheckResult {
        let target_key = normalize_server_key(server_url);
        if target_key.is_some() && self.update.checked_server_url == target_key {
            self.cancel_background_startup_checks();
            return PreLoginCheckResult::Proceed;
        }

        self.cancel_background_startup_checks();
        self.update.checked_server_url = None;
        let default_key = self
            .config
            .default_server_url
            .as_deref()
            .and_then(normalize_server_key);
        if target_key != default_key {
            self.update.pending_last_update_error = None;
        }
        if self.state.update != UpdateUiState::Idle {
            self.cancel_active_download_internal();
            self.update.active_offer = None;
            self.set_update_state(UpdateUiState::Idle);
        }

        let outcome = match self
            .fetch_manifest_cancellable(server_url, PRE_LOGIN_MANIFEST_TIMEOUT, shutdown_rx)
            .await
        {
            Some(outcome) => outcome,
            None => return PreLoginCheckResult::Shutdown,
        };

        let has_stored_session =
            AppState::load_stored_session(self.secret_store.as_ref()).is_some();
        let can_switch_server = !has_stored_session && target_key != default_key;

        match outcome {
            ManifestFetchOutcome::Manifest(manifest) => {
                match evaluate_update(
                    self.config.current_version,
                    &manifest,
                    &self.config.target_platform,
                ) {
                    UpdateEvaluation::Available { mandatory, target } => {
                        if mandatory {
                            self.drain_queued_auth_duplicates();
                            self.state.auth_phase = AuthPhase::LoggedOut;
                            self.state.restoring_session = false;
                            self.state.server_url = server_url.to_string();
                            self.state.auth_error = None;
                            self.apply_available_offer(
                                server_url,
                                &manifest,
                                target,
                                true,
                                can_switch_server,
                            );
                            self.commit();
                            PreLoginCheckResult::Blocked
                        } else {
                            self.update.checked_server_url = target_key;
                            self.apply_available_offer(
                                server_url,
                                &manifest,
                                target,
                                false,
                                can_switch_server,
                            );
                            self.commit();
                            PreLoginCheckResult::Proceed
                        }
                    }
                    UpdateEvaluation::MandatoryUnsupportedPlatform => {
                        self.drain_queued_auth_duplicates();
                        self.state.auth_phase = AuthPhase::LoggedOut;
                        self.state.restoring_session = false;
                        self.state.server_url = server_url.to_string();
                        self.state.auth_error = None;
                        self.update.pending_last_update_error = None;
                        self.apply_mandatory_unsupported(server_url, &manifest, can_switch_server);
                        self.commit();
                        PreLoginCheckResult::Blocked
                    }
                    UpdateEvaluation::UpToDate => {
                        self.update.checked_server_url = target_key;
                        self.update.pending_last_update_error = None;
                        self.update.active_offer = None;
                        self.set_update_state(UpdateUiState::Idle);
                        self.commit();
                        PreLoginCheckResult::Proceed
                    }
                }
            }
            ManifestFetchOutcome::NotConfigured => {
                self.update.checked_server_url = target_key;
                self.update.pending_last_update_error = None;
                self.update.active_offer = None;
                self.set_update_state(UpdateUiState::Idle);
                self.commit();
                PreLoginCheckResult::Proceed
            }
            ManifestFetchOutcome::SkippedInsecureHttp => {
                self.update.pending_last_update_error = None;
                self.update.active_offer = None;
                self.set_update_state(UpdateUiState::Idle);
                self.commit();
                PreLoginCheckResult::Proceed
            }
            ManifestFetchOutcome::Failed(reason) => {
                tracing::warn!(
                    server_url = %server_url,
                    reason = %reason,
                    "pre-login update manifest check failed open"
                );
                self.record_update_error("update_manifest_failed", &reason, None);
                self.update.pending_last_update_error = None;
                self.update.active_offer = None;
                self.set_update_state(UpdateUiState::Idle);
                self.commit();
                PreLoginCheckResult::Proceed
            }
        }
    }

    pub(super) async fn handle_update_bg_event(&mut self, event: UpdateBgEvent) {
        match event {
            UpdateBgEvent::StartupProbeResult {
                generation,
                server_info,
                livekit_degraded,
            } => {
                if generation != self.update.check_generation
                    || self.state.auth_phase != AuthPhase::LoggedOut
                {
                    return;
                }
                if let Some(info) = server_info {
                    self.state.server_info = Some(info);
                    self.state.livekit_degraded = livekit_degraded;
                    self.commit();
                }
            }
            UpdateBgEvent::StartupManifestResult {
                generation,
                server_url,
                outcome,
            } => {
                if generation != self.update.check_generation {
                    return;
                }
                match outcome {
                    ManifestFetchOutcome::Manifest(manifest) => {
                        match evaluate_update(
                            self.config.current_version,
                            &manifest,
                            &self.config.target_platform,
                        ) {
                            UpdateEvaluation::Available { mandatory, target } => {
                                if !mandatory {
                                    self.update.checked_server_url =
                                        normalize_server_key(&server_url);
                                }
                                self.apply_available_offer(
                                    &server_url,
                                    &manifest,
                                    target,
                                    mandatory,
                                    false,
                                );
                                self.commit();
                            }
                            UpdateEvaluation::MandatoryUnsupportedPlatform => {
                                self.update.pending_last_update_error = None;
                                self.apply_mandatory_unsupported(&server_url, &manifest, false);
                                self.commit();
                            }
                            UpdateEvaluation::UpToDate => {
                                self.update.pending_last_update_error = None;
                                self.update.checked_server_url = normalize_server_key(&server_url);
                            }
                        }
                    }
                    ManifestFetchOutcome::NotConfigured => {
                        self.update.pending_last_update_error = None;
                        self.update.checked_server_url = normalize_server_key(&server_url);
                    }
                    ManifestFetchOutcome::SkippedInsecureHttp => {
                        self.update.pending_last_update_error = None;
                    }
                    ManifestFetchOutcome::Failed(reason) => {
                        self.update.pending_last_update_error = None;
                        tracing::warn!(
                            server_url = %server_url,
                            reason = %reason,
                            "background startup update check failed open"
                        );
                        self.record_update_error("update_manifest_failed", &reason, None);
                    }
                }
            }
            UpdateBgEvent::DownloadStarted {
                download_id,
                info,
                total_bytes,
            } => {
                if download_id != self.update.download_id || !self.update.download_active {
                    return;
                }
                self.set_update_state(UpdateUiState::Downloading {
                    info,
                    downloaded_bytes: 0,
                    total_bytes,
                });
                self.commit();
            }
            UpdateBgEvent::DownloadProgress {
                download_id,
                info,
                downloaded_bytes,
                total_bytes,
            } => {
                if download_id != self.update.download_id || !self.update.download_active {
                    return;
                }
                self.set_update_state(UpdateUiState::Downloading {
                    info,
                    downloaded_bytes,
                    total_bytes,
                });
                self.commit();
            }
            UpdateBgEvent::DownloadVerifying { download_id, info } => {
                if download_id != self.update.download_id || !self.update.download_active {
                    return;
                }
                self.set_update_state(UpdateUiState::Verifying { info });
                self.commit();
            }
            UpdateBgEvent::DownloadReadyToPrepare {
                download_id,
                info,
                staged_path,
                install_mode,
            } => {
                if download_id != self.update.download_id || !self.update.download_active {
                    if let Some(run_dir) = staged_path.parent().map(Path::to_path_buf) {
                        tokio::spawn(async move {
                            let _ = tokio::fs::remove_dir_all(run_dir).await;
                        });
                    }
                    return;
                }
                match install_mode {
                    InstallMode::ManualArchive { install_dir } => {
                        self.update.download_active = false;
                        self.update.download_cancel = None;
                        let message = format!(
                            "Недостаточно прав для записи в {}. Архив проверен и сохранён — установите обновление вручную.",
                            install_dir.display()
                        );
                        self.set_update_state(UpdateUiState::ManualActionRequired {
                            info,
                            message,
                            archive_path: Some(staged_path.to_string_lossy().into_owned()),
                        });
                        self.commit();
                    }
                    InstallMode::Prepare(kind) => {
                        self.set_update_state(UpdateUiState::Installing { info: info.clone() });
                        self.commit();

                        let version = info.latest_version.clone();
                        let installer = Arc::clone(&self.config.update_installer);
                        let tx = self.update.bg_event_tx.clone();
                        tokio::spawn(async move {
                            let prepare_res = tokio::task::spawn_blocking(move || {
                                installer.prepare_update(&staged_path, kind, &version)
                            })
                            .await;

                            match prepare_res {
                                Ok(Ok(prepared)) => {
                                    let _ = tx.send(UpdateBgEvent::DownloadPrepared {
                                        download_id,
                                        info,
                                        prepared,
                                    });
                                }
                                Ok(Err(err)) => {
                                    let _ = tx.send(UpdateBgEvent::DownloadFailed {
                                        download_id,
                                        info,
                                        message: err.to_string(),
                                    });
                                }
                                Err(err) => {
                                    let _ = tx.send(UpdateBgEvent::DownloadFailed {
                                        download_id,
                                        info,
                                        message: format!("Ошибка установки обновления: {err}"),
                                    });
                                }
                            }
                        });
                    }
                }
            }
            UpdateBgEvent::DownloadManualAction {
                download_id,
                info,
                message,
                archive_path,
            } => {
                if download_id != self.update.download_id {
                    return;
                }
                self.update.download_active = false;
                self.update.download_cancel = None;
                self.set_update_state(UpdateUiState::ManualActionRequired {
                    info,
                    message,
                    archive_path,
                });
                self.commit();
            }
            UpdateBgEvent::DownloadPrepared {
                download_id,
                info,
                prepared,
            } => {
                if download_id != self.update.download_id {
                    return;
                }
                self.update.download_active = false;
                self.update.download_cancel = None;
                if let Some(http) = self.http.clone() {
                    self.call_fsm
                        .leave_call(
                            &http,
                            self.media.as_ref(),
                            self.notifications.as_ref(),
                            &mut self.state,
                        )
                        .await;
                }
                self.call_fsm
                    .force_reset(
                        self.media.as_ref(),
                        self.notifications.as_ref(),
                        &mut self.state,
                    )
                    .await;
                self.on_call_ended_network_mode();
                self.set_update_state(UpdateUiState::ReadyToRestart { info });
                self.commit();
                self.config.update_installer.notify_restart_ready(prepared);
            }
            UpdateBgEvent::DownloadFailed {
                download_id,
                info,
                message,
            } => {
                if download_id != self.update.download_id {
                    return;
                }
                self.update.download_active = false;
                self.update.download_cancel = None;
                self.set_update_state(UpdateUiState::Failed { info, message });
                self.commit();
            }
            UpdateBgEvent::DownloadCancelled { download_id, info } => {
                if download_id != self.update.download_id {
                    return;
                }
                self.update.download_active = false;
                self.update.download_cancel = None;
                self.set_update_state(UpdateUiState::Available {
                    info,
                    dismissed: false,
                });
                self.commit();
            }
        }
    }

    pub(super) fn handle_start_update_download(&mut self) {
        if self.is_update_download_in_flight() {
            return;
        }
        let Some(offer) = self.update.active_offer.clone() else {
            return;
        };
        self.start_download_for_offer(offer);
    }

    pub(super) fn handle_cancel_update_download(&mut self) {
        if !matches!(self.state.update, UpdateUiState::Downloading { .. }) {
            return;
        }
        let info = self
            .update
            .active_offer
            .as_ref()
            .map(|offer| offer.info.clone())
            .or_else(|| current_offer_info(&self.state.update));
        self.cancel_active_download_internal();
        if let Some(info) = info {
            self.set_update_state(UpdateUiState::Available {
                info,
                dismissed: false,
            });
            self.commit();
        }
    }

    pub(super) async fn handle_retry_update(&mut self, shutdown_rx: &mut watch::Receiver<bool>) {
        if self.is_update_download_in_flight() {
            return;
        }

        let server_url = self
            .update
            .active_offer
            .as_ref()
            .map(|o| o.server_url.clone())
            .or_else(|| self.update.last_offer_server_url.clone())
            .or_else(|| (!self.state.server_url.is_empty()).then(|| self.state.server_url.clone()))
            .or_else(|| self.config.default_server_url.clone());

        let Some(server_url) = server_url else {
            return;
        };

        let can_switch_server = current_can_switch_server(&self.state.update)
            .unwrap_or(self.update.last_offer_can_switch_server);

        let outcome = match self
            .fetch_manifest_cancellable(&server_url, STARTUP_MANIFEST_TIMEOUT, shutdown_rx)
            .await
        {
            Some(outcome) => outcome,
            None => return,
        };

        match outcome {
            ManifestFetchOutcome::NotConfigured => {
                self.update.checked_server_url = normalize_server_key(&server_url);
                self.update.active_offer = None;
                self.set_update_state(UpdateUiState::Idle);
                self.commit();
            }
            ManifestFetchOutcome::Manifest(manifest) => {
                match evaluate_update(
                    self.config.current_version,
                    &manifest,
                    &self.config.target_platform,
                ) {
                    UpdateEvaluation::UpToDate => {
                        self.update.checked_server_url = normalize_server_key(&server_url);
                        self.update.active_offer = None;
                        self.set_update_state(UpdateUiState::Idle);
                        self.commit();
                    }
                    UpdateEvaluation::MandatoryUnsupportedPlatform => {
                        self.update.checked_server_url = None;
                        self.apply_mandatory_unsupported(&server_url, &manifest, can_switch_server);
                        self.commit();
                    }
                    UpdateEvaluation::Available { mandatory, target } => {
                        if !mandatory {
                            self.update.checked_server_url = normalize_server_key(&server_url);
                        } else {
                            self.update.checked_server_url = None;
                        }
                        let info = self.build_offer_view(
                            &server_url,
                            &manifest,
                            &target.url,
                            target.size_bytes,
                            mandatory,
                            can_switch_server,
                        );
                        let offer = ActiveUpdateOffer {
                            server_url: server_url.clone(),
                            target,
                            info,
                        };
                        self.update.last_offer_server_url = Some(server_url);
                        self.update.last_offer_can_switch_server = can_switch_server;
                        self.update.active_offer = Some(offer.clone());
                        self.start_download_for_offer(offer);
                    }
                }
            }
            ManifestFetchOutcome::SkippedInsecureHttp => {
                if let Some(info) = current_offer_info(&self.state.update)
                    .or_else(|| self.update.active_offer.as_ref().map(|o| o.info.clone()))
                {
                    self.set_update_state(UpdateUiState::Failed {
                        info,
                        message: "Обновление по незащищённому HTTP запрещено".to_string(),
                    });
                    self.commit();
                }
            }
            ManifestFetchOutcome::Failed(reason) => {
                if let Some(info) = current_offer_info(&self.state.update)
                    .or_else(|| self.update.active_offer.as_ref().map(|o| o.info.clone()))
                {
                    self.set_update_state(UpdateUiState::Failed {
                        info,
                        message: reason,
                    });
                    self.commit();
                }
            }
        }
    }

    pub(super) fn handle_dismiss_update(&mut self) {
        match self.state.update.clone() {
            UpdateUiState::Available { info, .. }
            | UpdateUiState::Failed { info, .. }
            | UpdateUiState::ManualActionRequired { info, .. } => {
                if !info.mandatory {
                    self.set_update_state(UpdateUiState::Available {
                        info,
                        dismissed: true,
                    });
                    self.commit();
                } else if info.can_switch_server {
                    self.update.active_offer = None;
                    self.update.checked_server_url = None;
                    self.set_update_state(UpdateUiState::Idle);
                    self.commit();
                }
            }
            UpdateUiState::MandatoryUnsupported {
                can_switch_server: true,
                ..
            } => {
                self.update.active_offer = None;
                self.update.checked_server_url = None;
                self.set_update_state(UpdateUiState::Idle);
                self.commit();
            }
            UpdateUiState::MandatoryUnsupported {
                can_switch_server: false,
                ..
            }
            | UpdateUiState::Idle
            | UpdateUiState::Downloading { .. }
            | UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. }
            | UpdateUiState::ReadyToRestart { .. } => {}
        }
    }

    fn is_update_download_in_flight(&self) -> bool {
        self.update.download_active
            || matches!(
                self.state.update,
                UpdateUiState::Downloading { .. }
                    | UpdateUiState::Verifying { .. }
                    | UpdateUiState::Installing { .. }
                    | UpdateUiState::ReadyToRestart { .. }
            )
    }

    fn start_download_for_offer(&mut self, offer: ActiveUpdateOffer) {
        let Some(http_client) = self.update.http_client.clone() else {
            self.set_update_state(UpdateUiState::Failed {
                info: offer.info,
                message: "HTTP-клиент обновлений недоступен".to_string(),
            });
            self.commit();
            return;
        };

        self.update.download_id = self.update.download_id.wrapping_add(1);
        let download_id = self.update.download_id;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.update.download_cancel = Some(cancel_tx);
        self.update.download_active = true;

        let installer = Arc::clone(&self.config.update_installer);
        let target_platform = self.config.target_platform.clone();
        let tx = self.update.bg_event_tx.clone();

        tokio::spawn(async move {
            let installer_for_check = Arc::clone(&installer);
            let target_access = tokio::select! {
                biased;
                () = wait_for_cancel(&mut cancel_rx) => {
                    let _ = tx.send(UpdateBgEvent::DownloadCancelled {
                        download_id,
                        info: offer.info,
                    });
                    return;
                }
                res = tokio::task::spawn_blocking(move || installer_for_check.check_install_target()) => {
                    match res {
                        Ok(access) => access,
                        Err(err) => {
                            let _ = tx.send(UpdateBgEvent::DownloadFailed {
                                download_id,
                                info: offer.info,
                                message: format!("Ошибка проверки каталога установки: {err}"),
                            });
                            return;
                        }
                    }
                }
            };

            let (mut info, artifact_url, expected_sha256, expected_size_bytes, install_mode) =
                match target_access {
                    CoreUpdateTargetAccess::Unsupported { reason } => {
                        let _ = tx.send(UpdateBgEvent::DownloadManualAction {
                            download_id,
                            info: offer.info,
                            message: reason,
                            archive_path: None,
                        });
                        return;
                    }
                    CoreUpdateTargetAccess::ReadOnlyRequiresElevation { install_dir } => {
                        if target_platform.starts_with("windows-")
                            && let (Some(inst_url), Some(inst_sha), Some(inst_size)) = (
                                offer.target.installer_url.as_deref(),
                                offer.target.installer_sha256.as_deref(),
                                offer.target.installer_size_bytes,
                            )
                        {
                            let mut updated_info = offer.info.clone();
                            updated_info.size_bytes = inst_size;
                            updated_info.download_host =
                                resolve_display_host(&offer.server_url, inst_url);
                            (
                                updated_info,
                                inst_url.to_string(),
                                inst_sha.to_string(),
                                inst_size,
                                InstallMode::Prepare(CoreStagedArtifactKind::WindowsInstaller),
                            )
                        } else {
                            (
                                offer.info.clone(),
                                offer.target.url.clone(),
                                offer.target.sha256.clone(),
                                offer.target.size_bytes,
                                InstallMode::ManualArchive { install_dir },
                            )
                        }
                    }
                    CoreUpdateTargetAccess::Writable => (
                        offer.info.clone(),
                        offer.target.url.clone(),
                        offer.target.sha256.clone(),
                        offer.target.size_bytes,
                        InstallMode::Prepare(CoreStagedArtifactKind::ZipArchive),
                    ),
                };

            let installer_for_staging = Arc::clone(&installer);
            let staging_root = tokio::select! {
                biased;
                () = wait_for_cancel(&mut cancel_rx) => {
                    let _ = tx.send(UpdateBgEvent::DownloadCancelled { download_id, info });
                    return;
                }
                res = tokio::task::spawn_blocking(move || installer_for_staging.staging_root()) => {
                    match res {
                        Ok(Ok(path)) => path,
                        Ok(Err(err)) => {
                            let _ = tx.send(UpdateBgEvent::DownloadFailed {
                                download_id,
                                info,
                                message: err.to_string(),
                            });
                            return;
                        }
                        Err(err) => {
                            let _ = tx.send(UpdateBgEvent::DownloadFailed {
                                download_id,
                                info,
                                message: format!("Ошибка подготовки каталога загрузки: {err}"),
                            });
                            return;
                        }
                    }
                }
            };

            info.size_bytes = expected_size_bytes;
            let _ = tx.send(UpdateBgEvent::DownloadStarted {
                download_id,
                info: info.clone(),
                total_bytes: expected_size_bytes,
            });

            let progress_tx = tx.clone();
            let progress_info = info.clone();
            let download_res = http_client
                .download_artifact(
                    ArtifactDownloadSpec {
                        server_url: &offer.server_url,
                        artifact_url: &artifact_url,
                        expected_sha256: &expected_sha256,
                        expected_size_bytes,
                        staging_root: &staging_root,
                    },
                    &mut cancel_rx,
                    move |progress| {
                        let _ = progress_tx.send(UpdateBgEvent::DownloadProgress {
                            download_id,
                            info: progress_info.clone(),
                            downloaded_bytes: progress.downloaded_bytes,
                            total_bytes: progress.total_bytes,
                        });
                    },
                )
                .await;

            let staged_path = match download_res {
                Ok(path) => path,
                Err(err) => {
                    if *cancel_rx.borrow() {
                        let _ = tx.send(UpdateBgEvent::DownloadCancelled {
                            download_id,
                            info: offer.info,
                        });
                    } else {
                        let _ = tx.send(UpdateBgEvent::DownloadFailed {
                            download_id,
                            info,
                            message: err.to_string(),
                        });
                    }
                    return;
                }
            };

            if *cancel_rx.borrow() {
                if let Some(run_dir) = staged_path.parent() {
                    let _ = tokio::fs::remove_dir_all(run_dir).await;
                }
                let _ = tx.send(UpdateBgEvent::DownloadCancelled {
                    download_id,
                    info: offer.info,
                });
                return;
            }

            let _ = tx.send(UpdateBgEvent::DownloadVerifying {
                download_id,
                info: info.clone(),
            });
            let _ = tx.send(UpdateBgEvent::DownloadReadyToPrepare {
                download_id,
                info,
                staged_path,
                install_mode,
            });
        });
    }

    async fn fetch_manifest_cancellable(
        &self,
        server_url: &str,
        timeout: Duration,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> Option<ManifestFetchOutcome> {
        let Some(http_client) = self.update.http_client.clone() else {
            return Some(ManifestFetchOutcome::Failed(
                "update HTTP client unavailable".to_string(),
            ));
        };
        tokio::select! {
            biased;
            () = wait_for_shutdown(shutdown_rx) => None,
            outcome = http_client.fetch_manifest(server_url, timeout) => Some(outcome),
        }
    }

    fn apply_available_offer(
        &mut self,
        server_url: &str,
        manifest: &UpdateManifestDto,
        target: UpdateTargetDto,
        mandatory: bool,
        can_switch_server: bool,
    ) {
        let info = self.build_offer_view(
            server_url,
            manifest,
            &target.url,
            target.size_bytes,
            mandatory,
            can_switch_server,
        );
        self.update.last_offer_server_url = Some(server_url.to_string());
        self.update.last_offer_can_switch_server = can_switch_server;
        self.update.active_offer = Some(ActiveUpdateOffer {
            server_url: server_url.to_string(),
            target,
            info: info.clone(),
        });

        if let Some(last_err) = self.update.pending_last_update_error.take() {
            self.clear_duplicate_last_update_error(&last_err);
            self.set_update_state(UpdateUiState::Failed {
                info,
                message: last_err,
            });
        } else {
            self.set_update_state(UpdateUiState::Available {
                info,
                dismissed: false,
            });
        }
    }

    fn apply_mandatory_unsupported(
        &mut self,
        server_url: &str,
        manifest: &UpdateManifestDto,
        can_switch_server: bool,
    ) {
        self.update.active_offer = None;
        self.update.last_offer_server_url = Some(server_url.to_string());
        self.update.last_offer_can_switch_server = can_switch_server;
        let source_host = format_server_host(server_url);
        self.set_update_state(UpdateUiState::MandatoryUnsupported {
            current_version: self.config.current_version.to_string(),
            latest_version: manifest.version.to_string(),
            min_supported_version: manifest.min_supported_version.map(|v| v.to_string()),
            release_notes: manifest
                .release_notes
                .as_deref()
                .map(normalize_release_notes),
            source_host,
            can_switch_server,
        });
    }

    fn build_offer_view(
        &self,
        server_url: &str,
        manifest: &UpdateManifestDto,
        artifact_url: &str,
        size_bytes: u64,
        mandatory: bool,
        can_switch_server: bool,
    ) -> UpdateOfferView {
        UpdateOfferView {
            current_version: self.config.current_version.to_string(),
            latest_version: manifest.version.to_string(),
            min_supported_version: manifest.min_supported_version.map(|v| v.to_string()),
            release_notes: manifest
                .release_notes
                .as_deref()
                .map(normalize_release_notes),
            size_bytes,
            source_host: format_server_host(server_url),
            download_host: resolve_display_host(server_url, artifact_url),
            mandatory,
            can_switch_server,
        }
    }

    fn surface_pending_last_error_for_logged_out(&mut self) {
        if let Some(err) = self.update.pending_last_update_error.clone()
            && self.state.auth_error.is_none()
        {
            self.state.auth_error = Some(err);
            self.update.last_error_in_auth_error = true;
            self.commit();
        }
    }

    fn surface_pending_last_error_post_restore(&mut self) {
        let Some(err) = self.update.pending_last_update_error.take() else {
            return;
        };
        if self.state.auth_phase == AuthPhase::Authenticated {
            if self.state.status_banner.is_none() {
                self.state.set_status_banner(Some(err));
                self.update.last_error_in_status_banner = true;
                self.commit();
            }
        } else if self.state.auth_error.is_none() {
            self.state.auth_error = Some(err);
            self.update.last_error_in_auth_error = true;
            self.commit();
        }
    }

    fn clear_duplicate_last_update_error(&mut self, err_msg: &str) {
        if self.update.last_error_in_auth_error {
            if self.state.auth_error.as_deref() == Some(err_msg) {
                self.state.auth_error = None;
            }
            self.update.last_error_in_auth_error = false;
        }
        if self.update.last_error_in_status_banner {
            if self.state.status_banner.as_deref() == Some(err_msg) {
                self.state.set_status_banner(None);
            }
            self.update.last_error_in_status_banner = false;
        }
    }
}

pub(super) enum InstallMode {
    Prepare(CoreStagedArtifactKind),
    ManualArchive { install_dir: PathBuf },
}

pub(super) async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
}

fn normalize_server_key(raw: &str) -> Option<String> {
    let mut url = normalize_update_server_url(raw).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.as_str().trim_end_matches('/').to_string())
}

fn normalize_release_notes(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

fn format_display_host(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => url.as_str().to_string(),
    }
}

fn format_server_host(server_url: &str) -> String {
    normalize_update_server_url(server_url)
        .map(|u| format_display_host(&u))
        .unwrap_or_else(|_| server_url.trim().to_string())
}

fn resolve_display_host(server_url: &str, artifact_url: &str) -> String {
    let trimmed = artifact_url.trim();
    if trimmed.starts_with('/') {
        if let Ok(base) = normalize_update_server_url(server_url)
            && let Ok(joined) = base.join(trimmed)
        {
            return format_display_host(&joined);
        }
        return format_server_host(server_url);
    }
    Url::parse(trimmed)
        .map(|u| format_display_host(&u))
        .unwrap_or_else(|_| format_server_host(server_url))
}

fn current_offer_info(state: &UpdateUiState) -> Option<UpdateOfferView> {
    match state {
        UpdateUiState::Available { info, .. }
        | UpdateUiState::Downloading { info, .. }
        | UpdateUiState::Verifying { info }
        | UpdateUiState::Installing { info }
        | UpdateUiState::ReadyToRestart { info }
        | UpdateUiState::ManualActionRequired { info, .. }
        | UpdateUiState::Failed { info, .. } => Some(info.clone()),
        UpdateUiState::Idle | UpdateUiState::MandatoryUnsupported { .. } => None,
    }
}

fn current_can_switch_server(state: &UpdateUiState) -> Option<bool> {
    match state {
        UpdateUiState::Available { info, .. }
        | UpdateUiState::Downloading { info, .. }
        | UpdateUiState::Verifying { info }
        | UpdateUiState::Installing { info }
        | UpdateUiState::ReadyToRestart { info }
        | UpdateUiState::ManualActionRequired { info, .. }
        | UpdateUiState::Failed { info, .. } => Some(info.can_switch_server),
        UpdateUiState::MandatoryUnsupported {
            can_switch_server, ..
        } => Some(*can_switch_server),
        UpdateUiState::Idle => None,
    }
}
