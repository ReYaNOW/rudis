//! Android host core (`RudisCoreHost`), storage, media engine bridge, and JNI protocol.

pub mod media;
pub mod protocol;
pub mod storage;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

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
        );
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
            HostEvent::NetworkChanged { force_reconnect } => {
                let _ = self
                    .runtime
                    .send_command(CoreCommand::NetworkChanged { force_reconnect });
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

fn spawn_snapshot_observer(
    mut snapshot_rx: watch::Receiver<Arc<rudis_core::AppStateSnapshot>>,
    mut shutdown_rx: watch::Receiver<bool>,
    shell_bridge: Arc<dyn HostShellBridge>,
    session_epoch: Arc<AtomicU64>,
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
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use rudis_core::{
        AppStateSnapshot, CountingUiWaker, MediaDevice, MediaEngineError, SecretStoreError,
    };

    use super::*;
    use crate::media::{JoinRoomCommand, PlayoutVolumes, RoomConnectionState};

    struct NoopKeystore;
    impl KeystoreBridge for NoopKeystore {
        fn save_secret(&self, _key: &str, _bytes: &[u8]) -> Result<(), SecretStoreError> {
            Ok(())
        }
        fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
            Ok(None)
        }
        fn delete_secret(&self, _key: &str) -> Result<(), SecretStoreError> {
            Ok(())
        }
    }

    struct NoopCallBridge;
    impl CallMediaBridge for NoopCallBridge {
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
        fn set_camera_enabled(
            &self,
            _call_session_id: u64,
            _enabled: bool,
            _device_id: &str,
        ) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn switch_camera(
            &self,
            _call_session_id: u64,
            _device_id: &str,
        ) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn set_audio_output(&self, _device_id: Option<&str>) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn set_playout_volumes(
            &self,
            _call_session_id: u64,
            _volumes: &PlayoutVolumes,
        ) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            Ok(Vec::new())
        }
    }

    struct NoopNotifications;
    impl NotificationBridge for NoopNotifications {
        fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}
        fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
        fn stop_ringtone(&self) {}
        fn play_message_sound(&self) {}
        fn set_unread_badge(&self, _count: u32) {}
    }

    struct RecordingShellBridge {
        network_states: Mutex<Vec<bool>>,
        upload_cache_clears: AtomicUsize,
    }

    impl RecordingShellBridge {
        fn new() -> Self {
            Self {
                network_states: Mutex::new(Vec::new()),
                upload_cache_clears: AtomicUsize::new(0),
            }
        }
    }

    impl HostShellBridge for RecordingShellBridge {
        fn set_network_callback_active(&self, active: bool) {
            self.network_states.lock().expect("lock").push(active);
        }

        fn clear_upload_cache(&self) {
            self.upload_cache_clears.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn test_snapshot_observer_tracks_suspend_and_logout_without_activity() {
        let shell = Arc::new(RecordingShellBridge::new());
        let epoch = Arc::new(AtomicU64::new(1));
        let initial = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            is_suspended: false,
            ..Default::default()
        };
        let (snap_tx, snap_rx) = watch::channel(Arc::new(initial));
        let (shut_tx, shut_rx) = watch::channel(false);

        let handle = spawn_snapshot_observer(snap_rx, shut_rx, shell.clone(), Arc::clone(&epoch))
            .expect("spawn observer");

        // Wait for observer thread to observe initial non-suspended state.
        for _ in 0..50 {
            if !shell.network_states.lock().expect("lock").is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Suspend in background -> set_network_callback_active(false).
        let suspended = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            is_suspended: true,
            ..Default::default()
        };
        snap_tx.send(Arc::new(suspended)).expect("send suspended");

        // Wait briefly for observer thread to process suspended state.
        for _ in 0..50 {
            if shell.network_states.lock().expect("lock").contains(&false) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Transition auth_phase -> LoggedOut -> clear_upload_cache() + session_epoch++.
        let logged_out = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            is_suspended: false,
            ..Default::default()
        };
        snap_tx.send(Arc::new(logged_out)).expect("send logged out");

        for _ in 0..50 {
            if shell.upload_cache_clears.load(Ordering::Acquire) >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let _ = shut_tx.send(true);
        handle.join().expect("join observer");

        assert_eq!(shell.upload_cache_clears.load(Ordering::Acquire), 1);
        assert_eq!(epoch.load(Ordering::Acquire), 2);
        let states = shell.network_states.lock().expect("lock").clone();
        assert_eq!(states.first().copied(), Some(true));
        assert!(states.contains(&false));
        assert_eq!(states.last().copied(), Some(true));

        // Verify RudisCoreHost::new constructs cleanly with Android config.
        let dir = std::env::temp_dir().join(format!("rudis-android-host-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let host = RudisCoreHost::new(
            HostInitConfig {
                files_dir: dir.clone(),
                device_label: "Android Test".to_string(),
                default_server_url: Some("https://rudis.example.test".to_string()),
                os_version: "Android 15 (API 35)".to_string(),
            },
            HostBridges {
                keystore: Arc::new(NoopKeystore),
                media: Arc::new(NoopCallBridge),
                notifications: Arc::new(NoopNotifications),
                shell: Arc::new(RecordingShellBridge::new()),
                waker: Arc::new(CountingUiWaker::new()),
            },
        )
        .expect("host init");
        assert!(
            host.handle_host_event(br#"{"type":"network_changed","force_reconnect":true}"#)
                .is_ok()
        );
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod media_engine_tests {
        use std::sync::{Arc, Mutex};

        use rudis_core::{
            CountingUiWaker, FrameSink, JoinParams, MediaDevice, MediaEngine, MediaEngineError,
            MediaEvent, UiVideoFrame, VideoColorSpace, VideoSlot,
        };
        use uuid::Uuid;

        use crate::media::{
            AUDIO_OUT_BLUETOOTH_ID, AUDIO_OUT_SPEAKER_ID, AndroidMediaEngine, AudioPipelineState,
            CAMERA_BACK_ID, CAMERA_FRONT_ID, CallMediaBridge, JoinRoomCommand, PlayoutVolumes,
            RoomConnectionState, VideoFrameMeta,
        };
        use crate::protocol::{AndroidRoomEvent, ProtocolError};

        #[derive(Debug, Default)]
        struct MockCallBridgeState {
            joins: Vec<JoinRoomCommand>,
            refreshes: Vec<(u64, String, String, RoomConnectionState)>,
            leaves: Vec<u64>,
            camera_sets: Vec<(u64, bool, String)>,
            camera_switches: Vec<(u64, String)>,
            audio_outputs_set: Vec<Option<String>>,
            playout_updates: Vec<(u64, PlayoutVolumes)>,
            fail_disconnected_refresh: bool,
            fail_camera_switch: bool,
            outputs: Vec<MediaDevice>,
        }

        struct MockCallBridge {
            state: Mutex<MockCallBridgeState>,
            auto_leave_ack: Mutex<Option<Arc<AndroidMediaEngine>>>,
        }

        impl MockCallBridge {
            fn new() -> Self {
                Self {
                    state: Mutex::new(MockCallBridgeState {
                        outputs: vec![
                            MediaDevice {
                                id: AUDIO_OUT_SPEAKER_ID.to_string(),
                                name: "Speaker".to_string(),
                                is_default: true,
                            },
                            MediaDevice {
                                id: AUDIO_OUT_BLUETOOTH_ID.to_string(),
                                name: "Bluetooth".to_string(),
                                is_default: false,
                            },
                        ],
                        ..Default::default()
                    }),
                    auto_leave_ack: Mutex::new(None),
                }
            }

            fn set_auto_leave_ack(&self, engine: Arc<AndroidMediaEngine>) {
                *self.auto_leave_ack.lock().expect("lock") = Some(engine);
            }
        }

        impl CallMediaBridge for MockCallBridge {
            fn join_room(&self, cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
                self.state.lock().expect("lock").joins.push(cmd);
                Ok(())
            }

            fn refresh_token(
                &self,
                call_session_id: u64,
                url: &str,
                token: &str,
                state: RoomConnectionState,
            ) -> Result<(), MediaEngineError> {
                let mut st = self.state.lock().expect("lock");
                st.refreshes
                    .push((call_session_id, url.to_string(), token.to_string(), state));
                if state == RoomConnectionState::Disconnected && st.fail_disconnected_refresh {
                    return Err(MediaEngineError::OperationFailed(
                        "reconnect failed".to_string(),
                    ));
                }
                Ok(())
            }

            fn leave_room(&self, call_session_id: u64) -> Result<(), MediaEngineError> {
                self.state
                    .lock()
                    .expect("lock")
                    .leaves
                    .push(call_session_id);
                if let Some(engine) = self.auto_leave_ack.lock().expect("lock").clone() {
                    engine.on_leave_ack(call_session_id);
                }
                Ok(())
            }

            fn set_camera_enabled(
                &self,
                call_session_id: u64,
                enabled: bool,
                device_id: &str,
            ) -> Result<(), MediaEngineError> {
                self.state.lock().expect("lock").camera_sets.push((
                    call_session_id,
                    enabled,
                    device_id.to_string(),
                ));
                Ok(())
            }

            fn switch_camera(
                &self,
                call_session_id: u64,
                device_id: &str,
            ) -> Result<(), MediaEngineError> {
                let mut st = self.state.lock().expect("lock");
                if st.fail_camera_switch {
                    return Err(MediaEngineError::OperationFailed("camera busy".to_string()));
                }
                st.camera_switches
                    .push((call_session_id, device_id.to_string()));
                Ok(())
            }

            fn set_audio_output(&self, device_id: Option<&str>) -> Result<(), MediaEngineError> {
                self.state
                    .lock()
                    .expect("lock")
                    .audio_outputs_set
                    .push(device_id.map(ToString::to_string));
                Ok(())
            }

            fn set_playout_volumes(
                &self,
                call_session_id: u64,
                volumes: &PlayoutVolumes,
            ) -> Result<(), MediaEngineError> {
                self.state
                    .lock()
                    .expect("lock")
                    .playout_updates
                    .push((call_session_id, volumes.clone()));
                Ok(())
            }

            fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
                Ok(self.state.lock().expect("lock").outputs.clone())
            }
        }

        struct CollectingSink {
            frames: Vec<UiVideoFrame>,
        }

        impl FrameSink for CollectingSink {
            fn on_frame(&mut self, frame: &UiVideoFrame) {
                self.frames.push(frame.clone());
            }
        }

        fn sample_join_params(with_video: bool) -> JoinParams {
            JoinParams {
                url: "wss://lk.example.test".to_string(),
                token: "jwt-initial".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video,
                audio_in: None,
                audio_out: Some(AUDIO_OUT_SPEAKER_ID.to_string()),
                camera: Some(CAMERA_FRONT_ID.to_string()),
                ai_noise_suppression: true,
            }
        }

        #[tokio::test]
        async fn test_media_engine_drops_stale_call_session_id_across_join_leave_join() {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(
                bridge.clone(),
                waker.clone(),
                pipeline,
            ));
            bridge.set_auto_leave_ack(engine.clone());
            let mut rx = engine.subscribe_events();

            engine
                .join_room(sample_join_params(false))
                .await
                .expect("join 1");
            let s1 = engine.current_call_session_id();
            assert!(s1 > 0);
            assert!(engine.on_room_event(s1, AndroidRoomEvent::Connected));
            assert_eq!(rx.recv().await.expect("ev"), MediaEvent::Connected);

            engine.leave_room().await.expect("leave 1");
            assert_eq!(engine.current_call_session_id(), 0);
            assert_eq!(
                rx.recv().await.expect("ev"),
                MediaEvent::Disconnected {
                    reason: "local_leave".to_string()
                }
            );

            engine
                .join_room(sample_join_params(false))
                .await
                .expect("join 2");
            let s2 = engine.current_call_session_id();
            assert!(s2 > s1);

            assert!(!engine.on_room_event(
                s1,
                AndroidRoomEvent::Disconnected {
                    reason: "old_disconnect".to_string(),
                    is_local_leave: false,
                }
            ));
            assert!(rx.try_recv().is_err());

            let yuv = vec![128u8; 24];
            assert!(
                !engine
                    .on_video_frame_yuv(
                        s1,
                        VideoFrameMeta {
                            slot: VideoSlot::LocalPreview,
                            width: 4,
                            height: 4,
                            rotation_deg: 0,
                            mirror: true,
                        },
                        VideoColorSpace::Bt601Limited,
                        &yuv,
                    )
                    .expect("stale yuv")
            );
            let mut sink = CollectingSink { frames: Vec::new() };
            engine.poll_video_frames(&mut sink);
            assert!(sink.frames.is_empty());

            let mut pcm = vec![1234_i16; 480];
            let orig = pcm.clone();
            assert!(!engine.on_audio_process_frame(s1, &mut pcm, 480, 48_000, 1, 1));
            assert_eq!(pcm, orig);

            assert!(engine.on_room_event(s2, AndroidRoomEvent::Connected));
            assert_eq!(rx.recv().await.expect("ev"), MediaEvent::Connected);
        }

        #[tokio::test]
        async fn test_media_engine_prejoin_cache_and_camera_switch_on_active_call() {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge.clone(), waker, pipeline));
            let peer_id = Uuid::new_v4();

            engine.set_mic_muted(true).expect("mute");
            engine.set_deafened(true).expect("deafen");
            engine.set_master_output_volume(0.8).expect("master vol");
            engine.set_peer_volume(peer_id, 1.25).expect("peer vol");
            engine
                .set_audio_output(Some(AUDIO_OUT_BLUETOOTH_ID.to_string()))
                .expect("audio out");

            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join");
            {
                let st = bridge.state.lock().expect("lock");
                let cmd = st.joins.last().expect("join cmd");
                assert!(cmd.mic_muted);
                assert!(cmd.deafened);
                assert!((cmd.playout_volumes.master_volume - 0.8).abs() < 1e-5);
                assert_eq!(cmd.playout_volumes.peer_volumes.get(&peer_id), Some(&1.25));
                assert_eq!(cmd.camera, CAMERA_FRONT_ID);
            }

            engine
                .set_camera_enabled(true, Some(CAMERA_BACK_ID.to_string()))
                .expect("switch to back");
            {
                let st = bridge.state.lock().expect("lock");
                assert_eq!(st.camera_switches.len(), 1);
                assert_eq!(st.camera_switches[0].1, CAMERA_BACK_ID);
                assert!(st.camera_sets.is_empty());
            }

            bridge.state.lock().expect("lock").fail_camera_switch = true;
            assert!(
                engine
                    .set_camera_enabled(true, Some(CAMERA_FRONT_ID.to_string()))
                    .is_err()
            );
            bridge.state.lock().expect("lock").fail_camera_switch = false;
            engine
                .set_camera_enabled(true, Some(CAMERA_FRONT_ID.to_string()))
                .expect("switch back to front");
            assert_eq!(bridge.state.lock().expect("lock").camera_switches.len(), 2);
        }

        #[tokio::test]
        async fn test_media_engine_refresh_token_state_machine() {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge.clone(), waker, pipeline));

            assert_eq!(
                engine.refresh_token("jwt-0".to_string()).await,
                Err(MediaEngineError::NotInRoom)
            );

            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join");
            let sid = engine.current_call_session_id();

            assert!(engine.on_room_event(sid, AndroidRoomEvent::Connected));
            engine
                .refresh_token("jwt-conn".to_string())
                .await
                .expect("refresh connected");
            assert_eq!(
                bridge
                    .state
                    .lock()
                    .expect("lock")
                    .refreshes
                    .last()
                    .expect("ref")
                    .3,
                RoomConnectionState::Connected
            );

            assert!(engine.on_room_event(sid, AndroidRoomEvent::Reconnecting));
            engine
                .refresh_token("jwt-reconn".to_string())
                .await
                .expect("refresh reconnecting");
            assert_eq!(
                bridge
                    .state
                    .lock()
                    .expect("lock")
                    .refreshes
                    .last()
                    .expect("ref")
                    .3,
                RoomConnectionState::Reconnecting
            );

            assert!(engine.on_room_event(
                sid,
                AndroidRoomEvent::Disconnected {
                    reason: "network_lost".to_string(),
                    is_local_leave: false,
                }
            ));
            bridge.state.lock().expect("lock").fail_disconnected_refresh = true;
            let err = engine
                .refresh_token("jwt-fail".to_string())
                .await
                .expect_err("expected reconnect failure");
            assert!(matches!(err, MediaEngineError::OperationFailed(_)));

            bridge.state.lock().expect("lock").fail_disconnected_refresh = false;
            engine
                .refresh_token("jwt-ok".to_string())
                .await
                .expect("refresh disconnected ok");
            {
                let st = bridge.state.lock().expect("lock");
                assert_eq!(
                    st.refreshes.last().expect("ref").3,
                    RoomConnectionState::Disconnected
                );
                assert!(!st.playout_updates.is_empty());
                assert!(
                    st.camera_sets
                        .iter()
                        .any(|(s, enabled, dev)| *s == sid && *enabled && dev == CAMERA_FRONT_ID)
                );
            }
        }

        #[tokio::test]
        async fn test_media_engine_ignores_non_uuid_participant_identity_and_uses_canonical_devices()
         {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge.clone(), waker, pipeline));

            let cams = engine.list_cameras().expect("cameras");
            assert_eq!(cams.len(), 2);
            assert_eq!(cams[0].id, CAMERA_FRONT_ID);
            assert!(cams[0].is_default);
            assert_eq!(cams[1].id, CAMERA_BACK_ID);
            assert!(!cams[1].is_default);

            let outs = engine.list_audio_outputs().expect("outputs");
            assert!(outs.iter().any(|d| d.id == AUDIO_OUT_SPEAKER_ID));
            assert!(outs.iter().any(|d| d.id == AUDIO_OUT_BLUETOOTH_ID));

            let mut rx = engine.subscribe_events();
            engine
                .join_room(sample_join_params(false))
                .await
                .expect("join");
            let sid = engine.current_call_session_id();
            let valid_peer = Uuid::new_v4();

            assert!(engine.on_room_event(
                sid,
                AndroidRoomEvent::ActiveSpeakersChanged {
                    identities: vec!["invalid-peer".to_string(), valid_peer.to_string()],
                }
            ));
            assert_eq!(
                rx.recv().await.expect("ev"),
                MediaEvent::SpeakingChanged {
                    user_id: valid_peer,
                    speaking: true,
                }
            );
            assert!(rx.try_recv().is_err());

            assert!(engine.on_room_event(
                sid,
                AndroidRoomEvent::RemoteScreenShareChanged {
                    identity: "not-a-uuid".to_string(),
                    active: true,
                    width: 1280,
                    height: 720,
                    fps: 30,
                }
            ));
            assert!(rx.try_recv().is_err());
        }

        #[tokio::test]
        async fn test_video_frame_yuv_buffer_validation_and_arc_recycle() {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge, waker.clone(), pipeline));
            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join");
            let sid = engine.current_call_session_id();

            let yuv1 = vec![100u8; 24];
            assert!(
                engine
                    .on_video_frame_yuv(
                        sid,
                        VideoFrameMeta {
                            slot: VideoSlot::LocalPreview,
                            width: 4,
                            height: 4,
                            rotation_deg: 90,
                            mirror: true,
                        },
                        VideoColorSpace::Bt709Limited,
                        &yuv1,
                    )
                    .expect("yuv1")
            );

            let mut sink1 = CollectingSink { frames: Vec::new() };
            engine.poll_video_frames(&mut sink1);
            assert_eq!(sink1.frames.len(), 1);
            let f1 = &sink1.frames[0];
            assert_eq!(f1.width, 4);
            assert_eq!(f1.height, 4);
            assert_eq!(f1.rotation_deg, 90);
            assert!(f1.mirror);
            let yuv_arc_1 = f1.yuv_i420.as_ref().expect("yuv_i420 present");
            assert_eq!(yuv_arc_1.color_space, VideoColorSpace::Bt709Limited);
            let y_ptr_1 = Arc::as_ptr(&yuv_arc_1.y);
            drop(sink1);

            let yuv2 = vec![200u8; 24];
            assert!(
                engine
                    .on_video_frame_yuv(
                        sid,
                        VideoFrameMeta {
                            slot: VideoSlot::LocalPreview,
                            width: 4,
                            height: 4,
                            rotation_deg: 180,
                            mirror: true,
                        },
                        VideoColorSpace::Bt709Limited,
                        &yuv2,
                    )
                    .expect("yuv2")
            );

            let mut sink2 = CollectingSink { frames: Vec::new() };
            engine.poll_video_frames(&mut sink2);
            assert_eq!(sink2.frames.len(), 1);
            let f2 = &sink2.frames[0];
            assert_eq!(f2.rotation_deg, 180);
            assert!(f2.mirror);
            let yuv_arc_2 = f2.yuv_i420.as_ref().expect("yuv_i420 present");
            assert_eq!(Arc::as_ptr(&yuv_arc_2.y), y_ptr_1);
            assert_eq!(yuv_arc_2.y[0], 200);

            assert!(matches!(
                engine.on_video_frame_yuv(
                    sid,
                    VideoFrameMeta {
                        slot: VideoSlot::LocalPreview,
                        width: 4,
                        height: 4,
                        rotation_deg: 0,
                        mirror: false,
                    },
                    VideoColorSpace::Bt601Limited,
                    &[0u8; 23],
                ),
                Err(ProtocolError::InvalidVideoBufferLen {
                    expected: 24,
                    actual: 23
                })
            ));
        }

        #[tokio::test]
        async fn test_i1_on_room_event_and_video_frames_recheck_session_after_lock() {
            let bridge = Arc::new(MockCallBridge::new());
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge, waker, pipeline));
            let mut rx = engine.subscribe_events();

            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join 1");
            let s1 = engine.current_call_session_id();
            assert!(engine.on_room_event(s1, AndroidRoomEvent::Connected));
            assert_eq!(rx.recv().await.expect("ev"), MediaEvent::Connected);

            // 1) TOCTOU on on_room_event: thread passes pre-lock session check, blocks on state
            //    mutex while session advances to s1 + 1, then must drop the stale event.
            let state_guard = engine.hold_state_lock_for_test();
            let engine_ev = engine.clone();
            let ev_handle = std::thread::spawn(move || {
                engine_ev.on_room_event(
                    s1,
                    AndroidRoomEvent::Disconnected {
                        reason: "stale_race".to_string(),
                        is_local_leave: false,
                    },
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            engine.set_call_session_id_for_test(s1 + 1);
            drop(state_guard);

            assert!(
                !ev_handle.join().expect("event thread"),
                "stale on_room_event must be dropped after acquiring state lock"
            );
            assert_eq!(
                engine.inspect_call_state_for_test().0,
                RoomConnectionState::Connected
            );
            assert!(rx.try_recv().is_err());

            // 2) TOCTOU on on_video_frame_yuv and on_video_frame_rgba.
            let s2 = engine.current_call_session_id();
            let slots_guard = engine.hold_video_slots_lock_for_test();
            let engine_yuv = engine.clone();
            let yuv_handle = std::thread::spawn(move || {
                let yuv = vec![128u8; 24];
                engine_yuv.on_video_frame_yuv(
                    s2,
                    VideoFrameMeta {
                        slot: VideoSlot::LocalPreview,
                        width: 4,
                        height: 4,
                        rotation_deg: 0,
                        mirror: true,
                    },
                    VideoColorSpace::Bt601Limited,
                    &yuv,
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            engine.set_call_session_id_for_test(s2 + 1);
            drop(slots_guard);

            assert!(
                !yuv_handle.join().expect("yuv thread").expect("valid yuv"),
                "stale YUV frame must be dropped after acquiring video_slots lock"
            );

            let s3 = engine.current_call_session_id();
            let slots_guard = engine.hold_video_slots_lock_for_test();
            let engine_rgba = engine.clone();
            let rgba_handle = std::thread::spawn(move || {
                let rgba = vec![255u8; 64];
                engine_rgba.on_video_frame_rgba(
                    s3,
                    VideoFrameMeta {
                        slot: VideoSlot::LocalPreview,
                        width: 4,
                        height: 4,
                        rotation_deg: 0,
                        mirror: false,
                    },
                    &rgba,
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            engine.set_call_session_id_for_test(s3 + 1);
            drop(slots_guard);

            assert!(
                !rgba_handle
                    .join()
                    .expect("rgba thread")
                    .expect("valid rgba"),
                "stale RGBA frame must be dropped after acquiring video_slots lock"
            );

            let mut sink = CollectingSink { frames: Vec::new() };
            engine.poll_video_frames(&mut sink);
            assert!(sink.frames.is_empty());
        }

        #[tokio::test]
        async fn test_i2_set_camera_enabled_and_join_room_session_isolation() {
            struct RaceBridge {
                engine: Mutex<Option<Arc<AndroidMediaEngine>>>,
                fail_join_and_advance: Mutex<bool>,
                fail_switch_and_leave: Mutex<bool>,
            }

            impl CallMediaBridge for RaceBridge {
                fn join_room(&self, cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
                    if *self.fail_join_and_advance.lock().expect("lock") {
                        if let Some(engine) = self.engine.lock().expect("lock").as_ref() {
                            engine.set_call_session_id_for_test(cmd.call_session_id + 10);
                        }
                        return Err(MediaEngineError::OperationFailed(
                            "old join failed".to_string(),
                        ));
                    }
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

                fn set_camera_enabled(
                    &self,
                    _call_session_id: u64,
                    _enabled: bool,
                    _device_id: &str,
                ) -> Result<(), MediaEngineError> {
                    Ok(())
                }

                fn switch_camera(
                    &self,
                    _call_session_id: u64,
                    _device_id: &str,
                ) -> Result<(), MediaEngineError> {
                    if *self.fail_switch_and_leave.lock().expect("lock") {
                        if let Some(engine) = self.engine.lock().expect("lock").as_ref() {
                            engine.set_call_session_id_for_test(0);
                            engine.set_camera_state_for_test(false, CAMERA_FRONT_ID);
                        }
                        return Err(MediaEngineError::OperationFailed(
                            "stale switch rejected".to_string(),
                        ));
                    }
                    Ok(())
                }

                fn set_audio_output(
                    &self,
                    _device_id: Option<&str>,
                ) -> Result<(), MediaEngineError> {
                    Ok(())
                }

                fn set_playout_volumes(
                    &self,
                    _call_session_id: u64,
                    _volumes: &PlayoutVolumes,
                ) -> Result<(), MediaEngineError> {
                    Ok(())
                }

                fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
                    Ok(Vec::new())
                }
            }

            let bridge = Arc::new(RaceBridge {
                engine: Mutex::new(None),
                fail_join_and_advance: Mutex::new(false),
                fail_switch_and_leave: Mutex::new(false),
            });
            let waker = Arc::new(CountingUiWaker::new());
            let pipeline = Arc::new(AudioPipelineState::new());
            let engine = Arc::new(AndroidMediaEngine::new(bridge.clone(), waker, pipeline));
            *bridge.engine.lock().expect("lock") = Some(engine.clone());

            // 1) join_room clears video_slots from a previous session.
            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join 1");
            let s1 = engine.current_call_session_id();
            assert!(
                engine
                    .on_video_frame_yuv(
                        s1,
                        VideoFrameMeta {
                            slot: VideoSlot::LocalPreview,
                            width: 4,
                            height: 4,
                            rotation_deg: 0,
                            mirror: true,
                        },
                        VideoColorSpace::Bt601Limited,
                        &[100u8; 24],
                    )
                    .expect("yuv")
            );
            engine
                .join_room(sample_join_params(true))
                .await
                .expect("join 2");
            let mut sink = CollectingSink { frames: Vec::new() };
            engine.poll_video_frames(&mut sink);
            assert!(
                sink.frames.is_empty(),
                "new join_room must clear stale video_slots"
            );

            // 2) Rejected set_camera_enabled from old session must not roll back new/left state.
            *bridge.fail_switch_and_leave.lock().expect("lock") = true;
            assert!(
                engine
                    .set_camera_enabled(true, Some(CAMERA_BACK_ID.to_string()))
                    .is_err()
            );
            assert!(
                !engine.inspect_call_state_for_test().1,
                "stale camera rollback must not re-enable camera after session changed"
            );
            *bridge.fail_switch_and_leave.lock().expect("lock") = false;

            // 3) Failed join_room must use CAS and not overwrite a newer call_session_id.
            *bridge.fail_join_and_advance.lock().expect("lock") = true;
            assert!(engine.join_room(sample_join_params(false)).await.is_err());
            assert!(
                engine.current_call_session_id() > s1 + 1,
                "failed old join_room must not overwrite newer call_session_id with 0"
            );
        }

        static FE_TEST_LOCK: Mutex<()> = Mutex::new(());

        #[test]
        fn test_i3_audio_pipeline_prepare_off_rt_and_scaled_slow_frame_budget() {
            let _fe_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let pipeline = AudioPipelineState::new();
            pipeline.set_ai_noise_suppression(true);

            // 1) If FE_SLOT.prepare() fails on set_active_session, desired_webrtc_ns must be true.
            pipeline.set_simulated_fe_prepare_result(Some(false));
            pipeline.set_active_session(10);
            assert!(
                pipeline.desired_webrtc_ns(),
                "failed FE prepare in set_active_session must enable desired_webrtc_ns fallback"
            );
            pipeline.set_simulated_fe_prepare_result(None);

            // 2) 20 ms (960 samples = 3 * 320) buffer taking 18 ms (< 3 * 8 ms = 24 ms) must NOT
            //    falsely trip WebRTC NS fallback; 25 ms (> 24 ms) * 5 frames MUST trip it.
            pipeline.set_active_session(11);
            if rudis_denoise::fast_enhancer_available() {
                assert!(!pipeline.desired_webrtc_ns());
                pipeline.set_simulated_fe_duration(Some(std::time::Duration::from_millis(18)));
                for _ in 0..5 {
                    let mut frame = vec![3000_i16; 960];
                    let _ = pipeline.process_frame_i16(11, &mut frame, 960, 48_000, 1, 1);
                }
                assert!(
                    !pipeline.desired_webrtc_ns(),
                    "960-sample buffer at 18ms must stay within scaled 24ms budget"
                );

                pipeline.set_simulated_fe_duration(Some(std::time::Duration::from_millis(25)));
                for _ in 0..5 {
                    let mut frame = vec![3000_i16; 960];
                    let _ = pipeline.process_frame_i16(11, &mut frame, 960, 48_000, 1, 1);
                }
                assert!(
                    pipeline.desired_webrtc_ns(),
                    "960-sample buffer at 25ms for 5 frames must trip fallback"
                );
                pipeline.set_simulated_fe_duration(None);
            }
        }

        #[test]
        fn test_audio_pipeline_non_blocking_try_lock_16khz_skip_and_5_slow_frames_fallback() {
            let _fe_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let pipeline = AudioPipelineState::new();
            pipeline.set_active_session(1);
            pipeline.set_ai_noise_suppression(true);
            pipeline.set_voice_mode(rudis_core::VoiceMode::Vad {
                threshold_db: -60.0,
            });

            let mut pcm_48k = vec![4000_i16; 480];
            let _ = pipeline.process_frame_i16(1, &mut pcm_48k, 480, 48_000, 1, 1);

            let mut pcm_busy = vec![2500_i16; 480];
            let expected_busy = pcm_busy.clone();
            {
                let _guard = pipeline.lock_for_contention_test();
                let level = pipeline.process_frame_i16(1, &mut pcm_busy, 480, 48_000, 1, 1);
                assert!(level.is_none());
                assert_eq!(pcm_busy, expected_busy);
            }

            let mut pcm_16k = vec![6000_i16; 160];
            let _ = pipeline.process_frame_i16(1, &mut pcm_16k, 160, 16_000, 1, 1);
            assert!(pipeline.desired_webrtc_ns());

            pipeline.set_mic_muted(true);
            let mut pcm_16k_muted = vec![6000_i16; 160];
            let _ = pipeline.process_frame_i16(1, &mut pcm_16k_muted, 160, 16_000, 1, 1);
            assert!(pcm_16k_muted.iter().all(|&s| s == 0));
            pipeline.set_mic_muted(false);

            pipeline.set_active_session(2);
            pipeline.set_simulated_fe_duration(Some(std::time::Duration::from_millis(17)));
            for _ in 0..5 {
                let mut frame = vec![3000_i16; 480];
                let _ = pipeline.process_frame_i16(2, &mut frame, 480, 48_000, 1, 1);
            }
            assert!(pipeline.desired_webrtc_ns());
            pipeline.set_simulated_fe_duration(None);
        }
    }
}
