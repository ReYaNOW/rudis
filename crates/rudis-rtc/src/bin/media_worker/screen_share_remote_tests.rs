use super::*;
use rudis_core::traits::VoiceMode;
use std::collections::VecDeque;

fn sid(s: &str) -> TrackSid {
    TrackSid::try_from(s.to_string()).expect("valid TrackSid")
}

#[test]
fn track_sid_routing_isolates_camera_screen_voice_and_screen_audio() {
    let peer_id = Uuid::new_v4();
    let audio_state = Arc::new(SharedAudioState::new(
        VoiceMode::default(),
        false,
        false,
        1.0,
        1.0,
        true,
    ));
    let mut reg = RemoteTrackRegistry::default();
    assert_eq!(parse_peer_uuid("not-a-uuid"), None);
    assert_eq!(parse_peer_uuid(&peer_id.to_string()), Some(peer_id));

    assert_eq!(
        reg.classify(peer_id, TrackSource::Unknown, true),
        Some(RemoteTrackKind::CameraVideo)
    );
    let (cam, vox, saud, sv1, sv2) = (
        sid("TR_CAM1"),
        sid("TR_VOX1"),
        sid("TR_SAUD1"),
        sid("TR_SVID1"),
        sid("TR_SVID2"),
    );
    let new_flag = || Arc::new(AtomicBool::new(false));
    reg.register(
        cam.clone(),
        peer_id,
        RemoteTrackKind::CameraVideo,
        new_flag(),
        None,
    );
    assert_eq!(reg.classify(peer_id, TrackSource::Unknown, true), None);
    reg.register(
        vox.clone(),
        peer_id,
        RemoteTrackKind::VoiceAudio,
        new_flag(),
        None,
    );
    reg.register(
        saud.clone(),
        peer_id,
        RemoteTrackKind::ScreenAudio,
        new_flag(),
        None,
    );
    reg.register(
        sv1.clone(),
        peer_id,
        RemoteTrackKind::ScreenVideo,
        new_flag(),
        None,
    );
    reg.register(
        sv2.clone(),
        peer_id,
        RemoteTrackKind::ScreenVideo,
        new_flag(),
        None,
    );
    {
        let mut st = audio_state.rx_mixer.lock().unwrap();
        st.voice_queues.insert(
            (peer_id, vox.clone()),
            super::super::audio_io::PeerAudioQueue::from_samples(VecDeque::from(vec![100_i16; 8])),
        );
        st.screen_audio_queues.insert(
            (peer_id, saud.clone()),
            super::super::audio_io::PeerAudioQueue::from_samples(VecDeque::from(vec![200_i16; 8])),
        );
    }

    assert!(reg.remove_track(&cam, &audio_state).is_empty());
    assert!(reg.remove_track(&sv1, &audio_state).is_empty());
    assert_eq!(
        reg.remove_track(&sv2, &audio_state),
        vec![WorkerEvent::RemoteScreenShareChanged {
            user_id: peer_id,
            active: false,
            width: 0,
            height: 0,
            fps: 0,
        }]
    );
    assert!(
        audio_state
            .rx_mixer
            .lock()
            .unwrap()
            .voice_queues
            .contains_key(&(peer_id, vox))
    );
    assert_eq!(
        reg.remove_participant(peer_id, &audio_state),
        vec![WorkerEvent::RemoteScreenAudioChanged {
            user_id: peer_id,
            active: false,
        }]
    );
    assert!(audio_state.rx_mixer.lock().unwrap().voice_queues.is_empty());
    assert!(
        audio_state
            .rx_mixer
            .lock()
            .unwrap()
            .screen_audio_queues
            .is_empty()
    );

    let t0 = Instant::now();
    let mut tracker = RemoteScreenMetaTracker::new(Some(60), t0);
    assert_eq!(tracker.on_frame(1280, 720, t0), Some((1280, 720, 60)));
    assert_eq!(
        tracker.on_frame(1280, 720, t0 + Duration::from_secs(1)),
        None
    );
    for i in 0_u32..57 {
        let _ = tracker.on_frame(
            1280,
            720,
            t0 + Duration::from_millis(1_000 + u64::from(i) * 15),
        );
    }
    assert_eq!(
        tracker.on_frame(1280, 720, t0 + Duration::from_secs(2)),
        Some((1280, 720, 30))
    );

    let (src_w, src_h) = (2560_u32, 1440_u32);
    let y = vec![128_u8; (src_w * src_h) as usize];
    let u = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
    let v = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
    let planes = I420Planes {
        width: src_w,
        height: src_h,
        y: &y,
        stride_y: src_w as usize,
        u: &u,
        stride_u: (src_w / 2) as usize,
        v: &v,
        stride_v: (src_w / 2) as usize,
    };
    let (mut dec, mut scaled) = (Vec::new(), Vec::new());
    let (ow, oh, used_scaled) =
        prepare_remote_rgba_for_shm(&planes, &mut dec, &mut scaled).expect("2560x1440 downscale");
    assert_eq!((ow, oh, used_scaled), (1920, 1080, true));
    assert_eq!(scaled.len(), 1920 * 1080 * 4);
}

