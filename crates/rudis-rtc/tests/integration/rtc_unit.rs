use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rudis_core::traits::{
    FrameSink, JoinParams, MediaEngine, MediaEngineError, MediaEvent, UiVideoFrame, VideoSlot,
    VoiceMode,
};
use rudis_rtc::LiveKitMediaEngine;
use rudis_rtc::audio::{
    FRAME_SAMPLES_10MS, PTT_HOLD_MS, TARGET_SAMPLE_RATE, VAD_HOLD_MS, VoiceGate,
    apply_peer_gain_i16, clamp_peer_gain, compute_rms_and_db, fill_synthetic_tone_pcm,
    mix_streams_48k, soft_clip,
};
use rudis_rtc::ipc::{
    IpcError, SHM_HEADER_SIZE, ShmVideoRing, WorkerCommand, WorkerEvent, decode_json_line,
    encode_json_line,
};
use rudis_rtc::video::{
    DropOldestFrameQueue, I420Planes, MAX_FRAME_QUEUE_DEPTH, VideoFrameDoubleBuffer,
    generate_synthetic_rgb24_frame, is_synthetic_color_bars_premul_rgba, rgb24_to_premul_rgba,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingSink {
    frames: Vec<(VideoSlot, u64, u32, u32, usize, [u8; 4])>,
}

impl FrameSink for RecordingSink {
    fn on_frame(&mut self, frame: &UiVideoFrame) {
        let first_pixel = [
            frame.premul_rgba[0],
            frame.premul_rgba[1],
            frame.premul_rgba[2],
            frame.premul_rgba[3],
        ];
        self.frames.push((
            frame.slot,
            frame.version,
            frame.width,
            frame.height,
            frame.premul_rgba.as_ptr() as usize,
            first_pixel,
        ));
    }
}

#[test]
fn dormant_construction_and_device_enum_never_init_runtime() {
    let engine = LiveKitMediaEngine::new();
    assert!(
        !engine.is_worker_running(),
        "new engine must remain dormant without spawning worker"
    );

    let inputs = engine.list_audio_inputs();
    let outputs = engine.list_audio_outputs();
    let cameras = engine.list_cameras();
    assert!(inputs.is_ok(), "list_audio_inputs failed: {inputs:?}");
    assert!(outputs.is_ok(), "list_audio_outputs failed: {outputs:?}");
    assert!(cameras.is_ok(), "list_cameras failed: {cameras:?}");
    assert!(
        !engine.is_worker_running(),
        "device enumeration must not spawn rudis-media-worker"
    );
}

#[test]
fn vad_threshold_and_ptt_hold_state_machine() {
    let loud = vec![16_000_i16; 480];
    let quiet = vec![10_i16; 480];

    let mut vad = VoiceGate::new(VoiceMode::Vad {
        threshold_db: -30.0,
    });
    assert!(!vad.evaluate_at_ms(&quiet, 0).transmitting);

    let active = vad.evaluate_at_ms(&loud, 100);
    assert!(active.transmitting);
    assert!(active.db > -30.0);

    // Within 250 ms hold window -> stays open.
    assert!(
        vad.evaluate_at_ms(&quiet, 100 + VAD_HOLD_MS - 1)
            .transmitting
    );
    // At exact 250 ms hold expiry -> closes.
    assert!(!vad.evaluate_at_ms(&quiet, 100 + VAD_HOLD_MS).transmitting);

    let mut ptt = VoiceGate::new(VoiceMode::PushToTalk { active: false });
    assert!(!ptt.evaluate_at_ms(&loud, 0).transmitting);

    ptt.set_mode(VoiceMode::PushToTalk { active: true });
    assert!(ptt.evaluate_at_ms(&quiet, 500).transmitting);

    ptt.set_mode(VoiceMode::PushToTalk { active: false });
    // Within 150 ms PTT hold -> stays open.
    assert!(
        ptt.evaluate_at_ms(&quiet, 500 + PTT_HOLD_MS - 1)
            .transmitting
    );
    // At exact 150 ms PTT hold expiry -> closes.
    assert!(!ptt.evaluate_at_ms(&quiet, 500 + PTT_HOLD_MS).transmitting);
}

#[test]
fn peer_volume_clamps_0_to_2_with_soft_clip() {
    assert_eq!(clamp_peer_gain(-1.0), 0.0);
    assert_eq!(clamp_peer_gain(0.0), 0.0);
    assert_eq!(clamp_peer_gain(1.5), 1.5);
    assert_eq!(clamp_peer_gain(5.0), 2.0);
    assert_eq!(clamp_peer_gain(f32::NAN), 1.0);

    // Soft clip is transparent below knee and monotonically bounded below 1.0 above knee.
    assert!((soft_clip(0.5) - 0.5).abs() < 1e-6);
    let c1 = soft_clip(1.2);
    let c2 = soft_clip(1.8);
    assert!(c1 > 0.85 && c1 < 1.0);
    assert!(c2 > c1 && c2 <= 1.0);

    let mut out_muted = Vec::new();
    apply_peer_gain_i16(&[20_000, -20_000], -0.5, &mut out_muted);
    assert_eq!(out_muted, vec![0, 0]);

    let mut out_boost = Vec::new();
    let mut out_over = Vec::new();
    apply_peer_gain_i16(&[24_000, -24_000], 2.0, &mut out_boost);
    apply_peer_gain_i16(&[24_000, -24_000], 9.0, &mut out_over);
    assert_eq!(out_boost, out_over, "gain > 2.0 must clamp to 2.0");
    assert!(out_boost[0] > 28_000 && out_boost[0] < i16::MAX);
    assert!(out_boost[1] < -28_000 && out_boost[1] > i16::MIN);

    let mut mixed = Vec::new();
    mix_streams_48k(&[(&[20_000], 2.0), (&[20_000], 2.0)], &mut mixed);
    assert_eq!(mixed.len(), 1);
    assert!(mixed[0] > 30_000);

    let engine = LiveKitMediaEngine::new();
    let peer = Uuid::new_v4();
    engine.set_peer_volume(peer, 3.5).expect("set_peer_volume");
    assert_eq!(engine.peer_volume(peer), 2.0);
}

#[test]
fn i420_to_premul_rgba_double_buffer_zero_alloc_poll() {
    let db = VideoFrameDoubleBuffer::new();
    let slot = VideoSlot::Remote(Uuid::new_v4());
    let (w, h) = (4_u32, 4_u32);

    // Frame 1: Y=235, U=128, V=128 -> near-white opaque RGBA (255, 255, 255, 255).
    let y1 = vec![235_u8; (w * h) as usize];
    let u1 = vec![128_u8; ((w / 2) * (h / 2)) as usize];
    let v1 = vec![128_u8; ((w / 2) * (h / 2)) as usize];
    let planes1 = I420Planes {
        width: w,
        height: h,
        y: &y1,
        stride_y: w as usize,
        u: &u1,
        stride_u: (w / 2) as usize,
        v: &v1,
        stride_v: (w / 2) as usize,
    };
    let ver1 = db.write_i420(slot, &planes1).expect("write frame 1");
    assert_eq!(ver1, 1);

    let mut sink = RecordingSink::default();
    db.poll(&mut sink);
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(sink.frames[0].1, 1);
    assert_eq!(sink.frames[0].5, [255, 255, 255, 255]);
    let ptr1 = sink.frames[0].4;

    // Polling again with no new frame delivers nothing.
    db.poll(&mut sink);
    assert_eq!(sink.frames.len(), 1);

    // Frame 2: Y=16, U=128, V=128 -> pure black opaque RGBA (0, 0, 0, 255).
    let y2 = vec![16_u8; (w * h) as usize];
    let planes2 = I420Planes {
        width: w,
        height: h,
        y: &y2,
        stride_y: w as usize,
        u: &u1,
        stride_u: (w / 2) as usize,
        v: &v1,
        stride_v: (w / 2) as usize,
    };
    let ver2 = db.write_i420(slot, &planes2).expect("write frame 2");
    assert_eq!(ver2, 2);
    db.poll(&mut sink);
    assert_eq!(sink.frames.len(), 2);
    assert_eq!(sink.frames[1].1, 2);
    assert_eq!(sink.frames[1].5, [0, 0, 0, 255]);
    let ptr2 = sink.frames[1].4;

    // Frame 3: reuses the swapped-back first Arc<[u8]> buffer with zero reallocation!
    let ver3 = db.write_i420(slot, &planes1).expect("write frame 3");
    assert_eq!(ver3, 3);
    db.poll(&mut sink);
    assert_eq!(sink.frames.len(), 3);
    assert_eq!(sink.frames[2].1, 3);
    assert_eq!(
        sink.frames[2].4, ptr1,
        "third frame must reuse first buffer pointer without reallocating"
    );
    assert_ne!(
        ptr1, ptr2,
        "double buffer must alternate two backing buffers"
    );

    // Verify bounded drop-oldest 2-frame queue semantics.
    let mut queue = DropOldestFrameQueue::new(MAX_FRAME_QUEUE_DEPTH);
    assert!(!queue.push(1_u32));
    assert!(!queue.push(2_u32));
    assert!(queue.push(3_u32));
    assert_eq!(queue.dropped_count(), 1);
    assert_eq!(queue.pop(), Some(2));
    assert_eq!(queue.pop(), Some(3));
    assert_eq!(queue.pop(), None);
}

#[tokio::test]
async fn leave_room_when_idle_is_idempotent_and_clears_buffers() {
    let engine = LiveKitMediaEngine::new();
    let buf: Arc<VideoFrameDoubleBuffer> = engine.video_buffer();
    let rgba = vec![255_u8; 4 * 4 * 4];
    assert!(
        buf.write_premul_rgba(VideoSlot::LocalPreview, 4, 4, &rgba)
            .is_some()
    );
    assert_eq!(buf.slot_count(), 1);

    engine.leave_room().await.expect("first idle leave_room");
    assert_eq!(buf.slot_count(), 0, "leave_room must clear video buffers");
    assert!(!engine.is_worker_running());

    // Second call while still idle is idempotent.
    engine.leave_room().await.expect("second idle leave_room");
    assert_eq!(buf.slot_count(), 0);
}

#[tokio::test]
async fn invalid_join_url_returns_clean_error() {
    let engine = LiveKitMediaEngine::new();
    let bad_urls = [
        "",
        "http://example.com",
        "https://livekit.example.com",
        "ws://",
        "wss://bad host/path",
    ];

    for bad in bad_urls {
        let params = JoinParams {
            url: bad.to_string(),
            token: "test-jwt-token".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        };
        let err = engine
            .join_room(params)
            .await
            .expect_err(&format!("URL '{bad}' must be rejected"));
        assert!(
            matches!(err, MediaEngineError::InvalidArgument(_)),
            "expected InvalidArgument for '{bad}', got {err:?}"
        );
        assert!(
            !engine.is_worker_running(),
            "invalid URL must be rejected before spawning worker"
        );
    }

    // Empty token must also be rejected cleanly.
    let empty_token = JoinParams {
        url: "wss://livekit.example.com".to_string(),
        token: "   ".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        ai_noise_suppression: true,
        effective_mode: rudis_core::EffectiveNetworkMode::Normal,
        probe_pending: false,
    };
    let err = engine
        .join_room(empty_token)
        .await
        .expect_err("empty token must be rejected");
    assert!(matches!(err, MediaEngineError::InvalidArgument(_)));
    assert!(!engine.is_worker_running());
}

#[test]
fn shm_video_ring_roundtrip_and_rejects_corrupt_or_oversized_frames() {
    let path = std::env::temp_dir().join(format!("rudis-rtc-test-{}.shm", Uuid::new_v4()));
    let mut owner = ShmVideoRing::create(path.clone(), 2, 64).expect("create shm ring");
    let mut writer = ShmVideoRing::open(&path).expect("open shm ring");

    let peer = Uuid::new_v4();
    let screen_peer = Uuid::new_v4();
    let local_payload: Vec<u8> = (0..16_u8).collect();
    let remote_payload: Vec<u8> = (16..32_u8).collect();
    writer
        .write_frame(VideoSlot::LocalPreview, 2, 2, &local_payload)
        .expect("write local 2x2 frame");
    writer
        .write_frame(VideoSlot::Remote(peer), 2, 2, &remote_payload)
        .expect("write remote 2x2 frame");

    let mut seen = Vec::new();
    let count = owner
        .read_new_frames(|meta, bytes| {
            seen.push((meta, bytes.to_vec()));
        })
        .expect("read camera frames");
    assert_eq!(count, 2);
    assert_eq!(seen[0].0.slot, VideoSlot::LocalPreview);
    assert_eq!((seen[0].0.width, seen[0].0.height), (2, 2));
    assert_eq!(seen[0].1, local_payload);
    assert_eq!(seen[1].0.slot, VideoSlot::Remote(peer));
    assert_eq!((seen[1].0.width, seen[1].0.height), (2, 2));
    assert_eq!(seen[1].1, remote_payload);

    // Roundtrip LocalScreen and RemoteScreen slots across ring wraparound.
    let local_screen_payload: Vec<u8> = (32..48_u8).collect();
    let remote_screen_payload: Vec<u8> = (48..64_u8).collect();
    writer
        .write_frame(VideoSlot::LocalScreen, 2, 2, &local_screen_payload)
        .expect("write local screen 2x2 frame");
    writer
        .write_frame(
            VideoSlot::RemoteScreen(screen_peer),
            2,
            2,
            &remote_screen_payload,
        )
        .expect("write remote screen 2x2 frame");

    let mut screen_seen = Vec::new();
    let screen_count = owner
        .read_new_frames(|meta, bytes| {
            screen_seen.push((meta, bytes.to_vec()));
        })
        .expect("read screen share frames");
    assert_eq!(screen_count, 2);
    assert_eq!(screen_seen[0].0.slot, VideoSlot::LocalScreen);
    assert_eq!((screen_seen[0].0.width, screen_seen[0].0.height), (2, 2));
    assert_eq!(screen_seen[0].1, local_screen_payload);
    assert_eq!(screen_seen[1].0.slot, VideoSlot::RemoteScreen(screen_peer));
    assert_eq!((screen_seen[1].0.width, screen_seen[1].0.height), (2, 2));
    assert_eq!(screen_seen[1].1, remote_screen_payload);

    // Oversized frame exceeding slot capacity (64 bytes) is rejected cleanly.
    let big = vec![0_u8; 8 * 8 * 4];
    let err = writer
        .write_frame(VideoSlot::LocalPreview, 8, 8, &big)
        .expect_err("oversized frame must fail");
    assert!(matches!(err, IpcError::FrameTooLarge { .. }));

    // Corrupt slot 1 header directly with impossible dimensions (u32::MAX x u32::MAX) and commit
    // using seq values strictly greater than slot 1's last_read_seq (8).
    {
        let mut f = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open shm for corruption test");
        let slot1_offset = (SHM_HEADER_SIZE + (48 + 64)) as u64;
        f.seek(SeekFrom::Start(slot1_offset)).expect("seek slot 1");
        let mut bad_hdr = [0_u8; 48];
        bad_hdr[0..8].copy_from_slice(&9_u64.to_le_bytes()); // seq_before (odd)
        bad_hdr[8..12].copy_from_slice(&0_u32.to_le_bytes()); // LocalPreview
        bad_hdr[12..16].copy_from_slice(&u32::MAX.to_le_bytes()); // overflow width
        bad_hdr[16..20].copy_from_slice(&u32::MAX.to_le_bytes()); // overflow height
        bad_hdr[20..24].copy_from_slice(&64_u32.to_le_bytes()); // payload_len
        bad_hdr[40..48].copy_from_slice(&10_u64.to_le_bytes()); // seq_after (even)
        f.write_all(&bad_hdr).expect("write corrupt slot header");
        f.flush().expect("flush");
    }
    let delivered = owner
        .read_new_frames(|_, _| panic!("corrupt frame dimensions must not be delivered"))
        .expect("corrupt slot isolated and skipped");
    assert_eq!(delivered, 0);

    // Corrupt global magic and verify open() rejects it.
    {
        let mut f = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open shm for magic corruption");
        f.seek(SeekFrom::Start(0)).expect("seek 0");
        f.write_all(b"BAD!").expect("write bad magic");
        f.flush().expect("flush");
    }
    assert!(matches!(
        ShmVideoRing::open(&path),
        Err(IpcError::CorruptHeader(_))
    ));

    // Unmap writer before dropping owner. On Windows, ShmVideoRing::drop currently invokes
    // remove_file before its MmapMut field drops (ipc.rs:792), so remove explicitly after drop.
    drop(writer);
    drop(owner);
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(&path);
    assert!(!path.exists(), "shm file must be deleted after teardown");

    // Oversized IPC JSON line is rejected.
    let huge_line = "x".repeat(70 * 1024);
    assert!(matches!(
        decode_json_line::<WorkerCommand>(&huge_line),
        Err(IpcError::LineTooLarge(_))
    ));
}

#[test]
fn shm_video_ring_concurrent_seqlock_stress_no_torn_reads_or_spurious_corrupt() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let path = std::env::temp_dir().join(format!("rudis-rtc-stress-{}.shm", Uuid::new_v4()));
    // Use 2 slots with 4096-byte capacity so slots wrap constantly under contention.
    let mut reader = ShmVideoRing::create(path.clone(), 2, 32 * 32 * 4).expect("create shm ring");
    let mut writer = ShmVideoRing::open(&path).expect("open shm ring");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let peer = Uuid::new_v4();
    let screen_peer = Uuid::new_v4();

    let writer_handle = thread::spawn(move || {
        // Cycle across all four VideoSlot variants with distinct dimensions so any torn header,
        // slot kind, UUID, or payload immediately fails verification.
        let mut buf_local = vec![0_u8; 16 * 16 * 4];
        let mut buf_remote = vec![0_u8; 32 * 32 * 4];
        let mut buf_local_screen = vec![0_u8; 24 * 24 * 4];
        let mut buf_remote_screen = vec![0_u8; 20 * 20 * 4];
        for i in 0_u64..8_000 {
            let tag = ((i % 251) + 1) as u8;
            let pixel = [tag, tag ^ 0x55, tag ^ 0xAA, 0xFF];
            match i % 4 {
                0 => {
                    for chunk in buf_local.as_chunks_mut::<4>().0 {
                        chunk.copy_from_slice(&pixel);
                    }
                    writer
                        .write_frame(VideoSlot::LocalPreview, 16, 16, &buf_local)
                        .expect("write local preview frame");
                }
                1 => {
                    for chunk in buf_remote.as_chunks_mut::<4>().0 {
                        chunk.copy_from_slice(&pixel);
                    }
                    writer
                        .write_frame(VideoSlot::Remote(peer), 32, 32, &buf_remote)
                        .expect("write remote camera frame");
                }
                2 => {
                    for chunk in buf_local_screen.as_chunks_mut::<4>().0 {
                        chunk.copy_from_slice(&pixel);
                    }
                    writer
                        .write_frame(VideoSlot::LocalScreen, 24, 24, &buf_local_screen)
                        .expect("write local screen frame");
                }
                _ => {
                    for chunk in buf_remote_screen.as_chunks_mut::<4>().0 {
                        chunk.copy_from_slice(&pixel);
                    }
                    writer
                        .write_frame(
                            VideoSlot::RemoteScreen(screen_peer),
                            20,
                            20,
                            &buf_remote_screen,
                        )
                        .expect("write remote screen frame");
                }
            }
        }
        stop_writer.store(true, Ordering::Release);
    });

    let verify_frame = |meta: rudis_rtc::ipc::ShmFrameMeta, payload: &[u8]| {
        match meta.slot {
            VideoSlot::LocalPreview => {
                assert_eq!((meta.width, meta.height), (16, 16));
                assert_eq!(payload.len(), 16 * 16 * 4);
            }
            VideoSlot::Remote(id) => {
                assert_eq!(id, peer);
                assert_eq!((meta.width, meta.height), (32, 32));
                assert_eq!(payload.len(), 32 * 32 * 4);
            }
            VideoSlot::LocalScreen => {
                assert_eq!((meta.width, meta.height), (24, 24));
                assert_eq!(payload.len(), 24 * 24 * 4);
            }
            VideoSlot::RemoteScreen(id) => {
                assert_eq!(id, screen_peer);
                assert_eq!((meta.width, meta.height), (20, 20));
                assert_eq!(payload.len(), 20 * 20 * 4);
            }
        }
        let expected_pixel = [payload[0], payload[1], payload[2], payload[3]];
        assert_ne!(expected_pixel[0], 0, "uninitialized pixel");
        assert_eq!(expected_pixel[1], expected_pixel[0] ^ 0x55);
        assert_eq!(expected_pixel[2], expected_pixel[0] ^ 0xAA);
        assert_eq!(expected_pixel[3], 0xFF);
        for chunk in payload.as_chunks::<4>().0 {
            assert_eq!(
                *chunk, expected_pixel,
                "torn payload detected in frame seq={}",
                meta.seq
            );
        }
    };

    let mut frames_verified = 0_usize;
    while !stop.load(Ordering::Acquire) {
        let count = reader
            .read_new_frames(|meta, payload| {
                verify_frame(meta, payload);
                frames_verified += 1;
            })
            .expect("concurrent read_new_frames must not return spurious CorruptFrame");
        if count == 0 {
            thread::yield_now();
        }
    }
    reader
        .read_new_frames(|meta, payload| {
            verify_frame(meta, payload);
            frames_verified += 1;
        })
        .expect("final drain must succeed");

    writer_handle.join().expect("writer thread panicked");
    assert!(
        frames_verified > 0,
        "reader must observe at least one frame"
    );
    drop(reader);
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(&path);

    // Also verify non-8-byte-aligned slot_capacity aligns slot_stride to 8 bytes cleanly.
    let align_path = std::env::temp_dir().join(format!("rudis-rtc-align-{}.shm", Uuid::new_v4()));
    let mut align_owner =
        ShmVideoRing::create(align_path.clone(), 3, 20).expect("create unaligned-cap ring");
    let mut align_writer = ShmVideoRing::open(&align_path).expect("open unaligned-cap ring");
    for n in 0_u8..6 {
        let px = [n + 1, 0x10, 0x20, 0xFF];
        let payload = [px, px, px, px].concat();
        align_writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &payload)
            .expect("write 2x2 into cap=20 ring");
        let mut got = 0;
        align_owner
            .read_new_frames(|meta, bytes| {
                assert_eq!((meta.width, meta.height), (2, 2));
                assert_eq!(bytes, payload.as_slice());
                got += 1;
            })
            .expect("read from cap=20 ring");
        assert_eq!(got, 1);
    }
    drop(align_writer);
    drop(align_owner);
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(&align_path);
    assert!(!align_path.exists());
}

