//! Android host core (`RudisCoreHost`), EGL, UI session, emoji, storage, media engine bridge,
//! and JNI entrypoints.

pub mod egl;
pub mod emoji;
#[cfg(target_os = "android")]
pub mod jni_entry;
pub mod media;
pub mod protocol;
pub mod storage;
pub mod ui_session;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rudis_core::{
    AuthPhase, CoreCommand, CoreRuntime, CoreRuntimeConfig, MemoryTrimLevel, NotificationSink,
    UiWaker,
};
use tokio::sync::watch;
use uuid::Uuid;

use crate::media::{AndroidMediaEngine, AudioPipelineState, CallMediaBridge};
use crate::protocol::{HostEvent, ProtocolError, TrimLevel, parse_host_event};
use crate::storage::{AndroidSecretStore, AndroidStateStorage, KeystoreBridge};

/// Platform notification and sound bridge implemented in Kotlin (`AndroidNotificationSink.kt`).
pub trait NotificationBridge: Send + Sync + 'static {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str);
    fn start_ringtone(&self, call_id: Uuid, caller_name: &str);
    fn stop_ringtone(&self);
    fn play_message_sound(&self);
    fn set_unread_badge(&self, count: u32);
    fn play_mute_sound(&self) {}
    fn play_unmute_sound(&self) {}
    fn play_deafen_sound(&self) {}
    fn play_undeafen_sound(&self) {}
    fn play_call_join_sound(&self) {}
    fn play_call_leave_sound(&self) {}
}

/// [`NotificationSink`] adapter forwarding in-process notifications to [`NotificationBridge`].
pub struct AndroidNotificationSink {
    bridge: Arc<dyn NotificationBridge>,
}

impl AndroidNotificationSink {
    #[must_use]
    pub fn new(bridge: Arc<dyn NotificationBridge>) -> Self {
        Self { bridge }
    }
}

impl NotificationSink for AndroidNotificationSink {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str) {
        self.bridge.notify_message(chat_id, title, body);
    }

    fn start_ringtone(&self, call_id: Uuid, caller_name: &str) {
        self.bridge.start_ringtone(call_id, caller_name);
    }

    fn stop_ringtone(&self) {
        self.bridge.stop_ringtone();
    }

    fn play_message_sound(&self) {
        self.bridge.play_message_sound();
    }

    fn set_unread_badge(&self, count: u32) {
        self.bridge.set_unread_badge(count);
    }

    fn play_mute_sound(&self) {
        self.bridge.play_mute_sound();
    }

    fn play_unmute_sound(&self) {
        self.bridge.play_unmute_sound();
    }

    fn play_deafen_sound(&self) {
        self.bridge.play_deafen_sound();
    }

    fn play_undeafen_sound(&self) {
        self.bridge.play_undeafen_sound();
    }

    fn play_call_join_sound(&self) {
        self.bridge.play_call_join_sound();
    }

    fn play_call_leave_sound(&self) {
        self.bridge.play_call_leave_sound();
    }
}

/// `Application`-scope shell bridge implemented in Kotlin (`RudisApp.kt`).
pub trait HostShellBridge: Send + Sync + 'static {
    /// Registers or unregisters `ConnectivityManager.NetworkCallback` based on `!snap.is_suspended`.
    fn set_network_callback_active(&self, active: bool);
    /// Deletes temporary upload files in `cacheDir` on any transition `auth_phase -> LoggedOut`.
    fn clear_upload_cache(&self);
}

/// Configuration for initializing [`RudisCoreHost`].
#[derive(Clone, Debug)]
pub struct HostInitConfig {
    pub files_dir: PathBuf,
    pub device_label: String,
    pub default_server_url: Option<String>,
    pub os_version: String,
}

/// Platform bridge dependencies required to construct [`RudisCoreHost`].
pub struct HostBridges {
    pub keystore: Arc<dyn KeystoreBridge>,
    pub media: Arc<dyn CallMediaBridge>,
    pub notifications: Arc<dyn NotificationBridge>,
    pub shell: Arc<dyn HostShellBridge>,
    pub waker: Arc<dyn UiWaker>,
}

static CORE_HOST: OnceLock<Arc<RudisCoreHost>> = OnceLock::new();