#[test]
fn remote_track_registry_sets_cancelled_on_replace_remove_participant_and_clear() {
    let peer_a = Uuid::new_v4();
    let peer_b = Uuid::new_v4();
    let audio_state = Arc::new(SharedAudioState::new(
        VoiceMode::default(),
        false,
        false,
        1.0,
        1.0,
        true,
    ));
    let mut reg = RemoteTrackRegistry::default();

    // 1. Replacement in register() cancels previous entry, leaves new active.
    let c_replaced = Arc::new(AtomicBool::new(false));
    let c_replacement = Arc::new(AtomicBool::new(false));
    reg.register(
        sid("TR_DUP"),
        peer_a,
        RemoteTrackKind::ScreenVideo,
        Arc::clone(&c_replaced),
        None,
    );
    reg.register(
        sid("TR_DUP"),
        peer_a,
        RemoteTrackKind::ScreenVideo,
        Arc::clone(&c_replacement),
        None,
    );
    assert!(c_replaced.load(Ordering::Acquire));
    assert!(!c_replacement.load(Ordering::Acquire));

    // 2. remove_track() cancels the removed entry.
    let _ = reg.remove_track(&sid("TR_DUP"), &audio_state);
    assert!(c_replacement.load(Ordering::Acquire));

    // 3. remove_participant() cancels all entries for that peer, leaves others active.
    let c_peer_a_vid = Arc::new(AtomicBool::new(false));
    let c_peer_a_aud = Arc::new(AtomicBool::new(false));
    let c_peer_b_vid = Arc::new(AtomicBool::new(false));
    reg.register(
        sid("TR_A_VID"),
        peer_a,
        RemoteTrackKind::ScreenVideo,
        Arc::clone(&c_peer_a_vid),
        None,
    );
    reg.register(
        sid("TR_A_AUD"),
        peer_a,
        RemoteTrackKind::ScreenAudio,
        Arc::clone(&c_peer_a_aud),
        None,
    );
    reg.register(
        sid("TR_B_VID"),
        peer_b,
        RemoteTrackKind::ScreenVideo,
        Arc::clone(&c_peer_b_vid),
        None,
    );
    let _ = reg.remove_participant(peer_a, &audio_state);
    assert!(c_peer_a_vid.load(Ordering::Acquire));
    assert!(c_peer_a_aud.load(Ordering::Acquire));
    assert!(!c_peer_b_vid.load(Ordering::Acquire));

    // 4. clear_all() cancels remaining entries.
    reg.clear_all(&audio_state);
    assert!(c_peer_b_vid.load(Ordering::Acquire));
}