#[tokio::test]
async fn refresh_token_when_idle_returns_not_in_room() {
    let engine = LiveKitMediaEngine::new();
    let err = engine
        .refresh_token("fresh-jwt-token".to_string())
        .await
        .expect_err("refresh_token while idle must return NotInRoom");
    assert!(
        matches!(err, MediaEngineError::NotInRoom),
        "expected NotInRoom, got {err:?}"
    );
    assert_eq!(
        engine.latest_token(),
        None,
        "idle refresh_token must not mutate latest_token"
    );
}

const MOCK_WORKER_SRC: &str = r#"
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn append_line(path: &str, line: &str) {
    if path.is_empty() {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn read_cfg() -> (String, String, String, String) {
    let exe = std::env::current_exe().expect("current_exe");
    let cfg_path: PathBuf = exe.with_extension("cfg");
    let text = std::fs::read_to_string(&cfg_path).expect("read mock worker cfg");
    let mut mode = String::new();
    let mut log = String::new();
    let mut marker = String::new();
    let mut crash_cmd = String::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "mode" => mode = v.to_string(),
                "log" => log = v.to_string(),
                "marker" => marker = v.to_string(),
                "crash_cmd" => crash_cmd = v.to_string(),
                _ => {}
            }
        }
    }
    (mode, log, marker, crash_cmd)
}

