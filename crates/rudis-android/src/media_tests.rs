use std::sync::mpsc;

use super::*;
use crate::protocol::AndroidRoomEvent;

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

#[derive(Default)]
struct RecordingLowBwBridge {
    join_cmds: Mutex<Vec<JoinRoomCommand>>,
    network_profiles: Mutex<
        Vec<(
            u64,
            rudis_proto::EffectiveNetworkMode,
            rudis_proto::NetworkTransportClass,
            bool,
        )>,
    >,
    track_subs: Mutex<Vec<TrackSubRecord>>,
    published_data: Mutex<Vec<PublishedDataRecord>>,
}

type TrackSubRecord = (
    u64,
    Uuid,
    String,
    bool,
    Option<rudis_core::RemoteVideoQuality>,
    bool,
);
type PublishedDataRecord = (u64, String, Vec<u8>, bool, Vec<Uuid>);

impl CallMediaBridge for RecordingLowBwBridge {
    fn join_room(&self, cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
        self.join_cmds.lock().unwrap().push(cmd);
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
        mode: rudis_proto::EffectiveNetworkMode,
        transport: rudis_proto::NetworkTransportClass,
        probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        self.network_profiles.lock().unwrap().push((
            call_session_id,
            mode,
            transport,
            probe_pending,
        ));
        Ok(())
    }
    fn set_remote_track_subscription(
        &self,
        call_session_id: u64,
        user_id: Uuid,
        track_sid: &str,
        subscribed: bool,
        quality: Option<rudis_core::RemoteVideoQuality>,
        disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        self.track_subs.lock().unwrap().push((
            call_session_id,
            user_id,
            track_sid.to_string(),
            subscribed,
            quality,
            disable_fec,
        ));
        Ok(())
    }
    fn publish_data(
        &self,
        call_session_id: u64,
        topic: &str,
        payload: &[u8],
        reliable: bool,
        destination_identities: &[Uuid],
    ) -> Result<(), MediaEngineError> {
        self.published_data.lock().unwrap().push((
            call_session_id,
            topic.to_string(),
            payload.to_vec(),
            reliable,
            destination_identities.to_vec(),
        ));
        Ok(())
    }
}

fn make_zstd_tile_batch(
    stream_epoch: u32,
    frame_w: u16,
    frame_h: u16,
    tile_idx: u16,
    tile_ver: u16,
    rgb_fill: [u8; 3],
) -> Vec<u8> {
    use rudis_media::tile_codec::{
        TILE_SIZE, TileBatch, TileEncoder, TileEntry, TileSubscriberParams,
    };

    let mut enc = TileEncoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();
    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 160,
            max_h: 96,
            budget_kbps: 120,
        },
        t0,
    );
    let mut rgba = Vec::with_capacity(160 * 96 * 4);
    for _ in 0..(160 * 96) {
        rgba.extend_from_slice(&[rgb_fill[0], rgb_fill[1], rgb_fill[2], 0xFF]);
    }
    enc.push_frame_rgba(&rgba, 160, 96, t0);
    let pkts = enc.poll_outgoing_packets(false, t0 + Duration::from_secs(1));
    assert!(!pkts.is_empty(), "TileEncoder must emit at least one batch");
    let decoded = TileBatch::decode(&pkts[0].1).expect("decode generated batch");
    let sample = &decoded.entries[0];

    let batch = TileBatch {
        stream_epoch,
        frame_w,
        frame_h,
        tile_size: TILE_SIZE as u8,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx,
            tile_ver,
            codec: sample.codec,
            scale: 1,
            payload: sample.payload.clone(),
        }],
    };
    batch.encode().expect("encode tile batch")
}