#[test]
fn local_track_republished_filters_by_source_and_checks_video_audio_sid_independently() {
    use RepublishAction::{Ignore, UnpublishStale, UpdatedSid};
    use TrackSource::{Camera, Microphone, Screenshare, ScreenshareAudio};
    let (mut vid, mut aud) = (Some(sid("TR_VID1")), Some(sid("TR_AUD1")));
    for (src, prev, next, exp, ev, ea) in [
        (Camera, "TR_CAM1", "TR_CAM2", Ignore, "TR_VID1", "TR_AUD1"),
        (
            Microphone, "TR_MIC1", "TR_MIC2", Ignore, "TR_VID1", "TR_AUD1",
        ),
        (
            ScreenshareAudio,
            "TR_AUD1",
            "TR_AUD2",
            UpdatedSid,
            "TR_VID1",
            "TR_AUD2",
        ),
        (
            Screenshare,
            "TR_VID1",
            "TR_VID2",
            UpdatedSid,
            "TR_VID2",
            "TR_AUD2",
        ),
    ] {
        let act = reconcile_local_track_republished(src, &sid(prev), sid(next), &mut vid, &mut aud);
        assert_eq!(
            (act, vid.clone(), aud.clone()),
            (exp, Some(sid(ev)), Some(sid(ea)))
        );
    }
    let s1 = sid("TR_VID_STALE");
    assert_eq!(
        reconcile_local_track_republished(
            Screenshare,
            &sid("TR_VID1"),
            s1.clone(),
            &mut vid,
            &mut aud
        ),
        UnpublishStale(s1)
    );
    aud = None;
    let s2 = sid("TR_AUD_STALE");
    assert_eq!(
        reconcile_local_track_republished(
            ScreenshareAudio,
            &sid("TR_AUD2"),
            s2.clone(),
            &mut vid,
            &mut aud
        ),
        UnpublishStale(s2)
    );
}