fn claim_marker(marker: &str) -> bool {
    !marker.is_empty()
        && OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
            .is_ok()
}

fn run_graceful(log: &str) {
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        append_line(log, &line);
        if line.contains("\"cmd\":\"leave\"") {
            break;
        }
    }
}

fn main() {
    let (mode, log, marker, crash_cmd) = read_cfg();
    match mode.as_str() {
        "exit_after_first" => {
            let stdin = io::stdin();
            if let Some(Ok(line)) = stdin.lock().lines().next() {
                append_line(&log, &line);
            }
            drop(stdin);
            std::process::exit(1);
        }
        "crash_once_then_graceful" => {
            if claim_marker(&marker) {
                let stdin = io::stdin();
                if let Some(Ok(line)) = stdin.lock().lines().next() {
                    append_line(&log, &line);
                }
                drop(stdin);
                std::process::exit(1);
            }
            run_graceful(&log);
        }
        "crash_once_on_cmd_then_graceful" => {
            if claim_marker(&marker) {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    append_line(&log, &line);
                    if !crash_cmd.is_empty() && line.contains(&crash_cmd) {
                        std::process::exit(1);
                    }
                }
                std::process::exit(1);
            }
            run_graceful(&log);
        }
        _ => {
            run_graceful(&log);
        }
    }
}
"#;