#[test]
fn android_media_engine_decodes_screen_tile_directly_into_remote_screen_rgba_slot() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(RecordingLowBwBridge::default());
    let engine = AndroidMediaEngine::new(
        bridge.clone(),
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    );
    let sharer_id = Uuid::new_v4();

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Survival,
                probe_pending: true,
            })
            .await
            .unwrap();
    });
    let sid = engine.current_call_session_id();

    let joins = bridge.join_cmds.lock().unwrap();
    assert_eq!(joins.len(), 1);
    assert_eq!(
        joins[0].effective_mode,
        rudis_proto::EffectiveNetworkMode::Survival
    );
    assert!(joins[0].probe_pending);
    drop(joins);

    engine
        .set_tile_screen_subscription(Some(rudis_core::TileScreenSubscription {
            sharer_id,
            max_w: 64,
            max_h: 64,
            budget_kbps: 45,
        }))
        .unwrap();

    let batch_bytes = make_zstd_tile_batch(1, 64, 64, 0, 1, [0x11, 0x22, 0x33]);
    let now = Instant::now();
    assert!(engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch_bytes,
        now,
    ));

    struct CaptureSink(Vec<UiVideoFrame>);
    impl FrameSink for CaptureSink {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.0.push(frame.clone());
        }
    }
    let mut sink = CaptureSink(Vec::new());
    engine.poll_video_frames(&mut sink);
    let screen_frame = sink
        .0
        .iter()
        .find(|f| f.slot == VideoSlot::RemoteScreen(sharer_id))
        .expect("decoded tile must populate VideoSlot::RemoteScreen");
    assert_eq!(screen_frame.width, 64);
    assert_eq!(screen_frame.height, 64);
    assert!(screen_frame.yuv_i420.is_none());
    assert_eq!(screen_frame.premul_rgba.len(), 64 * 64 * 4);
    assert_eq!(&screen_frame.premul_rgba[0..4], &[0x11, 0x22, 0x33, 0xFF]);
}

#[test]
fn android_media_engine_drops_invalid_uuid_topic_and_oversized_data_packets() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(RecordingLowBwBridge::default());
    let engine = AndroidMediaEngine::new(
        bridge.clone(),
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    );
    let mut rx = engine.subscribe_events();
    let sharer_id = Uuid::new_v4();
    let other_id = Uuid::new_v4();

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Survival,
                probe_pending: false,
            })
            .await
            .unwrap();
    });
    let sid = engine.current_call_session_id();
    engine
        .set_tile_screen_subscription(Some(rudis_core::TileScreenSubscription {
            sharer_id,
            max_w: 64,
            max_h: 64,
            budget_kbps: 45,
        }))
        .unwrap();

    let now = Instant::now();
    // Invalid UUID.
    assert!(!engine.on_room_data_received_at(
        sid,
        "not-a-uuid",
        rudis_proto::LOWBW_DATA_TOPIC,
        br#"{"type":"peer_mode_announce","mode":"survival","max_video_kbps":48}"#,
        now,
    ));
    // Unknown topic.
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        "rudis.unknown.v1",
        b"hello",
        now,
    ));
    // Oversized lowbw packet (> 2048 B).
    let huge_lowbw = vec![b'a'; 2049];
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::LOWBW_DATA_TOPIC,
        &huge_lowbw,
        now,
    ));
    // Oversized screen_tile packet (> 1400 B).
    let huge_tile = vec![0u8; 1401];
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &huge_tile,
        now,
    ));
    // Wrong sharer (sender_id != active_sharer_id) for screen_tile.
    let valid_tile = make_zstd_tile_batch(1, 64, 64, 0, 1, [0xAA, 0xBB, 0xCC]);
    assert!(!engine.on_room_data_received_at(
        sid,
        &other_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &valid_tile,
        now,
    ));
    // Out-of-bounds tile_idx (for 64x64: cols=2, rows=2 => valid 0..4, idx 4 is OOB).
    let mut oob_tile = valid_tile.clone();
    // tile_idx is at bytes 14..16 in TileBatch wire format.
    oob_tile[14] = 0;
    oob_tile[15] = 4;
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &oob_tile,
        now,
    ));
    // Invalid stream_epoch = 0.
    let mut zero_epoch = valid_tile.clone();
    zero_epoch[3..7].copy_from_slice(&0u32.to_be_bytes());
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &zero_epoch,
        now,
    ));

    // No events or frames should have been emitted.
    assert!(rx.try_recv().is_err());
    struct CountingSink(usize);
    impl FrameSink for CountingSink {
        fn on_frame(&mut self, _frame: &UiVideoFrame) {
            self.0 += 1;
        }
    }
    let mut sink = CountingSink(0);
    engine.poll_video_frames(&mut sink);
    assert_eq!(sink.0, 0);

    // Rate-limit: 10 pkt/s for rudis.lowbw.v1 (11th within 1s dropped, next second accepted).
    let payload = br#"{"type":"peer_mode_announce","mode":"survival","max_video_kbps":48}"#;
    for _ in 0..10 {
        assert!(engine.on_room_data_received_at(
            sid,
            &other_id.to_string(),
            rudis_proto::LOWBW_DATA_TOPIC,
            payload,
            now,
        ));
    }
    assert!(!engine.on_room_data_received_at(
        sid,
        &other_id.to_string(),
        rudis_proto::LOWBW_DATA_TOPIC,
        payload,
        now + Duration::from_millis(500),
    ));
    assert!(engine.on_room_data_received_at(
        sid,
        &other_id.to_string(),
        rudis_proto::LOWBW_DATA_TOPIC,
        payload,
        now + Duration::from_secs(1),
    ));

    // Rate-limit: 60 pkt/s for rudis.screen_tile.v1 (61st within 1s dropped).
    let tile_t0 = now + Duration::from_secs(2);
    for i in 1..=60u16 {
        let pkt = make_zstd_tile_batch(1, 64, 64, 0, i, [i as u8, 0, 0]);
        assert!(engine.on_room_data_received_at(
            sid,
            &sharer_id.to_string(),
            rudis_proto::SCREEN_TILE_DATA_TOPIC,
            &pkt,
            tile_t0,
        ));
    }
    let pkt_61 = make_zstd_tile_batch(1, 64, 64, 0, 61, [61, 0, 0]);
    assert!(!engine.on_room_data_received_at(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &pkt_61,
        tile_t0 + Duration::from_millis(100),
    ));
}