/// Process-lifetime Android core host (`Application`-scope, survives `MainActivity` recreation).
pub struct RudisCoreHost {
    runtime: CoreRuntime,
    media: Arc<AndroidMediaEngine>,
    storage: Arc<AndroidStateStorage>,
    secret_store: Arc<AndroidSecretStore>,
    audio_pipeline: Arc<AudioPipelineState>,
    session_epoch: Arc<AtomicU64>,
    observer_shutdown_tx: watch::Sender<bool>,
    observer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl RudisCoreHost {
    /// Installs the `rustls` ring crypto provider once per process.
    pub fn install_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    /// Initializes the global singleton [`RudisCoreHost`] if not already initialized.
    pub fn init_global(config: HostInitConfig, bridges: HostBridges) -> Result<Arc<Self>, String> {
        if let Some(existing) = CORE_HOST.get() {
            return Ok(Arc::clone(existing));
        }
        let host = Self::new(config, bridges)?;
        Ok(Arc::clone(CORE_HOST.get_or_init(|| host)))
    }

    /// Returns the initialized global [`RudisCoreHost`], if any.
    #[must_use]
    pub fn global() -> Option<Arc<Self>> {
        CORE_HOST.get().cloned()
    }

    /// Creates a new [`RudisCoreHost`] instance (also usable directly in unit tests).
    pub fn new(config: HostInitConfig, bridges: HostBridges) -> Result<Arc<Self>, String> {
        Self::install_crypto_provider();
        let storage = Arc::new(AndroidStateStorage::new(config.files_dir));
        let secret_store = Arc::new(AndroidSecretStore::new(bridges.keystore));
        let audio_pipeline = Arc::new(AudioPipelineState::new());
        let media = Arc::new(AndroidMediaEngine::new(
            bridges.media,
            Arc::clone(&bridges.waker),
            Arc::clone(&audio_pipeline),
        ));
        let notification_sink = Arc::new(AndroidNotificationSink::new(bridges.notifications));
        let core_cfg = CoreRuntimeConfig::for_android(
            config.device_label,
            config.default_server_url,
            config.os_version,
        )
        .with_part_storage(storage.clone());
        let runtime = CoreRuntime::with_config(
            storage.clone(),
            secret_store.clone(),
            media.clone(),
            notification_sink,
            bridges.waker,
            core_cfg,
        )?;

        let session_epoch = Arc::new(AtomicU64::new(1));
        let (observer_shutdown_tx, observer_shutdown_rx) = watch::channel(false);
        let snapshot_rx = runtime.subscribe_snapshots();
        let observer_thread = spawn_snapshot_observer(
            snapshot_rx,
            observer_shutdown_rx,
            bridges.shell,
            Arc::clone(&session_epoch),
            Arc::clone(&media),
        )?;

        Ok(Arc::new(Self {
            runtime,
            media,
            storage,
            secret_store,
            audio_pipeline,
            session_epoch,
            observer_shutdown_tx,
            observer_thread: Mutex::new(Some(observer_thread)),
        }))
    }

    #[must_use]
    pub fn runtime(&self) -> &CoreRuntime {
        &self.runtime
    }

    #[must_use]
    pub fn media(&self) -> &Arc<AndroidMediaEngine> {
        &self.media
    }

    #[must_use]
    pub fn storage(&self) -> &Arc<AndroidStateStorage> {
        &self.storage
    }

    #[must_use]
    pub fn secret_store(&self) -> &Arc<AndroidSecretStore> {
        &self.secret_store
    }

    #[must_use]
    pub fn audio_pipeline(&self) -> &Arc<AudioPipelineState> {
        &self.audio_pipeline
    }

    #[must_use]
    pub fn session_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::Acquire)
    }

    /// Parses and dispatches an `Application`-scope UTF-8 JSON event (`nativeHostEvent`).
    pub fn handle_host_event(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        let event = parse_host_event(bytes)?;
        self.dispatch_host_event(event);
        Ok(())
    }

    /// Dispatches a parsed `Application`-scope [`HostEvent`] without requiring an `Activity`.
    pub fn dispatch_host_event(&self, event: HostEvent) {
        match event {
            HostEvent::NetworkChanged {
                force_reconnect,
                transport,
            } => {
                let _ = self.runtime.send_command(CoreCommand::NetworkChanged {
                    force_reconnect,
                    transport,
                });
            }
            HostEvent::SetMuted { muted } => {
                let _ = self.runtime.send_command(CoreCommand::SetMuted(muted));
            }
            HostEvent::SetDeafened { deafened } => {
                let _ = self
                    .runtime
                    .send_command(CoreCommand::SetDeafened(deafened));
            }
            HostEvent::LeaveCall => {
                let _ = self.runtime.send_command(CoreCommand::LeaveCall);
            }
            HostEvent::CameraFailed { call_session_id } => {
                if self.media.on_camera_failed(call_session_id) {
                    let _ = self
                        .runtime
                        .send_command(CoreCommand::SetCameraEnabled(false));
                }
            }
            HostEvent::AudioOutputsChanged { outputs, active_id } => {
                self.media.on_audio_outputs_changed(outputs, active_id);
            }
            HostEvent::AudioFocusChanged { state } => {
                self.media.on_audio_focus_changed(state);
            }
            HostEvent::RoomEvent {
                call_session_id,
                event,
            } => {
                let _ = self.media.on_room_event(call_session_id, event);
            }
            HostEvent::LeaveAck { call_session_id } => {
                let _ = self.media.on_leave_ack(call_session_id);
            }
            HostEvent::TrimMemory { level } => {
                let core_level = match level {
                    TrimLevel::Moderate => MemoryTrimLevel::Moderate,
                    TrimLevel::Critical => MemoryTrimLevel::Critical,
                };
                if core_level == MemoryTrimLevel::Critical
                    && self.media.current_call_session_id() == 0
                {
                    rudis_denoise::FE_SLOT.free_if_idle();
                }
                let _ = self.runtime.send_command(CoreCommand::TrimMemory {
                    level: core_level,
                    pinned_image_ids: HashSet::new(),
                    pinned_avatar_ids: HashSet::new(),
                });
            }
        }
    }
}