#[test]
fn cap_screen_sources_for_ipc_caps_over_300_windows_and_keeps_all_monitors() {
    use rudis_rtc::ipc::MAX_IPC_LINE_BYTES;

    let long_utf8 = "Окно🔥".repeat(80);
    let mut video = Vec::new();
    for i in 0..100 {
        video.push(ScreenSourceInfo {
            id: format!("win-before-{i}"),
            kind: ScreenSourceKind::Window,
            title: format!("{long_utf8}-{i}"),
            app_name: Some(long_utf8.clone()),
            pid: Some(1000 + i),
            width: 1920,
            height: 1080,
            is_primary: false,
        });
    }
    for m in 0..3 {
        video.push(ScreenSourceInfo {
            id: format!("mon-{m}"),
            kind: ScreenSourceKind::Monitor,
            title: format!("Монитор-{m}-{long_utf8}"),
            app_name: None,
            pid: None,
            width: 2560,
            height: 1440,
            is_primary: m == 0,
        });
    }
    for i in 100..350 {
        video.push(ScreenSourceInfo {
            id: format!("win-after-{i}"),
            kind: ScreenSourceKind::Window,
            title: format!("{long_utf8}-{i}"),
            app_name: Some(long_utf8.clone()),
            pid: Some(1000 + i),
            width: 1920,
            height: 1080,
            is_primary: false,
        });
    }
    let audio: Vec<AudioAppSourceInfo> = (0..40)
        .map(|i| AudioAppSourceInfo {
            id: format!("aud-{i}"),
            pid: Some(2000 + i),
            stream_id: Some(format!("stream-{i}")),
            label: format!("Аудио-{i}-{long_utf8}"),
        })
        .collect();

    let (capped_video, capped_audio) = cap_screen_sources_for_ipc(video, audio);
    let encoded = encode_json_line(&WorkerEvent::ScreenSourcesUpdated {
        video: capped_video.clone(),
        audio: capped_audio.clone(),
    })
    .expect("capped ScreenSourcesUpdated must fit MAX_IPC_LINE_BYTES");
    assert!(encoded.len() <= MAX_IPC_LINE_BYTES);
    assert!(capped_video.len() < 353);
    assert!(capped_video.len() > 3);
    assert_eq!(
        capped_video[..3]
            .iter()
            .map(|s| (s.id.as_str(), s.kind))
            .collect::<Vec<_>>(),
        vec![
            ("mon-0", ScreenSourceKind::Monitor),
            ("mon-1", ScreenSourceKind::Monitor),
            ("mon-2", ScreenSourceKind::Monitor),
        ]
    );
    assert!(
        capped_video
            .iter()
            .all(|s| s.title.chars().count() <= MAX_SCREEN_SOURCE_LABEL_CHARS)
    );
    assert!(
        capped_audio
            .iter()
            .all(|a| a.label.chars().count() <= MAX_SCREEN_SOURCE_LABEL_CHARS)
    );

    // Extreme case: audio list alone exceeds IPC limit -> windows dropped, audio trimmed, monitors kept.
    let monitors_only: Vec<ScreenSourceInfo> = (0..2)
        .map(|m| ScreenSourceInfo {
            id: format!("mon-{m}"),
            kind: ScreenSourceKind::Monitor,
            title: format!("Monitor {m}"),
            app_name: None,
            pid: None,
            width: 1920,
            height: 1080,
            is_primary: m == 0,
        })
        .collect();
    let huge_audio: Vec<AudioAppSourceInfo> = (0..600)
        .map(|i| AudioAppSourceInfo {
            id: format!("aud-huge-{i}"),
            pid: Some(3000 + i),
            stream_id: Some(format!("stream-huge-{i}")),
            label: format!("App-{i}-{long_utf8}"),
        })
        .collect();
    let (v2, a2) = cap_screen_sources_for_ipc(monitors_only, huge_audio);
    let encoded2 = encode_json_line(&WorkerEvent::ScreenSourcesUpdated {
        video: v2.clone(),
        audio: a2.clone(),
    })
    .expect("audio-capped ScreenSourcesUpdated must fit MAX_IPC_LINE_BYTES");
    assert!(encoded2.len() <= MAX_IPC_LINE_BYTES);
    assert_eq!(v2.len(), 2);
    assert!(a2.len() < 600);
}

#[test]
fn screen_publish_options_match_spec_presets_and_flexfec() {
    use DegradationPreference::{MaintainFramerate, MaintainResolution};
    use ScreenContentType::{Clarity, Smoothness};
    use ScreenFrameRate::{Fps30, Fps60};
    use ScreenResolution::{P720, P1080};
    use VideoCodec::{H264, VP8};
    use VideoEncoderBackend::{Auto, Hardware};
    use rudis_proto::models::EffectiveNetworkMode;
    let cases = [
        (
            P720,
            Fps30,
            Smoothness,
            true,
            "screen:720p30",
            2_500_000_u64,
            30.0_f64,
        ),
        (P720, Fps60, Clarity, true, "screen:720p60", 4_000_000, 60.0),
        (
            P1080,
            Fps30,
            Clarity,
            false,
            "screen:1080p30",
            4_500_000,
            30.0,
        ),
        (
            P1080,
            Fps60,
            Smoothness,
            false,
            "screen:1080p60",
            7_500_000,
            60.0,
        ),
    ];
    for (res, fps, content, hw, name_exp, br, fr) in cases {
        let name = screen_track_name(res, fps);
        assert_eq!(name, name_exp);
        assert_eq!(
            parse_screen_track_nominal_fps(name),
            Some(screen_fps_value(fps))
        );
        let opts = build_screen_video_publish_options(res, fps, content, hw);
        assert_eq!(opts.source, TrackSource::Screenshare);
        assert!(!opts.simulcast && opts.fec == FecProtection::adaptive());
        let exp_enc = if hw { (H264, Hardware) } else { (VP8, Auto) };
        let exp_deg = if content == Clarity {
            MaintainResolution
        } else {
            MaintainFramerate
        };
        assert_eq!((opts.video_codec, opts.video_encoder), exp_enc);
        assert_eq!(opts.degradation_preference, Some(exp_deg));
        let enc = opts.video_encoding.expect("video_encoding");
        assert_eq!(enc.max_bitrate, br);
        assert!((enc.max_framerate - fr).abs() < 1e-6);
    }
    for bad in ["camera", "screen:720p0", "screen:720p999"] {
        assert_eq!(parse_screen_track_nominal_fps(bad), None);
    }
    let audio = build_screen_audio_publish_options(EffectiveNetworkMode::Normal);
    assert_eq!(audio.source, TrackSource::ScreenshareAudio);
    assert!(!audio.dtx && audio.red);
    assert_eq!(audio.audio_encoding.unwrap().max_bitrate, 96_000);
}