fn compile_mock_worker_once() -> &'static Path {
    static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
    TEMPLATE
        .get_or_init(|| {
            let tag = format!("{}-{}", std::process::id(), Uuid::new_v4());
            let src_path =
                std::env::temp_dir().join(format!("rudis-mock-worker-tpl-unit-{tag}.rs"));
            let bin_path = std::env::temp_dir().join(format!(
                "rudis-mock-worker-tpl-unit-{tag}{}",
                std::env::consts::EXE_SUFFIX
            ));
            std::fs::write(&src_path, MOCK_WORKER_SRC).expect("write mock worker source");

            let rustc =
                std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
            let mut cmd = Command::new(rustc);
            cmd.args(["--edition=2024", "-C", "debuginfo=0"])
                .arg(&src_path)
                .arg("-o")
                .arg(&bin_path);
            let output = rudis_platform::run_command_output(&mut cmd, Duration::from_secs(60))
                .expect("compile mock worker template with rustc");
            let _ = std::fs::remove_file(&src_path);
            assert!(
                output.status.success(),
                "rustc failed to compile mock worker: stdout={}, stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            bin_path
        })
        .as_path()
}

struct MockWorkerCfg<'a> {
    mode: &'a str,
    log_path: &'a Path,
    marker_path: Option<&'a Path>,
    crash_cmd: Option<&'a str>,
}

struct MockWorkerGuard {
    bin_path: PathBuf,
    cfg_path: PathBuf,
    extra_paths: Vec<PathBuf>,
}

impl MockWorkerGuard {
    fn path(&self) -> PathBuf {
        self.bin_path.clone()
    }
}

impl Drop for MockWorkerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.bin_path);
        let _ = std::fs::remove_file(&self.cfg_path);
        for path in &self.extra_paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn spawn_mock_worker_instance(
    name: &str,
    cfg: MockWorkerCfg<'_>,
    extra_paths: Vec<PathBuf>,
) -> MockWorkerGuard {
    let template = compile_mock_worker_once();
    let bin_path = std::env::temp_dir().join(format!(
        "rudis-mock-{name}-{}{}",
        Uuid::new_v4(),
        std::env::consts::EXE_SUFFIX
    ));
    let cfg_path = bin_path.with_extension("cfg");
    // On Unix, hard-linking the already-closed template avoids opening `bin_path`
    // for writing in this process, preventing ETXTBSY when a concurrent test forks
    // before another thread execs its mock worker.
    #[cfg(unix)]
    if std::fs::hard_link(template, &bin_path).is_err() {
        std::fs::copy(template, &bin_path).expect("copy mock worker binary");
    }
    #[cfg(not(unix))]
    std::fs::copy(template, &bin_path).expect("copy mock worker binary");

    let mut cfg_body = format!("mode={}\nlog={}\n", cfg.mode, cfg.log_path.display());
    if let Some(marker) = cfg.marker_path {
        cfg_body.push_str(&format!("marker={}\n", marker.display()));
    }
    if let Some(crash_cmd) = cfg.crash_cmd {
        cfg_body.push_str(&format!("crash_cmd={crash_cmd}\n"));
    }
    std::fs::write(&cfg_path, cfg_body).expect("write mock worker cfg");

    MockWorkerGuard {
        bin_path,
        cfg_path,
        extra_paths,
    }
}