#[test]
fn android_media_engine_forwards_lowbw_json_to_core_and_emits_tile_ack_keepalive() {
    use rudis_media::tile_codec::TileAck;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(RecordingLowBwBridge::default());
    let engine = AndroidMediaEngine::new(
        bridge.clone(),
        Arc::new(rudis_core::CountingUiWaker::new()),
        Arc::new(AudioPipelineState::new()),
    );
    let mut rx = engine.subscribe_events();
    let peer_id = Uuid::new_v4();

    rt.block_on(async {
        engine
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-1".into(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Survival,
                probe_pending: false,
            })
            .await
            .unwrap();
    });
    let sid = engine.current_call_session_id();
    let t0 = Instant::now();

    // 1) Forward rudis.lowbw.v1 JSON to rudis-core via MediaEvent::RoomDataReceived.
    let json_payload = br#"{"type":"peer_mode_announce","mode":"survival","max_video_kbps":48}"#;
    assert!(engine.on_room_data_received_at(
        sid,
        &peer_id.to_string(),
        rudis_proto::LOWBW_DATA_TOPIC,
        json_payload,
        t0,
    ));
    let ev = rx.try_recv().expect("expected RoomDataReceived event");
    assert_eq!(
        ev,
        MediaEvent::RoomDataReceived {
            sender_id: peer_id,
            topic: rudis_proto::LOWBW_DATA_TOPIC.to_string(),
            payload: json_payload.to_vec(),
        }
    );

    // 2) TileAck on decoded tile + 3s keepalive TileAck on still screen.
    engine
        .set_tile_screen_subscription(Some(rudis_core::TileScreenSubscription {
            sharer_id: peer_id,
            max_w: 64,
            max_h: 64,
            budget_kbps: 45,
        }))
        .unwrap();
    let batch_bytes = make_zstd_tile_batch(2, 64, 64, 1, 7, [0x10, 0x20, 0x30]);
    assert!(engine.on_room_data_received_at(
        sid,
        &peer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch_bytes,
        t0,
    ));

    // Initial ACK should be emitted via CallMediaBridge::publish_data.
    {
        let sent = bridge.published_data.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, sid);
        assert_eq!(sent[0].1, rudis_proto::SCREEN_TILE_DATA_TOPIC);
        assert!(!sent[0].3, "TileAck must be sent lossy (reliable=false)");
        assert_eq!(sent[0].4, vec![peer_id]);
        let ack = TileAck::decode(&sent[0].2).expect("valid TileAck");
        assert_eq!(ack.stream_epoch, 2);
        assert_eq!(ack.entries.len(), 1);
        assert_eq!(ack.entries[0].tile_idx, 1);
        assert_eq!(ack.entries[0].tile_ver, 7);
    }

    // Before 3s elapses, no keepalive should fire.
    assert!(!engine.poll_tile_ack_keepalive_at(t0 + Duration::from_secs(2)));
    assert_eq!(bridge.published_data.lock().unwrap().len(), 1);

    // At 3s on still screen, keepalive TileAck (ack_count == 0) must fire.
    assert!(engine.poll_tile_ack_keepalive_at(t0 + Duration::from_secs(3)));
    {
        let sent = bridge.published_data.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let keepalive = TileAck::decode(&sent[1].2).expect("valid keepalive TileAck");
        assert_eq!(keepalive.stream_epoch, 2);
        assert!(keepalive.entries.is_empty());
    }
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