#[test]
fn bucket_remote_fps_reports_honest_fps_with_soft_snap() {
    assert_eq!(bucket_remote_fps(15.0), 15);
    assert_eq!(bucket_remote_fps(21.0), 21);
    assert_eq!(bucket_remote_fps(22.4), 22);
    assert_eq!(bucket_remote_fps(28.0), 30);
    assert_eq!(bucket_remote_fps(29.0), 30);
    assert_eq!(bucket_remote_fps(32.0), 30);
    assert_eq!(bucket_remote_fps(33.0), 33);
    assert_eq!(bucket_remote_fps(58.5), 60);
    assert_eq!(bucket_remote_fps(62.0), 60);
    assert_eq!(bucket_remote_fps(63.0), 63);
    assert_eq!(bucket_remote_fps(0.5), 0);
    assert_eq!(bucket_remote_fps(-5.0), 0);
    assert_eq!(bucket_remote_fps(f64::NAN), 0);
    assert_eq!(bucket_remote_fps(f64::INFINITY), 0);
    assert_eq!(bucket_remote_fps(f64::NEG_INFINITY), 0);
    assert_eq!(bucket_remote_fps(300.0), 240);
}

static TEST_HW_H264_LOCK: Mutex<()> = Mutex::new(());

struct MockScreenPublishRoom {
    fail_hw_h264: bool,
    calls: Mutex<Vec<(VideoCodec, VideoEncoderBackend)>>,
}