impl Drop for RudisCoreHost {
    fn drop(&mut self) {
        let _ = self.observer_shutdown_tx.send(true);
        if let Some(handle) = self
            .observer_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Poll cadence for low-bandwidth screen tile `TileAck` / 3 s keepalive while subscribed.
const TILE_ACK_POLL_INTERVAL: Duration = Duration::from_millis(250);

fn new_tile_ack_interval() -> tokio::time::Interval {
    let mut iv = tokio::time::interval_at(
        tokio::time::Instant::now() + TILE_ACK_POLL_INTERVAL,
        TILE_ACK_POLL_INTERVAL,
    );
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    iv
}

async fn maybe_tick(interval: &mut Option<tokio::time::Interval>) {
    match interval {
        Some(iv) => {
            iv.tick().await;
        }
        None => std::future::pending().await,
    }
}

fn spawn_snapshot_observer(
    mut snapshot_rx: watch::Receiver<Arc<rudis_core::AppStateSnapshot>>,
    mut shutdown_rx: watch::Receiver<bool>,
    shell_bridge: Arc<dyn HostShellBridge>,
    session_epoch: Arc<AtomicU64>,
    media: Arc<AndroidMediaEngine>,
) -> Result<JoinHandle<()>, String> {
    thread::Builder::new()
        .name("rudis-android-host-observer".to_string())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                tracing::error!("failed to build rudis-android snapshot observer runtime");
                return;
            };
            rt.block_on(async move {
                let initial = snapshot_rx.borrow_and_update().clone();
                let mut last_network_active = !initial.is_suspended;
                let mut last_auth_phase = initial.auth_phase;
                shell_bridge.set_network_callback_active(last_network_active);

                let mut tile_sub_rx = media.subscribe_tile_sub_active();
                let mut tile_sub_closed = false;
                let mut tile_ack_interval = if *tile_sub_rx.borrow_and_update() {
                    Some(new_tile_ack_interval())
                } else {
                    None
                };

                loop {
                    tokio::select! {
                        changed = snapshot_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            let snap = snapshot_rx.borrow_and_update().clone();
                            let desired_network_active = !snap.is_suspended;
                            if desired_network_active != last_network_active {
                                last_network_active = desired_network_active;
                                shell_bridge.set_network_callback_active(desired_network_active);
                            }
                            if last_auth_phase != AuthPhase::LoggedOut
                                && snap.auth_phase == AuthPhase::LoggedOut
                            {
                                session_epoch.fetch_add(1, Ordering::AcqRel);
                                shell_bridge.clear_upload_cache();
                            }
                            last_auth_phase = snap.auth_phase;
                        }
                        _ = maybe_tick(&mut tile_ack_interval), if tile_ack_interval.is_some() => {
                            let _ = media.poll_tile_ack_keepalive();
                        }
                        sub_changed = tile_sub_rx.changed(), if !tile_sub_closed => {
                            match sub_changed {
                                Ok(()) => {
                                    if *tile_sub_rx.borrow_and_update() {
                                        if tile_ack_interval.is_none() {
                                            tile_ack_interval = Some(new_tile_ack_interval());
                                        }
                                    } else {
                                        tile_ack_interval = None;
                                    }
                                }
                                Err(_) => {
                                    tile_sub_closed = true;
                                    tile_ack_interval = None;
                                }
                            }
                        }
                        shut = shutdown_rx.changed() => {
                            if shut.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            });
        })
        .map_err(|err| format!("failed to spawn snapshot observer thread: {err}"))
}

#[cfg(test)]
mod lib_tests;