#[test]
fn android_tile_ack_background_timer_flushes_without_stats_and_stops_on_unsubscribe_or_leave() {
    use rudis_core::{MediaEngine as _, SecretStoreError};
    use rudis_media::tile_codec::TileAck;

    struct NoopKeystore;
    impl crate::storage::KeystoreBridge for NoopKeystore {
        fn save_secret(&self, _: &str, _: &[u8]) -> Result<(), SecretStoreError> {
            Ok(())
        }
        fn load_secret(&self, _: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
            Ok(None)
        }
        fn delete_secret(&self, _: &str) -> Result<(), SecretStoreError> {
            Ok(())
        }
    }

    struct NoopNotifications;
    impl crate::NotificationBridge for NoopNotifications {
        fn notify_message(&self, _: Uuid, _: &str, _: &str) {}
        fn start_ringtone(&self, _: Uuid, _: &str) {}
        fn stop_ringtone(&self) {}
        fn play_message_sound(&self) {}
        fn set_unread_badge(&self, _: u32) {}
    }

    struct NoopShell;
    impl crate::HostShellBridge for NoopShell {
        fn set_network_callback_active(&self, _: bool) {}
        fn clear_upload_cache(&self) {}
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let files_dir = std::env::temp_dir().join(format!("rudis-tile-timer-{}", Uuid::new_v4()));
    let bridge = Arc::new(RecordingLowBwBridge::default());
    let host = crate::RudisCoreHost::new(
        crate::HostInitConfig {
            files_dir: files_dir.clone(),
            device_label: "Test".to_string(),
            default_server_url: None,
            os_version: "Android 15".to_string(),
        },
        crate::HostBridges {
            keystore: Arc::new(NoopKeystore),
            media: bridge.clone(),
            notifications: Arc::new(NoopNotifications),
            shell: Arc::new(NoopShell),
            waker: Arc::new(rudis_core::CountingUiWaker::new()),
        },
    )
    .expect("host init");

    host.media()
        .set_leave_ack_timeout(Duration::from_millis(20));

    let sharer_id = Uuid::new_v4();
    rt.block_on(async {
        host.media()
            .join_room(JoinParams {
                url: "wss://lk.example".into(),
                token: "tok-timer".into(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: Some(CAMERA_FRONT_ID.into()),
                ai_noise_suppression: false,
                effective_mode: rudis_proto::EffectiveNetworkMode::Survival,
                probe_pending: false,
            })
            .await
            .expect("join_room");
    });
    let sid = host.media().current_call_session_id();
    assert_ne!(sid, 0);

    let sub = rudis_core::TileScreenSubscription {
        sharer_id,
        max_w: 64,
        max_h: 64,
        budget_kbps: 45,
    };
    host.media()
        .set_tile_screen_subscription(Some(sub.clone()))
        .expect("subscribe tiles");

    // First tile emits an immediate TileAck; second tile right after is batched for 200ms.
    let batch1 = make_zstd_tile_batch(1, 64, 64, 0, 1, [0x11, 0x22, 0x33]);
    let batch2 = make_zstd_tile_batch(1, 64, 64, 1, 2, [0x44, 0x55, 0x66]);
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch1,
    ));
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch2,
    ));
    assert_eq!(
        bridge.published_data.lock().unwrap().len(),
        1,
        "second tile ACK must be pending until ACK_BATCH_INTERVAL elapses"
    );

    // Without any ConnectionQualityChanged event, the 250ms background timer must flush ACK #2.
    for _ in 0..60 {
        if bridge.published_data.lock().unwrap().len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    {
        let sent = bridge.published_data.lock().unwrap();
        assert_eq!(
            sent.len(),
            2,
            "background timer must publish deferred TileAck without ConnectionQualityChanged"
        );
        assert_eq!(sent[1].0, sid);
        assert_eq!(sent[1].1, rudis_proto::SCREEN_TILE_DATA_TOPIC);
        assert!(!sent[1].3, "TileAck must be sent lossy");
        assert_eq!(sent[1].4, vec![sharer_id]);
        let ack = TileAck::decode(&sent[1].2).expect("valid deferred TileAck");
        assert_eq!(ack.stream_epoch, 1);
        assert_eq!(ack.entries.len(), 1);
        assert_eq!(ack.entries[0].tile_idx, 1);
        assert_eq!(ack.entries[0].tile_ver, 2);
    }

    // Unsubscribing must stop further timer-driven ACKs.
    host.media()
        .set_tile_screen_subscription(None)
        .expect("unsubscribe tiles");
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(
        bridge.published_data.lock().unwrap().len(),
        2,
        "no TileAck should be published after unsubscribing"
    );

    // ParticipantDisconnected for the active sharer must deactivate the timer.
    host.media()
        .set_tile_screen_subscription(Some(sub.clone()))
        .expect("resubscribe for disconnect check");
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch1,
    ));
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch2,
    ));
    assert_eq!(bridge.published_data.lock().unwrap().len(), 3);
    assert!(host.media().on_room_event(
        sid,
        crate::protocol::AndroidRoomEvent::ParticipantDisconnected {
            identity: sharer_id.to_string(),
        },
    ));
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(
        bridge.published_data.lock().unwrap().len(),
        3,
        "no deferred TileAck should fire after sharer ParticipantDisconnected"
    );

    // leave_room must deactivate the timer and prevent deferred TileAck publication.
    host.media()
        .set_tile_screen_subscription(Some(sub))
        .expect("resubscribe for leave check");
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch1,
    ));
    assert!(host.media().on_room_data_received(
        sid,
        &sharer_id.to_string(),
        rudis_proto::SCREEN_TILE_DATA_TOPIC,
        &batch2,
    ));
    assert_eq!(bridge.published_data.lock().unwrap().len(), 4);
    rt.block_on(async {
        host.media().leave_room().await.expect("leave_room");
    });
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(
        bridge.published_data.lock().unwrap().len(),
        4,
        "no deferred TileAck should fire after leave_room"
    );

    // Dropping host must shut down the observer thread cleanly without hanging.
    drop(host);
    let _ = std::fs::remove_dir_all(&files_dir);
}
