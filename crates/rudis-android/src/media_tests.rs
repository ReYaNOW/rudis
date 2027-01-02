use std::sync::mpsc;

use super::*;

impl AudioPipelineState {
    pub(crate) fn set_simulated_fe_duration(&self, duration: Option<Duration>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .simulated_fe_duration = duration;
    }

    pub(crate) fn set_simulated_fe_prepare_result(&self, result: Option<bool>) {
        let code = result.map_or(-1, i8::from);
        self.simulated_fe_prepare_result
            .store(code, Ordering::Release);
    }

    pub(crate) fn lock_for_contention_test(&self) -> impl Drop + '_ {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn fe_calls_for_test(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .noise_suppressor
            .fe_calls()
    }
}

impl AndroidMediaEngine {
    pub(crate) fn hold_state_lock_for_test(&self) -> impl Drop + '_ {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn hold_video_slots_lock_for_test(&self) -> impl Drop + '_ {
        self.video_slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn set_call_session_id_for_test(&self, sid: u64) {
        self.call_session_id.store(sid, Ordering::Release);
    }

    pub(crate) fn inspect_call_state_for_test(&self) -> (RoomConnectionState, bool) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.room_state, st.camera_enabled)
    }

    pub(crate) fn set_camera_state_for_test(&self, enabled: bool, camera: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.camera_enabled = enabled;
        st.selected_camera = camera.to_string();
    }
}

struct BlockingRefreshBridge {
    entered_tx: Mutex<Option<mpsc::Sender<()>>>,
    release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    post_calls: AtomicU64,
}

impl CallMediaBridge for BlockingRefreshBridge {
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
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release_rx.lock().unwrap().take() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        Ok(())
    }
    fn leave_room(&self, _call_session_id: u64) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_camera_enabled(&self, _: u64, _: bool, _: &str) -> Result<(), MediaEngineError> {
        self.post_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn switch_camera(&self, _: u64, _: &str) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_audio_output(&self, _: Option<&str>) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_playout_volumes(&self, _: u64, _: &PlayoutVolumes) -> Result<(), MediaEngineError> {
        self.post_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct RecordingMuteBridge {
    mic_muted_calls: Mutex<Vec<(u64, bool)>>,
}

impl CallMediaBridge for RecordingMuteBridge {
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
    fn set_mic_muted(&self, call_session_id: u64, muted: bool) -> Result<(), MediaEngineError> {
        self.mic_muted_calls
            .lock()
            .unwrap()
            .push((call_session_id, muted));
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

#[test]
fn refresh_token_does_not_block_current_thread_runtime() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let bridge = Arc::new(BlockingRefreshBridge {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        post_calls: AtomicU64::new(0),
    });
    let engine = Arc::new(AndroidMediaEngine::new(
        bridge.clone(),
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    ));
    engine.set_leave_ack_timeout(Duration::from_millis(10));

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::nil(),
                with_video: true,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .unwrap();
        let sid = engine.current_call_session_id();
        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::Disconnected {
                reason: "network".into(),
                is_local_leave: false,
            },
        ));

        let eng_refresh = Arc::clone(&engine);
        let refresh_task =
            tokio::spawn(async move { eng_refresh.refresh_token("tok-2".into()).await });

        let entered = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if entered_rx.try_recv().is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(entered.is_ok(), "bridge.refresh_token never started");

        let leave_res = tokio::time::timeout(Duration::from_secs(1), engine.leave_room()).await;
        assert!(leave_res.is_ok(), "leave_room blocked by refresh_token");
        assert!(leave_res.unwrap().is_ok());

        let _ = release_tx.send(());
        assert!(refresh_task.await.unwrap().is_ok());
        assert_eq!(bridge.post_calls.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn set_mic_muted_and_deafened_forward_effective_mute_to_bridge() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(RecordingMuteBridge::default());
    let engine = AndroidMediaEngine::new(
        bridge.clone(),
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    );

    // Outside a call, mute/deafen changes update state without calling the bridge.
    engine.set_mic_muted(true).unwrap();
    engine.set_deafened(true).unwrap();
    engine.set_deafened(false).unwrap();
    engine.set_mic_muted(false).unwrap();
    assert!(bridge.mic_muted_calls.lock().unwrap().is_empty());

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::nil(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .unwrap();
    });
    let sid = engine.current_call_session_id();
    assert_ne!(sid, 0);

    engine.set_mic_muted(true).unwrap();
    engine.set_mic_muted(false).unwrap();
    engine.set_deafened(true).unwrap();
    engine.set_deafened(false).unwrap();
    engine.set_mic_muted(true).unwrap();
    engine.set_deafened(true).unwrap();
    engine.set_deafened(false).unwrap();

    assert_eq!(
        *bridge.mic_muted_calls.lock().unwrap(),
        vec![
            (sid, true),
            (sid, false),
            (sid, true),
            (sid, false),
            (sid, true),
            (sid, true),
            (sid, true),
        ]
    );
}

#[test]
fn on_camera_failed_resets_camera_state_and_rejects_stale_session() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(RecordingMuteBridge::default());
    let engine = AndroidMediaEngine::new(
        bridge,
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    );

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::nil(),
                with_video: true,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .unwrap();
    });
    let sid = engine.current_call_session_id();
    assert!(engine.inspect_call_state_for_test().1);

    let rgba = vec![0u8; 4 * 4 * 4];
    assert!(
        engine
            .on_video_frame_rgba(
                sid,
                VideoFrameMeta {
                    slot: VideoSlot::LocalPreview,
                    width: 4,
                    height: 4,
                    rotation_deg: 0,
                    mirror: true,
                },
                &rgba,
            )
            .unwrap()
    );

    // Stale or zero session IDs must not roll back the active call camera.
    assert!(!engine.on_camera_failed(0));
    assert!(!engine.on_camera_failed(sid + 1));
    assert!(engine.inspect_call_state_for_test().1);

    // Matching active session resets camera_enabled and clears LocalPreview slot.
    assert!(engine.on_camera_failed(sid));
    assert!(!engine.inspect_call_state_for_test().1);

    struct CountingSink(usize);
    impl FrameSink for CountingSink {
        fn on_frame(&mut self, _frame: &UiVideoFrame) {
            self.0 += 1;
        }
    }
    let mut sink = CountingSink(0);
    engine.poll_video_frames(&mut sink);
    assert_eq!(sink.0, 0);
}

