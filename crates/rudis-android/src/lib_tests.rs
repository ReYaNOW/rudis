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

    let media = Arc::new(AndroidMediaEngine::new(
        Arc::new(NoopCallBridge),
        Arc::new(CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    ));
    let handle =
        spawn_snapshot_observer(snap_rx, shut_rx, shell.clone(), Arc::clone(&epoch), media)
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

    /// Serializes all tests touching the process-global `rudis_denoise::FE_SLOT` (both direct
    /// `AudioPipelineState` tests and `AndroidMediaEngine::{join_room,leave_room}` tests).
    static FE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
            effective_mode: rudis_proto::EffectiveNetworkMode::Normal,
            probe_pending: false,
        }
    }

    #[tokio::test]
    async fn test_media_engine_drops_stale_call_session_id_across_join_leave_join() {
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
    async fn test_media_engine_ignores_non_uuid_participant_identity_and_uses_canonical_devices() {
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
        let _fe_guard = FE_TEST_LOCK.lock().await;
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
        let _fe_guard = FE_TEST_LOCK.lock().await;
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

    #[test]
    fn test_i3_audio_pipeline_prepare_off_rt_and_scaled_slow_frame_budget() {
        let _fe_guard = FE_TEST_LOCK.blocking_lock();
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
        let _fe_guard = FE_TEST_LOCK.blocking_lock();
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

    #[test]
    fn test_picker_shell_effects_serialize_chat_id_and_max_attachment_bytes() {
        use rudis_core::AppStateSnapshot;
        use rudis_proto::ServerInfoDto;
        use rudis_ui::mobile::{MobileOutput, ShellEffect};

        use crate::protocol::{ActivityEvent, parse_activity_event};
        use crate::ui_session::serialize_frame_output;

        let chat_id = Uuid::new_v4();
        let max_bytes: i64 = 25 * 1024 * 1024;
        let snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            server_info: Some(ServerInfoDto {
                server_name: "Test".to_string(),
                require_invite_code: false,
                allow_guest_join: false,
                max_attachment_bytes: max_bytes,
                proto_version: 1,
            }),
            ..AppStateSnapshot::default()
        };

        let output = MobileOutput {
            shell_effects: vec![
                ShellEffect::OpenPhotoPicker,
                ShellEffect::OpenFilePicker,
                ShellEffect::OpenAvatarPicker,
            ],
            ..MobileOutput::default()
        };

        let bytes =
            serialize_frame_output(&output, Some(&snapshot), None, None, false, false, true);
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("valid frame json");
        let effects = parsed["shell_effects"]
            .as_array()
            .expect("shell_effects array");
        assert_eq!(effects.len(), 3);

        for (idx, expected_type) in [(0, "open_photo_picker"), (1, "open_file_picker")] {
            assert_eq!(effects[idx]["type"].as_str(), Some(expected_type));
            assert_eq!(
                effects[idx]["chat_id"].as_str(),
                Some(chat_id.to_string().as_str()),
                "{expected_type} must include active chat_id"
            );
            assert_eq!(
                effects[idx]["max_attachment_bytes"].as_u64(),
                Some(max_bytes as u64),
                "{expected_type} must include server_info.max_attachment_bytes"
            );
        }

        // OpenAvatarPicker keeps Kotlin's 16 MiB avatar default and carries no chat_id.
        assert_eq!(effects[2]["type"].as_str(), Some("open_avatar_picker"));
        assert!(effects[2].get("chat_id").is_none());
        assert!(effects[2].get("max_attachment_bytes").is_none());

        // Round-trip: chat_id emitted to Kotlin parses cleanly in upload_picked_file.
        let emitted_chat_id = effects[0]["chat_id"].as_str().expect("emitted chat_id");
        let upload_json = serde_json::json!({
            "type": "upload_picked_file",
            "session_epoch": 1,
            "chat_id": emitted_chat_id,
            "path": "/data/user/0/dev.rudis.app/cache/uploads/photo.jpg",
            "filename": "photo.jpg",
            "mime_type": "image/jpeg",
            "mode": "image",
        })
        .to_string();
        let event =
            parse_activity_event(upload_json.as_bytes()).expect("upload_picked_file must parse");
        assert!(matches!(
            event,
            ActivityEvent::UploadPickedFile {
                chat_id: parsed_chat_id,
                ..
            } if parsed_chat_id == chat_id
        ));

        // Active screen chat_id overrides snapshot.selected_chat_id; missing/non-positive limit omits field.
        let screen_chat_id = Uuid::new_v4();
        let empty_snap = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            server_info: Some(ServerInfoDto {
                server_name: "Test".to_string(),
                require_invite_code: false,
                allow_guest_join: false,
                max_attachment_bytes: 0,
                proto_version: 1,
            }),
            ..AppStateSnapshot::default()
        };
        let bytes2 = serialize_frame_output(
            &output,
            Some(&empty_snap),
            Some(screen_chat_id),
            None,
            false,
            false,
            true,
        );
        let parsed2: serde_json::Value = serde_json::from_slice(&bytes2).expect("valid frame json");
        let effects2 = parsed2["shell_effects"]
            .as_array()
            .expect("shell_effects array");
        assert_eq!(
            effects2[0]["chat_id"].as_str(),
            Some(screen_chat_id.to_string().as_str())
        );
        assert!(effects2[0].get("max_attachment_bytes").is_none());
    }

    #[test]
    fn test_save_to_downloads_resolves_relative_and_keeps_absolute_path() {
        use std::path::Path;

        use rudis_ui::mobile::{MobileOutput, ShellEffect};

        use crate::ui_session::serialize_frame_output;

        let files_dir = std::env::temp_dir().join(format!("rudis-downloads-{}", Uuid::new_v4()));
        let storage = crate::AndroidStateStorage::new(files_dir.clone());
        let rel_path = "attachments/sample-123.bin";
        let expected_resolved = files_dir.join("attachments").join("sample-123.bin");
        let abs_path = files_dir
            .join("external")
            .join("already-abs.pdf")
            .to_string_lossy()
            .into_owned();

        let output = MobileOutput {
            shell_effects: vec![
                ShellEffect::SaveToDownloads {
                    local_path: rel_path.to_string(),
                    filename: "photo.jpg".to_string(),
                    mime: "image/jpeg".to_string(),
                },
                ShellEffect::SaveToDownloads {
                    local_path: abs_path.clone(),
                    filename: "doc.pdf".to_string(),
                    mime: "application/pdf".to_string(),
                },
            ],
            ..MobileOutput::default()
        };

        let bytes = serialize_frame_output(&output, None, None, Some(&storage), false, false, true);
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("valid frame json");
        let effects = parsed["shell_effects"]
            .as_array()
            .expect("shell_effects array");
        assert_eq!(effects.len(), 2);

        let resolved_str = effects[0]["local_path"]
            .as_str()
            .expect("resolved local_path");
        assert!(Path::new(resolved_str).is_absolute());
        assert_eq!(resolved_str, expected_resolved.to_string_lossy().as_ref());
        assert_eq!(effects[0]["type"].as_str(), Some("save_to_downloads"));
        assert_eq!(effects[0]["filename"].as_str(), Some("photo.jpg"));
        assert_eq!(effects[0]["mime"].as_str(), Some("image/jpeg"));

        assert_eq!(effects[1]["type"].as_str(), Some("save_to_downloads"));
        assert_eq!(effects[1]["local_path"].as_str(), Some(abs_path.as_str()));
        assert_eq!(effects[1]["filename"].as_str(), Some("doc.pdf"));
        assert_eq!(effects[1]["mime"].as_str(), Some("application/pdf"));
    }
}