fn rename_with_retry(from: &Path, to: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_millis(2500);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return,
            Err(err) if std::time::Instant::now() < deadline => {
                let _ = err;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!(
                "failed to rename {} -> {}: {err}",
                from.display(),
                to.display()
            ),
        }
    }
}

#[tokio::test]
async fn worker_unexpected_exit_emits_disconnected_and_cleans_up_shm() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-crash-log-{}.jsonl", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "crash",
        MockWorkerCfg {
            mode: "exit_after_first",
            log_path: &log_path,
            marker_path: None,
            crash_cmd: None,
        },
        vec![log_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "test-jwt".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("join_room with crashing mock worker");

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for Disconnected event")
        .expect("event channel closed");
    assert_eq!(
        event,
        MediaEvent::Disconnected {
            reason: "worker_exited:code=1".to_string(),
        }
    );

    let logged = std::fs::read_to_string(&log_path).expect("read captured Join command");
    let first_line = logged.lines().next().expect("Join line logged");
    let shm_path = match decode_json_line::<WorkerCommand>(first_line).expect("decode Join") {
        WorkerCommand::Join { shm_path, .. } => PathBuf::from(shm_path),
        other => panic!("expected WorkerCommand::Join, got {other:?}"),
    };

    engine.leave_room().await.expect("leave_room after crash");
    assert!(
        !shm_path.exists(),
        "shm file must be removed after leave_room: {}",
        shm_path.display()
    );
}

#[tokio::test]
async fn worker_graceful_leave_drop_cleanup_and_serialized_joins() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-graceful-log-{}.jsonl", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "graceful",
        MockWorkerCfg {
            mode: "graceful",
            log_path: &log_path,
            marker_path: None,
            crash_cmd: None,
        },
        vec![log_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    let mut rx = engine.subscribe_events();

    let params1 = JoinParams {
        url: "wss://livekit.example.com".to_string(),
        token: "jwt-1".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        ai_noise_suppression: true,
        effective_mode: rudis_core::EffectiveNetworkMode::Normal,
        probe_pending: false,
    };
    let params2 = JoinParams {
        url: "wss://livekit.example.com".to_string(),
        token: "jwt-2".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        ai_noise_suppression: true,
        effective_mode: rudis_core::EffectiveNetworkMode::Normal,
        probe_pending: false,
    };

    // Concurrent join_room calls must be serialized by the lifecycle mutex without leaking.
    let (r1, r2) = tokio::join!(engine.join_room(params1), engine.join_room(params2));
    r1.expect("first concurrent join_room");
    r2.expect("second concurrent join_room");
    assert!(engine.is_worker_running());

    // refresh_token succeeds while a worker session is active.
    engine
        .refresh_token("jwt-refreshed".to_string())
        .await
        .expect("refresh_token while in room");
    assert_eq!(engine.latest_token().as_deref(), Some("jwt-refreshed"));

    // Dropping the engine invokes WorkerSession::Drop -> graceful Leave + wait_timeout + shm cleanup.
    drop(engine);

    // Graceful shutdown must not emit a spurious worker_exited Disconnected event.
    assert!(
        rx.try_recv().is_err(),
        "graceful shutdown must not emit spurious Disconnected event"
    );

    let logged = std::fs::read_to_string(&log_path).expect("read graceful mock worker log");
    let mut shm_paths = Vec::new();
    let mut leave_count = 0_usize;
    let mut refresh_count = 0_usize;
    for line in logged.lines() {
        match decode_json_line::<WorkerCommand>(line).expect("decode logged WorkerCommand") {
            WorkerCommand::Join { shm_path, .. } => {
                shm_paths.push(PathBuf::from(shm_path));
            }
            WorkerCommand::Leave => leave_count += 1,
            WorkerCommand::RefreshToken { .. } => refresh_count += 1,
            _ => {}
        }
    }
    assert_eq!(shm_paths.len(), 2, "expected 2 Join commands logged");
    assert_eq!(leave_count, 2, "expected 2 graceful Leave commands logged");
    assert_eq!(refresh_count, 1, "expected 1 RefreshToken command logged");
    for path in &shm_paths {
        assert!(
            !path.exists(),
            "shm file must be cleaned up on teardown/drop: {}",
            path.display()
        );
    }
}

#[test]
fn set_deafened_mutes_microphone_and_matches_media_engine_contract() {
    let engine = LiveKitMediaEngine::new();
    assert!(!engine.is_mic_muted());
    assert!(!engine.is_deafened());

    engine.set_deafened(true).expect("set_deafened(true)");
    assert!(engine.is_deafened());
    assert!(
        engine.is_mic_muted(),
        "set_deafened(true) must also mute microphone"
    );

    // Un-deafening leaves mic_muted=true (same contract as MockMediaEngine).
    engine.set_deafened(false).expect("set_deafened(false)");
    assert!(!engine.is_deafened());
    assert!(engine.is_mic_muted());

    engine.set_mic_muted(false).expect("set_mic_muted(false)");
    assert!(!engine.is_mic_muted());
}

#[tokio::test]
async fn set_deafened_before_join_sends_muted_and_deafened_to_worker() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-deafen-log-{}.jsonl", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "deafen",
        MockWorkerCfg {
            mode: "graceful",
            log_path: &log_path,
            marker_path: None,
            crash_cmd: None,
        },
        vec![log_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    engine.set_deafened(true).expect("set_deafened(true)");
    assert!(engine.is_deafened());
    assert!(engine.is_mic_muted());

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-deafen".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("join_room while deafened");

    engine.set_deafened(false).expect("undeafen in room");
    engine.set_deafened(true).expect("redeafen in room");
    assert!(engine.is_mic_muted());

    engine.leave_room().await.expect("leave_room");

    let logged = std::fs::read_to_string(&log_path).expect("read mock worker log");
    let mut saw_join_muted_deafened = false;
    let mut deafen_cmds = Vec::new();
    for line in logged.lines() {
        match decode_json_line::<WorkerCommand>(line).expect("decode WorkerCommand") {
            WorkerCommand::Join {
                mic_muted,
                deafened,
                ..
            } => {
                assert!(mic_muted, "Join must carry mic_muted=true when deafened");
                assert!(deafened, "Join must carry deafened=true");
                saw_join_muted_deafened = true;
            }
            WorkerCommand::SetDeafened { deafened } => deafen_cmds.push(deafened),
            _ => {}
        }
    }
    assert!(saw_join_muted_deafened, "expected Join command in log");
    assert_eq!(deafen_cmds, vec![false, true]);
}

#[tokio::test]
async fn c3_leave_room_resets_mic_muted_and_deafened_for_next_call() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-reset-log-{}.jsonl", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "reset-audio",
        MockWorkerCfg {
            mode: "graceful",
            log_path: &log_path,
            marker_path: None,
            crash_cmd: None,
        },
        vec![log_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-call-1".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("join call 1");

    engine.set_deafened(true).expect("deafen in call 1");
    assert!(engine.is_deafened());
    assert!(engine.is_mic_muted());

    engine.leave_room().await.expect("leave call 1");
    assert!(!engine.is_deafened(), "leave_room must reset deafened");
    assert!(!engine.is_mic_muted(), "leave_room must reset mic_muted");

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-call-2".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("join call 2");
    engine.leave_room().await.expect("leave call 2");

    let logged = std::fs::read_to_string(&log_path).expect("read mock worker log");
    let joins: Vec<(bool, bool)> = logged
        .lines()
        .filter_map(|line| match decode_json_line::<WorkerCommand>(line).ok()? {
            WorkerCommand::Join {
                mic_muted,
                deafened,
                ..
            } => Some((mic_muted, deafened)),
            _ => None,
        })
        .collect();
    assert_eq!(joins, vec![(false, false), (false, false)]);
}