#[test]
fn android_pipeline_uses_silence_bypass_with_preroll() {
    let pipeline = AudioPipelineState::new();
    pipeline.set_ai_noise_suppression(true);
    pipeline.set_active_session(77);

    // 50 hold frames + 3 drain frames of -65 dBFS silence enter BypassedSilence.
    for _ in 0..53 {
        let mut quiet = [18_i16; 480];
        let _ = pipeline.process_frame_i16(77, &mut quiet, 480, 48_000, 1, 1);
    }

    // Next 20 silent frames must bypass FastEnhancer-M completely (0 FE calls).
    let calls_before_bypass = pipeline.fe_calls_for_test();
    for _ in 0..20 {
        let mut quiet = [18_i16; 480];
        let _ = pipeline.process_frame_i16(77, &mut quiet, 480, 48_000, 1, 1);
        assert!(quiet.iter().all(|&s| s == 0));
    }
    assert_eq!(
        pipeline.fe_calls_for_test(),
        calls_before_bypass,
        "Android 48 kHz single-band silence after drain must bypass FE"
    );

    // Speech onset wakes with 2 pre-roll frames + 1 current frame = +3 FE calls.
    let two_pi_f = 2.0 * std::f64::consts::PI * 300.0 / 48_000.0;
    let mut speech = [0_i16; 480];
    for (i, s) in speech.iter_mut().enumerate() {
        *s = ((i as f64 * two_pi_f).sin() * 8000.0) as i16;
    }
    let _ = pipeline.process_frame_i16(77, &mut speech, 480, 48_000, 1, 1);
    assert_eq!(
        pipeline.fe_calls_for_test(),
        calls_before_bypass + 3,
        "Android speech onset must warm STFT with 20 ms (2-frame) pre-roll"
    );

    // Negative cases: sample_rate != 48_000 or bands != 1 must skip FastEnhancer-M.
    let calls_before_non48k = pipeline.fe_calls_for_test();
    let mut frame_16k = [4000_i16; 160];
    let _ = pipeline.process_frame_i16(77, &mut frame_16k, 160, 16_000, 1, 1);
    assert_eq!(pipeline.fe_calls_for_test(), calls_before_non48k);
    assert!(pipeline.desired_webrtc_ns());

    let mut frame_2bands = [4000_i16; 960];
    let _ = pipeline.process_frame_i16(77, &mut frame_2bands, 480, 48_000, 1, 2);
    assert_eq!(pipeline.fe_calls_for_test(), calls_before_non48k);
    assert!(pipeline.desired_webrtc_ns());
}