#[test]
fn test_host_event_camera_failed_resets_media_camera_state() {
    let files_dir = std::env::temp_dir().join(format!("rudis-cam-fail-{}", Uuid::new_v4()));
    let host = RudisCoreHost::new(
        HostInitConfig {
            files_dir: files_dir.clone(),
            device_label: "Test".to_string(),
            default_server_url: None,
            os_version: "Android 14".to_string(),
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

    host.media().set_call_session_id_for_test(7);
    host.media().set_camera_state_for_test(true, "front");
    assert!(host.media().inspect_call_state_for_test().1);

    // Stale session event is ignored.
    host.handle_host_event(br#"{"type":"camera_failed","call_session_id":6}"#)
        .expect("stale camera_failed parses");
    assert!(host.media().inspect_call_state_for_test().1);

    // Active session event resets camera_enabled to false.
    host.handle_host_event(br#"{"type":"camera_failed","call_session_id":7}"#)
        .expect("active camera_failed parses");
    assert!(!host.media().inspect_call_state_for_test().1);
    drop(host);
    let _ = std::fs::remove_dir_all(&files_dir);
}

#[test]
fn android_protocol_parses_network_changed_with_transport_and_track_published() {
    use crate::protocol::{AndroidRoomEvent, HostEvent, parse_host_event};
    use rudis_core::RemoteTrackKind;
    use rudis_proto::NetworkTransportClass;

    // NetworkChanged with explicit transport.
    assert_eq!(
        parse_host_event(
            br#"{"type":"network_changed","force_reconnect":true,"transport":"cellular"}"#
        ),
        Ok(HostEvent::NetworkChanged {
            force_reconnect: true,
            transport: NetworkTransportClass::Cellular,
        })
    );
    // Backwards-compatible NetworkChanged without transport defaults to Unknown.
    assert_eq!(
        parse_host_event(br#"{"type":"network_changed","force_reconnect":false}"#),
        Ok(HostEvent::NetworkChanged {
            force_reconnect: false,
            transport: NetworkTransportClass::Unknown,
        })
    );

    let peer = Uuid::new_v4();
    let pub_json = format!(
        r#"{{"type":"room_event","call_session_id":3,"event":{{"kind":"remote_track_published","identity":"{peer}","source":"screen_share","track_sid":"TR_1","width":1920,"height":1080,"fps":60}}}}"#
    );
    assert_eq!(
        parse_host_event(pub_json.as_bytes()),
        Ok(HostEvent::RoomEvent {
            call_session_id: 3,
            event: AndroidRoomEvent::RemoteTrackPublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::ScreenShare,
                track_sid: "TR_1".to_string(),
                width: 1920,
                height: 1080,
                fps: 60,
            },
        })
    );

    let unpub_json = format!(
        r#"{{"type":"room_event","call_session_id":3,"event":{{"kind":"remote_track_unpublished","identity":"{peer}","source":"camera","track_sid":"TR_2"}}}}"#
    );
    assert_eq!(
        parse_host_event(unpub_json.as_bytes()),
        Ok(HostEvent::RoomEvent {
            call_session_id: 3,
            event: AndroidRoomEvent::RemoteTrackUnpublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::Camera,
                track_sid: "TR_2".to_string(),
            },
        })
    );

    let disc_json = format!(
        r#"{{"type":"room_event","call_session_id":3,"event":{{"kind":"participant_disconnected","identity":"{peer}"}}}}"#
    );
    assert_eq!(
        parse_host_event(disc_json.as_bytes()),
        Ok(HostEvent::RoomEvent {
            call_session_id: 3,
            event: AndroidRoomEvent::ParticipantDisconnected {
                identity: peer.to_string(),
            },
        })
    );

    let quality_json = br#"{"type":"room_event","call_session_id":3,"event":{"kind":"connection_quality_changed","rtt_ms":45,"jitter_ms":5,"loss_pct":0.5,"transport":"udp","available_incoming_bitrate_kbps":420}}"#;
    assert_eq!(
        parse_host_event(quality_json),
        Ok(HostEvent::RoomEvent {
            call_session_id: 3,
            event: AndroidRoomEvent::ConnectionQualityChanged {
                rtt_ms: 45,
                jitter_ms: 5,
                loss_pct: 0.5,
                transport: "udp".to_string(),
                available_incoming_bitrate_kbps: Some(420),
            },
        })
    );
}

#[test]
fn android_dispatch_host_event_forwards_transport_to_core() {
    use rudis_proto::{EffectiveNetworkMode, NetworkTransportClass};

    #[derive(Default)]
    struct ProfileRecordingBridge {
        profiles: Mutex<Vec<(u64, EffectiveNetworkMode, NetworkTransportClass, bool)>>,
    }
    impl CallMediaBridge for ProfileRecordingBridge {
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
        fn set_network_profile(
            &self,
            call_session_id: u64,
            mode: EffectiveNetworkMode,
            transport: NetworkTransportClass,
            probe_pending: bool,
        ) -> Result<(), MediaEngineError> {
            self.profiles.lock().expect("lock").push((
                call_session_id,
                mode,
                transport,
                probe_pending,
            ));
            Ok(())
        }
    }

    let files_dir = std::env::temp_dir().join(format!("rudis-net-fwd-{}", Uuid::new_v4()));
    let bridge = Arc::new(ProfileRecordingBridge::default());
    let host = RudisCoreHost::new(
        HostInitConfig {
            files_dir: files_dir.clone(),
            device_label: "Test".to_string(),
            default_server_url: None,
            os_version: "Android 15".to_string(),
        },
        HostBridges {
            keystore: Arc::new(NoopKeystore),
            media: bridge.clone(),
            notifications: Arc::new(NoopNotifications),
            shell: Arc::new(RecordingShellBridge::new()),
            waker: Arc::new(CountingUiWaker::new()),
        },
    )
    .expect("host init");

    host.media().set_call_session_id_for_test(9);
    host.handle_host_event(
        br#"{"type":"network_changed","force_reconnect":false,"transport":"cellular"}"#,
    )
    .expect("network_changed parses");

    for _ in 0..50 {
        if !bridge.profiles.lock().expect("lock").is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let recorded = bridge.profiles.lock().expect("lock").clone();
    assert!(
        recorded.iter().any(
            |(sid, _, transport, _)| *sid == 9 && *transport == NetworkTransportClass::Cellular
        ),
        "expected NetworkTransportClass::Cellular forwarded to CoreRuntime -> set_network_profile, got: {recorded:?}"
    );

    drop(host);
    let _ = std::fs::remove_dir_all(&files_dir);
}