impl MockScreenPublishRoom {
    fn new(fail_hw_h264: bool) -> Self {
        Self {
            fail_hw_h264,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded_calls(&self) -> Vec<(VideoCodec, VideoEncoderBackend)> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl ScreenRoomOps for MockScreenPublishRoom {
    async fn publish_screen_video(
        &self,
        _track: LocalVideoTrack,
        opts: TrackPublishOptions,
    ) -> Result<TrackSid, String> {
        self.calls
            .lock()
            .expect("calls lock")
            .push((opts.video_codec, opts.video_encoder));
        if self.fail_hw_h264
            && opts.video_codec == VideoCodec::H264
            && opts.video_encoder == VideoEncoderBackend::Hardware
        {
            return Err("mock HW H264 encoder init failed".to_string());
        }
        Ok(sid("TR_SCREEN_OK"))
    }

    async fn publish_screen_audio(
        &self,
        _track: LocalAudioTrack,
        _opts: TrackPublishOptions,
    ) -> Result<TrackSid, String> {
        Ok(sid("TR_SCREEN_AUD"))
    }

    async fn unpublish_track(&self, _sid: &TrackSid) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn hw_h264_publish_failure_sets_session_disabled_and_falls_back_to_vp8() {
    let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
    set_hw_h264_session_disabled(false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let room = MockScreenPublishRoom::new(true);
    let result = rt.block_on(async {
        let source = NativeVideoSource::new(
            livekit::webrtc::video_source::VideoResolution {
                width: 1280,
                height: 720,
            },
            true,
        );
        publish_screen_video_with_fallback(
            &room,
            source,
            ScreenResolution::P1080,
            ScreenFrameRate::Fps30,
            ScreenContentType::Clarity,
            true,
        )
        .await
    });
    let disabled_after = is_hw_h264_session_disabled();
    set_hw_h264_session_disabled(false);

    assert!(result.is_ok(), "fallback publish to VP8 must succeed");
    assert!(
        disabled_after,
        "HW H264 publish failure must set HW_H264_SESSION_DISABLED"
    );
    assert_eq!(
        room.recorded_calls(),
        vec![
            (VideoCodec::H264, VideoEncoderBackend::Hardware),
            (VideoCodec::VP8, VideoEncoderBackend::Auto),
        ]
    );
}

#[test]
fn hw_h264_session_disabled_skips_hw_on_subsequent_publish() {
    let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
    set_hw_h264_session_disabled(true);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let room = MockScreenPublishRoom::new(true);
    let result = rt.block_on(async {
        let source = NativeVideoSource::new(
            livekit::webrtc::video_source::VideoResolution {
                width: 1280,
                height: 720,
            },
            true,
        );
        publish_screen_video_with_fallback(
            &room,
            source,
            ScreenResolution::P720,
            ScreenFrameRate::Fps60,
            ScreenContentType::Smoothness,
            true,
        )
        .await
    });
    set_hw_h264_session_disabled(false);

    assert!(
        result.is_ok(),
        "publish with session-disabled HW must succeed"
    );
    assert_eq!(
        room.recorded_calls(),
        vec![(VideoCodec::VP8, VideoEncoderBackend::Auto)]
    );
}

#[test]
fn hw_h264_manual_disable_flag_overrides_probe() {
    let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
    set_hw_h264_session_disabled(false);
    assert!(probe_hw_h264_encoder_with(|| true));
    assert!(!probe_hw_h264_encoder_with(|| false));

    set_hw_h264_session_disabled(true);
    assert!(!probe_hw_h264_encoder_with(|| true));
    assert!(!probe_hw_h264_encoder());

    set_hw_h264_session_disabled(false);
    assert!(probe_hw_h264_encoder_with(|| true));
}

#[test]
fn tile_encoder_branch_in_screen_share_is_noop_when_zero_subscribers() {
    let path = std::env::temp_dir().join(format!("rudis-ss-tile-noop-{}.shm", Uuid::new_v4()));
    let ring = ShmVideoRing::create(path.clone(), 4, 320 * 240 * 4).expect("create shm ring");
    let shm_writer = Arc::new(Mutex::new(ring));
    let video_sink = Arc::new(Mutex::new(None));
    let hook = TileEncoderHook::new();
    assert!(!hook.has_subscribers());

    let frame = CapturedVideoFrame {
        width: 320,
        height: 180,
        rgba: vec![0xAA; 320 * 180 * 4],
        timestamp_us: 0,
    };
    let mut scratch = CaptureScratch::default();
    let now = Instant::now();

    publish_paced_screen_frame(
        &frame,
        ScreenResolution::P720,
        &video_sink,
        &shm_writer,
        Some(&hook),
        &mut scratch,
        now,
    );

    assert!(!hook.has_subscribers());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn screen_audio_publish_options_normal_vs_survival() {
    let normal = build_screen_audio_publish_options(EffectiveNetworkMode::Normal);
    assert_eq!(normal.source, TrackSource::ScreenshareAudio);
    assert!(!normal.dtx);
    assert!(normal.red);
    assert_eq!(
        normal
            .audio_encoding
            .expect("normal screen audio")
            .max_bitrate,
        96_000
    );

    let survival = build_screen_audio_publish_options(EffectiveNetworkMode::Survival);
    assert_eq!(survival.source, TrackSource::ScreenshareAudio);
    assert!(survival.dtx);
    assert!(!survival.red);
    assert_eq!(
        survival
            .audio_encoding
            .expect("survival screen audio")
            .max_bitrate,
        16_000
    );
}