#[tokio::test]
async fn c4_refresh_token_restarts_crashed_worker_with_new_token() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-restart-log-{}.jsonl", Uuid::new_v4()));
    let marker_path =
        std::env::temp_dir().join(format!("rudis-mock-restart-marker-{}", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "restart-after-crash",
        MockWorkerCfg {
            mode: "crash_once_then_graceful",
            log_path: &log_path,
            marker_path: Some(&marker_path),
            crash_cmd: None,
        },
        vec![log_path.clone(), marker_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-initial".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("initial join_room");

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for worker_exited")
        .expect("event channel closed");
    assert_eq!(
        event,
        MediaEvent::Disconnected {
            reason: "worker_exited:code=1".to_string(),
        }
    );

    engine
        .refresh_token("jwt-recovered".to_string())
        .await
        .expect("refresh_token must restart crashed worker");
    assert!(engine.is_worker_running());
    assert_eq!(engine.latest_token().as_deref(), Some("jwt-recovered"));

    engine.leave_room().await.expect("leave_room after restart");

    let logged = std::fs::read_to_string(&log_path).expect("read restart log");
    let join_tokens: Vec<String> = logged
        .lines()
        .filter_map(|line| match decode_json_line::<WorkerCommand>(line).ok()? {
            WorkerCommand::Join { token, .. } => Some(token),
            _ => None,
        })
        .collect();
    assert_eq!(
        join_tokens,
        vec!["jwt-initial".to_string(), "jwt-recovered".to_string()]
    );
}

#[tokio::test]
async fn r2_refresh_token_restart_respects_disabled_camera_and_call_state() {
    let log_path = std::env::temp_dir().join(format!(
        "rudis-mock-r2-camera-restart-log-{}.jsonl",
        Uuid::new_v4()
    ));
    let marker_path = std::env::temp_dir().join(format!(
        "rudis-mock-r2-camera-restart-marker-{}",
        Uuid::new_v4()
    ));
    let worker = spawn_mock_worker_instance(
        "r2-camera-restart",
        MockWorkerCfg {
            mode: "crash_once_on_cmd_then_graceful",
            log_path: &log_path,
            marker_path: Some(&marker_path),
            crash_cmd: Some("\"cmd\":\"set_camera_enabled\""),
        },
        vec![log_path.clone(), marker_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-initial".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: true,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("initial video join_room");

    engine.set_mic_muted(true).expect("mute mic during call");
    engine
        .set_camera_enabled(false, None)
        .expect("disable camera during video call");

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for worker_exited")
        .expect("event channel closed");
    assert_eq!(
        event,
        MediaEvent::Disconnected {
            reason: "worker_exited:code=1".to_string(),
        }
    );

    engine
        .refresh_token("jwt-recovered".to_string())
        .await
        .expect("refresh_token must restart crashed worker");
    assert!(engine.is_worker_running());

    engine.leave_room().await.expect("leave_room after restart");

    let logged = std::fs::read_to_string(&log_path).expect("read r2 restart log");
    let joins: Vec<(String, bool, bool, bool)> = logged
        .lines()
        .filter_map(|line| match decode_json_line::<WorkerCommand>(line).ok()? {
            WorkerCommand::Join {
                token,
                with_video,
                mic_muted,
                deafened,
                ..
            } => Some((token, with_video, mic_muted, deafened)),
            _ => None,
        })
        .collect();
    assert_eq!(
        joins,
        vec![
            ("jwt-initial".to_string(), true, false, false),
            ("jwt-recovered".to_string(), false, true, false),
        ],
        "worker restart must not re-enable disabled camera and must preserve mic_muted"
    );
}

#[tokio::test]
async fn c4_refresh_token_retains_active_join_after_failed_restart_and_recovers() {
    let log_path = std::env::temp_dir().join(format!(
        "rudis-mock-c4-failed-restart-log-{}.jsonl",
        Uuid::new_v4()
    ));
    let marker_path = std::env::temp_dir().join(format!(
        "rudis-mock-c4-failed-restart-marker-{}",
        Uuid::new_v4()
    ));
    let mut worker = spawn_mock_worker_instance(
        "c4-failed-restart",
        MockWorkerCfg {
            mode: "crash_once_then_graceful",
            log_path: &log_path,
            marker_path: Some(&marker_path),
            crash_cmd: None,
        },
        vec![log_path.clone(), marker_path.clone()],
    );
    let worker_bin = worker.path();
    let backup_bin = worker_bin.with_extension("bak");
    worker.extra_paths.push(backup_bin.clone());

    let engine = LiveKitMediaEngine::with_worker_binary(worker_bin.clone());
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-initial".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("initial join_room");

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for worker_exited")
        .expect("event channel closed");
    assert_eq!(
        event,
        MediaEvent::Disconnected {
            reason: "worker_exited:code=1".to_string(),
        }
    );

    // Temporarily move worker binary away so restart fails after tearing down dead worker.
    rename_with_retry(&worker_bin, &backup_bin);

    let err1 = engine
        .refresh_token("jwt-failed-1".to_string())
        .await
        .expect_err("first restart attempt must fail while worker binary is missing");
    assert!(
        matches!(err1, MediaEngineError::Unavailable(_)),
        "expected Unavailable on first failed restart, got {err1:?}"
    );

    let err2 = engine
        .refresh_token("jwt-failed-2".to_string())
        .await
        .expect_err("second restart attempt must still attempt restart, not NotInRoom");
    assert!(
        matches!(err2, MediaEngineError::Unavailable(_)),
        "subsequent refresh_token after failed restart must not return NotInRoom, got {err2:?}"
    );

    // Restore worker binary; next refresh_token must recover using preserved active_join.
    rename_with_retry(&backup_bin, &worker_bin);

    engine
        .refresh_token("jwt-recovered".to_string())
        .await
        .expect("refresh_token must recover once worker binary is available again");
    assert!(engine.is_worker_running());
    assert_eq!(engine.latest_token().as_deref(), Some("jwt-recovered"));

    engine
        .leave_room()
        .await
        .expect("leave_room after recovery");

    let logged = std::fs::read_to_string(&log_path).expect("read c4 failed restart log");
    let join_tokens: Vec<String> = logged
        .lines()
        .filter_map(|line| match decode_json_line::<WorkerCommand>(line).ok()? {
            WorkerCommand::Join { token, .. } => Some(token),
            _ => None,
        })
        .collect();
    assert_eq!(
        join_tokens,
        vec!["jwt-initial".to_string(), "jwt-recovered".to_string()]
    );
}

#[test]
fn c6_shm_video_ring_create_uses_private_permissions_and_rejects_existing() {
    let path = std::env::temp_dir().join(format!("rudis-rtc-perms-{}.shm", Uuid::new_v4()));
    let owner = ShmVideoRing::create(path.clone(), 2, 64).expect("create shm ring");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::metadata(&path)
            .expect("stat shm file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "shm file must be owner-only (0600)");
    }

    let err = ShmVideoRing::create(path.clone(), 2, 64)
        .err()
        .expect("create_new(true) must reject already-existing shm path");
    match err {
        IpcError::Io(io_err) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
        }
        other => panic!("expected IpcError::Io(AlreadyExists), got {other:?}"),
    }

    drop(owner);
    // On Windows, ShmVideoRing::drop calls remove_file before MmapMut drops (ipc.rs:792).
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(&path);
    assert!(!path.exists());
}

#[tokio::test]
async fn r2_reg_failed_enable_camera_on_crashed_worker_does_not_enable_on_restart() {
    let log_path =
        std::env::temp_dir().join(format!("rudis-mock-r2-reg-log-{}.jsonl", Uuid::new_v4()));
    let marker_path =
        std::env::temp_dir().join(format!("rudis-mock-r2-reg-marker-{}", Uuid::new_v4()));
    let worker = spawn_mock_worker_instance(
        "r2-reg",
        MockWorkerCfg {
            mode: "crash_once_then_graceful",
            log_path: &log_path,
            marker_path: Some(&marker_path),
            crash_cmd: None,
        },
        vec![log_path.clone(), marker_path.clone()],
    );

    let engine = LiveKitMediaEngine::with_worker_binary(worker.path());
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: "wss://livekit.example.com".to_string(),
            token: "jwt-initial".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("initial audio-only join_room");

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for worker_exited")
        .expect("event channel closed");
    assert_eq!(
        event,
        MediaEvent::Disconnected {
            reason: "worker_exited:code=1".to_string(),
        }
    );

    // Give the OS (especially Windows NtTerminateProcess) a brief moment to finish closing
    // the crashed worker's stdin pipe before probing IPC failure.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Enabling camera against a dead worker must fail IPC and MUST NOT set active_join.with_video=true.
    let err = engine
        .set_camera_enabled(true, None)
        .expect_err("enabling camera on dead worker must fail");
    assert!(matches!(err, MediaEngineError::OperationFailed(_)));

    engine
        .refresh_token("jwt-recovered".to_string())
        .await
        .expect("refresh_token must restart crashed worker");
    engine.leave_room().await.expect("leave_room after restart");

    let logged = std::fs::read_to_string(&log_path).expect("read r2-reg log");
    let joins: Vec<(String, bool)> = logged
        .lines()
        .filter_map(|line| match decode_json_line::<WorkerCommand>(line).ok()? {
            WorkerCommand::Join {
                token, with_video, ..
            } => Some((token, with_video)),
            _ => None,
        })
        .collect();
    assert_eq!(
        joins,
        vec![
            ("jwt-initial".to_string(), false),
            ("jwt-recovered".to_string(), false),
        ],
        "failed camera enable must not enable video on worker restart"
    );
}

#[test]
fn synthetic_tone_pcm_rms_passes_vad_and_is_phase_continuous() {
    let mut phase = 0.0_f64;
    let mut chunk1 = vec![0_i16; FRAME_SAMPLES_10MS];
    let mut chunk2 = vec![0_i16; FRAME_SAMPLES_10MS];

    fill_synthetic_tone_pcm(&mut phase, 440.0, TARGET_SAMPLE_RATE, 0.25, &mut chunk1);
    fill_synthetic_tone_pcm(&mut phase, 440.0, TARGET_SAMPLE_RATE, 0.25, &mut chunk2);

    let (rms1, db1) = compute_rms_and_db(&chunk1);
    let (rms2, db2) = compute_rms_and_db(&chunk2);
    assert!(
        (0.15..=0.20).contains(&rms1),
        "expected RMS near 0.177, got {rms1}"
    );
    assert!(
        (0.15..=0.20).contains(&rms2),
        "expected RMS near 0.177, got {rms2}"
    );
    assert!(db1 > -42.0, "expected dB > -42.0, got {db1}");
    assert!(db2 > -42.0, "expected dB > -42.0, got {db2}");

    let mut vad = VoiceGate::new(VoiceMode::Vad {
        threshold_db: -42.0,
    });
    assert!(vad.evaluate_at_ms(&chunk1, 0).transmitting);

    // Continuity across chunk boundary: max per-sample delta for 440 Hz @ 48 kHz amp 0.25 is ~472.
    let boundary_jump = (i32::from(chunk2[0]) - i32::from(chunk1[chunk1.len() - 1])).abs();
    assert!(
        boundary_jump < 600,
        "unexpected phase discontinuity across chunks: {boundary_jump}"
    );
}

#[test]
fn synthetic_color_bars_frame_generation_and_detection() {
    let (w, h) = (320_u32, 240_u32);
    let mut rgb0 = Vec::new();
    let mut rgb1 = Vec::new();
    generate_synthetic_rgb24_frame(w, h, 0, &mut rgb0);
    generate_synthetic_rgb24_frame(w, h, 1, &mut rgb1);
    assert_eq!(rgb0.len(), (w * h * 3) as usize);
    assert_ne!(rgb0, rgb1, "moving bottom marker must vary across frames");

    let mut rgba = vec![0_u8; (w * h * 4) as usize];
    assert!(rgb24_to_premul_rgba(&rgb0, w, h, &mut rgba));
    assert!(is_synthetic_color_bars_premul_rgba(w, h, &rgba));

    assert!(!is_synthetic_color_bars_premul_rgba(w, h, &[]));
    let black = vec![0_u8; (w * h * 4) as usize];
    assert!(!is_synthetic_color_bars_premul_rgba(w, h, &black));
    let short = vec![255_u8; 16];
    assert!(!is_synthetic_color_bars_premul_rgba(w, h, &short));
}

#[test]
fn worker_event_remote_audio_level_serde_and_mapping() {
    let user_id = Uuid::new_v4();
    let event = WorkerEvent::RemoteAudioLevel {
        user_id,
        level: 0.42,
    };
    let encoded = encode_json_line(&event).expect("encode RemoteAudioLevel");
    let decoded: WorkerEvent = decode_json_line(&encoded).expect("decode RemoteAudioLevel");
    assert_eq!(decoded, event);
    assert_eq!(
        decoded.into_media_event(),
        Some(MediaEvent::RemoteAudioLevel {
            user_id,
            level: 0.42,
        })
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pulse_device_filtering_dedup_legacy_migration_and_negative_cases() {
    use rudis_core::traits::MediaDevice;
    use rudis_rtc::audio::select_device_list_with_fallback;
    use rudis_rtc::pulse_linux::{
        PA_INVALID_INDEX, PULSE_SINK_PREFIX, PULSE_SOURCE_PREFIX, PulseError, RawPulseDevice,
        ResolvedPulseTarget, build_sink_devices, build_source_devices, resolve_input_target,
        resolve_output_target,
    };

    // 1. Sources: exclude monitor_of_sink != PA_INVALID_INDEX, exclude .monitor suffix,
    //    exclude empty names, preserve virtual devices (Easy Effects Source), fallback empty
    //    description to name, deduplicate identical descriptions, mark default.
    let raw_sources = vec![
        RawPulseDevice {
            name: "alsa_input.usb-Blue_Yeti-00.mono-fallback".to_string(),
            description: "Yeti Stereo Microphone Mono".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "alsa_output.pci-0000_01_00.1.hdmi-stereo.monitor".to_string(),
            description: "Monitor of AD104 HDMI".to_string(),
            monitor_of_sink: 42,
        },
        RawPulseDevice {
            name: "virtual_sink.monitor".to_string(),
            description: "Monitor by suffix".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "easyeffects_source".to_string(),
            description: "Easy Effects Source".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "alsa_input.usb-046d_C920_A.analog-stereo".to_string(),
            description: "HD Pro Webcam C920".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "alsa_input.usb-046d_C920_B.analog-stereo".to_string(),
            description: "HD Pro Webcam C920".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "raw_unnamed_source".to_string(),
            description: "   ".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "   ".to_string(),
            description: "Should be skipped".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
    ];

    let sources = build_source_devices(&raw_sources, Some("easyeffects_source"));
    assert_eq!(sources.len(), 5);
    assert_eq!(
        sources[0].id,
        format!("{PULSE_SOURCE_PREFIX}alsa_input.usb-Blue_Yeti-00.mono-fallback")
    );
    assert_eq!(sources[0].name, "Yeti Stereo Microphone Mono");
    assert!(!sources[0].is_default);

    assert_eq!(
        sources[1].id,
        format!("{PULSE_SOURCE_PREFIX}easyeffects_source")
    );
    assert_eq!(sources[1].name, "Easy Effects Source");
    assert!(sources[1].is_default);

    assert_ne!(
        sources[2].name, sources[3].name,
        "duplicate descriptions must be disambiguated"
    );
    assert!(sources[2].name.starts_with("HD Pro Webcam C920 ("));
    assert!(sources[3].name.starts_with("HD Pro Webcam C920 ("));

    assert_eq!(sources[4].name, "raw_unnamed_source");

    // 2. Sinks: keep virtual sinks, deduplicate descriptions, format pulse:sink: IDs.
    let raw_sinks = vec![
        RawPulseDevice {
            name: "alsa_output.pci-0000_01_00.1.hdmi-stereo".to_string(),
            description:
                "AD104 High Definition Audio Controller Digital Stereo (HDMI) [Mi Monitor]"
                    .to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
        RawPulseDevice {
            name: "easyeffects_sink".to_string(),
            description: "Easy Effects Sink".to_string(),
            monitor_of_sink: PA_INVALID_INDEX,
        },
    ];
    let sinks = build_sink_devices(&raw_sinks, Some("alsa_output.pci-0000_01_00.1.hdmi-stereo"));
    assert_eq!(sinks.len(), 2);
    assert_eq!(
        sinks[0].id,
        format!("{PULSE_SINK_PREFIX}alsa_output.pci-0000_01_00.1.hdmi-stereo")
    );
    assert!(sinks[0].is_default);
    assert_eq!(sinks[1].id, format!("{PULSE_SINK_PREFIX}easyeffects_sink"));
    assert_eq!(sinks[1].name, "Easy Effects Sink");
    assert!(!sinks[1].is_default);

    // 3. Target resolution & legacy migration.
    assert_eq!(resolve_input_target(None), Ok(ResolvedPulseTarget::Default));
    assert_eq!(
        resolve_input_target(Some("default")),
        Ok(ResolvedPulseTarget::Default)
    );
    assert_eq!(
        resolve_input_target(Some("pipewire")),
        Ok(ResolvedPulseTarget::Default)
    );
    assert_eq!(
        resolve_input_target(Some("pulse")),
        Ok(ResolvedPulseTarget::Default)
    );
    assert_eq!(
        resolve_input_target(Some("pulse:source:easyeffects_source")),
        Ok(ResolvedPulseTarget::Named("easyeffects_source".to_string()))
    );
    assert_eq!(
        resolve_output_target(Some("pulse:sink:easyeffects_sink")),
        Ok(ResolvedPulseTarget::Named("easyeffects_sink".to_string()))
    );
    assert_eq!(
        resolve_output_target(Some("pipewire")),
        Ok(ResolvedPulseTarget::Default)
    );

    // 4. Negative cases: empty ID, empty name after prefix, wrong prefix, unknown prefix -> DeviceNotFound.
    assert!(matches!(
        resolve_input_target(Some("")),
        Err(MediaEngineError::DeviceNotFound(_))
    ));
    assert!(matches!(
        resolve_input_target(Some("pulse:source:")),
        Err(MediaEngineError::DeviceNotFound(_))
    ));
    assert!(matches!(
        resolve_input_target(Some("pulse:sink:easyeffects_sink")),
        Err(MediaEngineError::DeviceNotFound(_))
    ));
    assert!(matches!(
        resolve_output_target(Some("pulse:source:easyeffects_source")),
        Err(MediaEngineError::DeviceNotFound(_))
    ));
    assert!(matches!(
        resolve_output_target(Some("alsa:hw:0,0")),
        Err(MediaEngineError::DeviceNotFound(_))
    ));

    // 5. Fallback behavior: Unavailable triggers fallback; empty Ok from responsive server does NOT.
    let mut fallback_called = false;
    let empty_ok = select_device_list_with_fallback(
        Ok::<Vec<MediaDevice>, PulseError>(Vec::new()),
        |e| matches!(e, PulseError::Unavailable(_)),
        MediaEngineError::from,
        || {
            fallback_called = true;
            Ok(vec![MediaDevice {
                id: "alsa_fallback".to_string(),
                name: "ALSA".to_string(),
                is_default: true,
            }])
        },
    )
    .expect("empty Ok must succeed");
    assert!(empty_ok.is_empty());
    assert!(
        !fallback_called,
        "responsive PulseAudio server with 0 devices must NOT fall back to cpal"
    );

    let fallback_used = select_device_list_with_fallback(
        Err(PulseError::Unavailable("daemon not running".to_string())),
        |e| matches!(e, PulseError::Unavailable(_)),
        MediaEngineError::from,
        || {
            fallback_called = true;
            Ok(vec![MediaDevice {
                id: "cpal_dev".to_string(),
                name: "CPAL Fallback".to_string(),
                is_default: true,
            }])
        },
    )
    .expect("Unavailable must fall back");
    assert!(fallback_called);
    assert_eq!(fallback_used.len(), 1);
    assert_eq!(fallback_used[0].id, "cpal_dev");

    // 6. A1: when PulseAudio is unavailable, opening a non-`pulse:` ID (`hw:0,0`) must fall back to CPAL.
    use rudis_rtc::audio::open_stream_with_fallback;
    use rudis_rtc::pulse_linux::resolve_target_after_connect;

    let mut cpal_opened_id: Option<String> = None;
    let primary_unavailable = resolve_target_after_connect::<(), _>(
        Err(PulseError::Unavailable("libpulse.so.0 missing".to_string())),
        || resolve_input_target(Some("hw:0,0")),
    );
    let opened = open_stream_with_fallback(
        primary_unavailable,
        |e| matches!(e, PulseError::Unavailable(_)),
        MediaEngineError::from,
        || {
            cpal_opened_id = Some("hw:0,0".to_string());
            Ok(((), ResolvedPulseTarget::Named("hw:0,0".to_string())))
        },
    );
    assert!(
        opened.is_ok(),
        "non-pulse ID must fall back to CPAL when PulseAudio is unavailable"
    );
    assert_eq!(cpal_opened_id.as_deref(), Some("hw:0,0"));
}
