use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rudis_core::traits::{
    JoinParams, MediaEngine, MediaEvent, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
    ScreenResolution, ScreenShareConfig, ScreenSourceKind, VoiceMode,
};
use rudis_platform::ManagedChild;
use rudis_proto::models::EffectiveNetworkMode;
use rudis_rtc::LiveKitMediaEngine;
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, SYNTHETIC_SCREEN_ID,
    WorkerCommand, WorkerEvent, decode_json_line, encode_json_line,
};
use uuid::Uuid;

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_rudis-media-worker");
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

struct RealWorkerHarness {
    child: ManagedChild,
    stdin: Option<ChildStdin>,
    lines_rx: mpsc::Receiver<String>,
    stdout_thread: Option<JoinHandle<()>>,
    app_root: PathBuf,
    cleanup_app_root: bool,
}

impl RealWorkerHarness {
    fn spawn() -> Self {
        let app_root =
            std::env::temp_dir().join(format!("rudis-real-worker-root-{}", Uuid::new_v4()));
        Self::spawn_with_app_root(app_root, true)
    }

    fn spawn_with_app_root(app_root: PathBuf, cleanup_app_root: bool) -> Self {
        std::fs::create_dir_all(&app_root).expect("create isolated RUDIS_APP_ROOT");

        let mut cmd = Command::new(WORKER_BIN);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("RUDIS_APP_ROOT", &app_root);

        let mut child = ManagedChild::spawn(&mut cmd).expect("spawn real rudis-media-worker");
        let stdin = child.take_stdin().expect("worker stdin piped");
        let stdout = child.take_stdout().expect("worker stdout piped");

        let (tx, rx) = mpsc::channel::<String>();
        let stdout_thread = thread::Builder::new()
            .name("rudis-real-worker-test-stdout".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn stdout reader thread");

        Self {
            child,
            stdin: Some(stdin),
            lines_rx: rx,
            stdout_thread: Some(stdout_thread),
            app_root,
            cleanup_app_root,
        }
    }

    fn recv_event(&self, timeout: Duration) -> WorkerEvent {
        let line = self
            .lines_rx
            .recv_timeout(timeout)
            .expect("timed out waiting for WorkerEvent from rudis-media-worker");
        decode_json_line::<WorkerEvent>(&line)
            .unwrap_or_else(|err| panic!("failed to decode WorkerEvent '{line}': {err}"))
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("worker stdin already closed");
        stdin
            .write_all(bytes)
            .and_then(|()| stdin.flush())
            .expect("write to rudis-media-worker stdin");
    }

    fn send_cmd(&mut self, cmd: &WorkerCommand) {
        let encoded = encode_json_line(cmd).expect("encode WorkerCommand");
        self.send_raw(encoded.as_bytes());
    }

    fn assert_running(&mut self) {
        let status = self
            .child
            .try_wait()
            .expect("try_wait on rudis-media-worker");
        assert!(
            status.is_none(),
            "rudis-media-worker exited unexpectedly: {status:?}"
        );
    }

    fn terminate(&mut self, grace_period: Duration) {
        self.child
            .terminate(grace_period)
            .expect("terminate rudis-media-worker");
        let _ = self.stdin.take();
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
    }

    fn assert_exited(&mut self) -> ExitStatus {
        self.child
            .try_wait()
            .expect("try_wait on terminated rudis-media-worker")
            .expect("expected rudis-media-worker to have exited")
    }

    fn close_stdin(&mut self) {
        let _ = self.stdin.take();
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let status = self
            .child
            .wait_timeout(timeout)
            .expect("wait_timeout on rudis-media-worker")
            .expect("timed out waiting for rudis-media-worker to exit");
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        status
    }
}

impl Drop for RealWorkerHarness {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        let _ = self.child.terminate(Duration::from_millis(500));
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if self.cleanup_app_root {
            let _ = std::fs::remove_dir_all(&self.app_root);
        }
    }
}

fn join_cmd_for_shm(shm_path: &Path) -> WorkerCommand {
    WorkerCommand::Join {
        url: "ws://127.0.0.1:1".to_string(),
        token: "test-token".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        shm_path: shm_path.to_string_lossy().into_owned(),
        voice_mode: VoiceMode::default(),
        mic_muted: false,
        deafened: false,
        input_gain: 1.0,
        master_output_volume: 1.0,
        ai_noise_suppression: true,
        effective_mode: EffectiveNetworkMode::Normal,
        probe_pending: false,
    }
}

#[test]
fn real_media_worker_ready_malformed_oversized_and_clean_leave() {
    let mut worker = RealWorkerHarness::spawn();

    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);
    worker.assert_running();

    // Malformed JSON must emit WorkerEvent::Error without crashing the worker.
    worker.send_raw(b"{not valid json\n");
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected malformed JSON error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for malformed JSON, got {other:?}"),
    }
    worker.assert_running();

    // Oversized IPC line (> MAX_IPC_LINE_BYTES) must be drained and emit Error without crashing.
    let mut oversized = vec![b'x'; MAX_IPC_LINE_BYTES + 256];
    oversized.push(b'\n');
    worker.send_raw(&oversized);
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("line exceeds"),
                "unexpected oversized line error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for oversized line, got {other:?}"),
    }
    worker.assert_running();

    // Leave must terminate cleanly with exit code 0.
    worker.send_cmd(&WorkerCommand::Leave);
    worker.close_stdin();
    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 on Leave, got {status:?}"
    );
}

#[test]
fn real_media_worker_join_shm_validation_idle_screen_share_and_clean_leave() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);

    // Join with a missing SHM ring path fails before any LiveKit network I/O and keeps worker alive.
    let missing_shm =
        std::env::temp_dir().join(format!("rudis-real-worker-missing-{}.shm", Uuid::new_v4()));
    worker.send_cmd(&WorkerCommand::Join {
        url: "ws://127.0.0.1:1".to_string(),
        token: "test-token".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        shm_path: missing_shm.to_string_lossy().into_owned(),
        voice_mode: VoiceMode::default(),
        mic_muted: false,
        deafened: false,
        input_gain: 1.0,
        master_output_volume: 1.0,
        ai_noise_suppression: true,
        effective_mode: EffectiveNetworkMode::Normal,
        probe_pending: false,
    });
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("failed to open shm video ring"),
                "unexpected missing-shm Join error: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for missing shm, got {other:?}"),
    }
    worker.assert_running();

    // Join with a corrupt SHM file also fails cleanly before LiveKit connect.
    let corrupt_shm =
        std::env::temp_dir().join(format!("rudis-real-worker-corrupt-{}.shm", Uuid::new_v4()));
    std::fs::write(&corrupt_shm, b"BAD!").expect("write corrupt shm file");
    worker.send_cmd(&WorkerCommand::Join {
        url: "ws://127.0.0.1:1".to_string(),
        token: "test-token".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        shm_path: corrupt_shm.to_string_lossy().into_owned(),
        voice_mode: VoiceMode::default(),
        mic_muted: false,
        deafened: false,
        input_gain: 1.0,
        master_output_volume: 1.0,
        ai_noise_suppression: true,
        effective_mode: EffectiveNetworkMode::Normal,
        probe_pending: false,
    });
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("failed to open shm video ring"),
                "unexpected corrupt-shm Join error: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for corrupt shm, got {other:?}"),
    }
    let _ = std::fs::remove_file(&corrupt_shm);
    worker.assert_running();

    // Runtime screen-share commands while no LiveKit ActiveCall exists must be ignored cleanly
    // without crashing (media_worker.rs requires an active Room::connect before StartScreenShare
    // publishes tracks and writes VideoSlot::LocalScreen frames to ShmVideoRing).
    worker.send_cmd(&WorkerCommand::StartScreenShare {
        config: ScreenShareConfig {
            source_id: SYNTHETIC_SCREEN_ID.to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        },
    });
    worker.send_cmd(&WorkerCommand::StopScreenShare);
    worker.send_cmd(&WorkerCommand::Leave);
    worker.close_stdin();

    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 after failed Join and idle StartScreenShare, got {status:?}"
    );
}

#[test]
fn real_media_worker_stdin_eof_exits_cleanly() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);

    worker.close_stdin();
    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 on stdin EOF, got {status:?}"
    );
}

#[test]
fn real_media_worker_kill_and_respawn_in_same_app_root() {
    let app_root =
        std::env::temp_dir().join(format!("rudis-real-worker-respawn-{}", Uuid::new_v4()));

    let mut first = RealWorkerHarness::spawn_with_app_root(app_root.clone(), false);
    assert_eq!(first.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);
    first.assert_running();

    // Terminate the live worker while stdin is still open to exercise process-tree kill.
    first.terminate(Duration::from_secs(2));
    let killed_status = first.assert_exited();
    assert!(
        !killed_status.success(),
        "expected non-zero/signal exit status after terminate(), got {killed_status:?}"
    );
    drop(first);

    // Respawning in the same RUDIS_APP_ROOT must emit Ready, handle commands, and exit cleanly.
    let mut second = RealWorkerHarness::spawn_with_app_root(app_root, true);
    assert_eq!(second.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);
    second.assert_running();

    let missing_shm =
        std::env::temp_dir().join(format!("rudis-real-worker-respawn-{}.shm", Uuid::new_v4()));
    second.send_cmd(&join_cmd_for_shm(&missing_shm));
    match second.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("failed to open shm video ring"),
                "unexpected respawned Join error: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error from respawned worker, got {other:?}"),
    }
    second.assert_running();

    second.send_cmd(&WorkerCommand::Leave);
    second.close_stdin();
    let status = second.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 from respawned worker on Leave, got {status:?}"
    );
}

#[test]
fn real_media_worker_unknown_tag_burst_and_non_utf8_ipc_then_leave() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);

    // Valid JSON with wrong tag field (`type` instead of `cmd`).
    worker.send_raw(b"{\"type\":\"UnknownFutureCmd\"}\n");
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected unknown-tag error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for unknown tag, got {other:?}"),
    }
    worker.assert_running();

    // Valid JSON with unknown `cmd` variant.
    worker.send_raw(b"{\"cmd\":\"unknown_future_cmd\"}\n");
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected unknown-cmd error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for unknown cmd variant, got {other:?}"),
    }
    worker.assert_running();

    // Non-UTF-8 IPC line must emit WorkerEvent::Error without crashing.
    worker.send_raw(b"\xff\xfe\n");
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected non-utf8 error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for non-utf8 line, got {other:?}"),
    }
    worker.assert_running();

    // Burst IPC: two invalid lines written in a single write_all must emit two Error events.
    worker.send_raw(b"{\"type\":\"UnknownFutureCmd\"}\n{\"cmd\":\"burst_second_unknown\"}\n");
    for idx in 0..2 {
        match worker.recv_event(EVENT_TIMEOUT) {
            WorkerEvent::Error { message } => {
                assert!(
                    message.contains("invalid IPC command"),
                    "unexpected burst error #{idx}: {message}"
                );
            }
            other => panic!("expected burst WorkerEvent::Error #{idx}, got {other:?}"),
        }
    }
    worker.assert_running();

    // Burst IPC: valid pre-join command + invalid probe in one write_all.
    let mut mixed_burst = encode_json_line(&WorkerCommand::SetMicMuted { muted: true })
        .expect("encode SetMicMuted")
        .into_bytes();
    mixed_burst.extend_from_slice(b"{\"cmd\":\"post_burst_probe\"}\n");
    worker.send_raw(&mixed_burst);
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected mixed-burst probe error: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for mixed-burst probe, got {other:?}"),
    }
    worker.assert_running();

    // Burst IPC: two valid commands (SetDeafened + Leave) in one write_all.
    let mut leave_burst = encode_json_line(&WorkerCommand::SetDeafened { deafened: false })
        .expect("encode SetDeafened")
        .into_bytes();
    leave_burst.extend_from_slice(
        encode_json_line(&WorkerCommand::Leave)
            .expect("encode Leave")
            .as_bytes(),
    );
    worker.send_raw(&leave_burst);
    worker.close_stdin();

    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 after burst Leave, got {status:?}"
    );
}

#[test]
fn real_media_worker_truncated_line_without_newline_before_eof() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);

    // Partial JSON line with no trailing '\n' followed immediately by stdin EOF.
    worker.send_raw(b"{\"cmd\":\"set_mic_muted\"");
    worker.close_stdin();

    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::Error { message } => {
            assert!(
                message.contains("invalid IPC command"),
                "unexpected truncated-line error message: {message}"
            );
        }
        other => panic!("expected WorkerEvent::Error for truncated line before EOF, got {other:?}"),
    }

    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 after truncated line + EOF, got {status:?}"
    );
}

#[test]
fn real_media_worker_pre_join_commands_keep_worker_alive_and_responsive() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(EVENT_TIMEOUT), WorkerEvent::Ready);

    // Before Join, active_call is None in media_worker.rs, so call-scoped runtime commands are
    // skipped without panicking or emitting spurious events.
    worker.send_cmd(&WorkerCommand::SetMicMuted { muted: true });
    worker.send_cmd(&WorkerCommand::SetDeafened { deafened: true });
    worker.send_cmd(&WorkerCommand::SetAudioInput { device_id: None });
    worker.send_cmd(&WorkerCommand::ForcePttRelease);
    worker.send_cmd(&WorkerCommand::RefreshToken {
        token: "pre-join-token".to_string(),
    });

    // ListScreenSources does not require an active call and must emit ScreenSourcesUpdated even
    // before Join (video/audio lists may be empty on headless CI). Receiving ScreenSourcesUpdated
    // first also proves the preceding call-scoped commands emitted no spurious events.
    worker.send_cmd(&WorkerCommand::ListScreenSources);
    match worker.recv_event(EVENT_TIMEOUT) {
        WorkerEvent::ScreenSourcesUpdated { .. } => {}
        other => panic!(
            "expected WorkerEvent::ScreenSourcesUpdated for pre-join ListScreenSources, got {other:?}"
        ),
    }
    worker.assert_running();

    // Follow with a Join sentinel on the same FIFO command channel to confirm the worker stays
    // responsive. If ListScreenSources also emitted a platform video-enumeration Error (e.g. on
    // headless macOS without Screen Recording permission), allow that single Error before the
    // missing-SHM Join Error.
    let missing_shm =
        std::env::temp_dir().join(format!("rudis-real-worker-prejoin-{}.shm", Uuid::new_v4()));
    worker.send_cmd(&join_cmd_for_shm(&missing_shm));
    let mut saw_join_error = false;
    for _ in 0..2 {
        match worker.recv_event(EVENT_TIMEOUT) {
            WorkerEvent::Error { message } if message.contains("failed to open shm video ring") => {
                saw_join_error = true;
                break;
            }
            WorkerEvent::Error { .. } => {}
            other => panic!(
                "expected Join WorkerEvent::Error after pre-join ListScreenSources, got {other:?}"
            ),
        }
    }
    assert!(
        saw_join_error,
        "did not receive missing-shm Join WorkerEvent::Error after pre-join ListScreenSources"
    );
    worker.assert_running();

    worker.send_cmd(&WorkerCommand::Leave);
    worker.close_stdin();
    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 after pre-join commands and Leave, got {status:?}"
    );
}

#[test]
fn device_enumeration_graceful_and_dormant_without_hardware() {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("rudis-device-enum-test".to_string())
        .spawn(move || {
            let engine = LiveKitMediaEngine::new();
            assert!(!engine.is_worker_running());

            let _ = engine.list_audio_inputs();
            let _ = engine.list_audio_outputs();
            let _ = engine.list_cameras();
            assert!(
                !engine.is_worker_running(),
                "device enumeration must keep LiveKitMediaEngine dormant"
            );

            let _ = rudis_rtc::audio::list_audio_inputs();
            let _ = rudis_rtc::audio::list_audio_outputs();
            let _ = rudis_rtc::video::list_cameras();

            let _ = tx.send(());
        })
        .expect("spawn device enumeration thread");

    rx.recv_timeout(Duration::from_secs(15))
        .expect("device enumeration hung or panicked on this runner");
    handle.join().expect("device enumeration thread panicked");
}

#[tokio::test]
async fn real_media_worker_failed_audio_input_switch_does_not_confirm_bad_device() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Bind a local listener that drains the HTTP request and rejects the upgrade with 401 so
    // LiveKit fails fast without retry on Windows/macOS/Linux and Winsock does not emit TCP RST.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local rejecting listener");
    let reject_addr = listener.local_addr().expect("listener local_addr");
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let accepted_connections_task = Arc::clone(&accepted_connections);
    let reject_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted_connections_task.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_millis(500), async {
                    let mut req_buf = Vec::with_capacity(1024);
                    let mut chunk = [0u8; 1024];
                    while req_buf.len() < 8192 {
                        let max_read = chunk.len().min(8192 - req_buf.len());
                        match stream.read(&mut chunk[..max_read]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                req_buf.extend_from_slice(&chunk[..n]);
                                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                })
                .await;

                let _ = stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;

                let _ = tokio::time::timeout(Duration::from_millis(200), async {
                    let mut drain_buf = [0u8; 256];
                    while let Ok(n) = stream.read(&mut drain_buf).await {
                        if n == 0 {
                            break;
                        }
                    }
                })
                .await;
            });
        }
    });

    let engine = LiveKitMediaEngine::with_worker_binary(PathBuf::from(WORKER_BIN));
    let mut rx = engine.subscribe_events();

    engine
        .join_room(JoinParams {
            url: format!("ws://{reject_addr}"),
            token: "test-token".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: Some(SYNTHETIC_AUDIO_INPUT_ID.to_string()),
            audio_out: Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        })
        .await
        .expect("join_room spawns real rudis-media-worker");

    // Wait for the unreachable LiveKit URL error so we know the real worker processed Join and
    // stayed alive.
    let join_error_timeout = EVENT_TIMEOUT.max(Duration::from_secs(20));
    let deadline = tokio::time::Instant::now() + join_error_timeout;
    let mut saw_join_error = false;
    let mut seen_events: Vec<String> = Vec::new();
    while !saw_join_error {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out after {join_error_timeout:?} waiting for unreachable LiveKit Join error from real worker \
                 (accepted_connections={}, worker_running={}, seen_events={seen_events:?})",
                accepted_connections.load(Ordering::Relaxed),
                engine.is_worker_running(),
            );
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(MediaEvent::Error(_))) => {
                saw_join_error = true;
            }
            Ok(Ok(MediaEvent::Disconnected { reason })) => {
                panic!(
                    "received unexpected MediaEvent::Disconnected {{ reason: {reason:?} }} while waiting for Join error \
                     (accepted_connections={}, worker_running={}, seen_events={seen_events:?})",
                    accepted_connections.load(Ordering::Relaxed),
                    engine.is_worker_running(),
                );
            }
            Ok(Ok(other)) => {
                seen_events.push(format!("{other:?}"));
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                seen_events.push(format!("Lagged({n})"));
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                panic!(
                    "media event channel closed while waiting for Join error \
                     (accepted_connections={}, worker_running={}, seen_events={seen_events:?})",
                    accepted_connections.load(Ordering::Relaxed),
                    engine.is_worker_running(),
                );
            }
            Err(_) => {
                panic!(
                    "timed out after {join_error_timeout:?} waiting for unreachable LiveKit Join error from real worker \
                     (accepted_connections={}, worker_running={}, seen_events={seen_events:?})",
                    accepted_connections.load(Ordering::Relaxed),
                    engine.is_worker_running(),
                );
            }
        }
    }
    assert!(
        engine.is_worker_running(),
        "real rudis-media-worker must stay alive after failed Join"
    );

    // Forwarding a non-existent device to the live worker must not eagerly confirm the switch.
    engine
        .set_audio_input(Some("no-such-device-evo".to_string()))
        .expect("forward SetAudioInput(no-such-device-evo) to real worker");
    engine
        .set_audio_output(Some("no-such-device-evo".to_string()))
        .expect("forward SetAudioOutput(no-such-device-evo) to real worker");

    let quiet_deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while tokio::time::Instant::now() < quiet_deadline {
        let remaining = quiet_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(MediaEvent::AudioInputSwitched(id))) => {
                panic!(
                    "unexpected AudioInputSwitched({id:?}) for unconfirmed/failing real worker switch"
                );
            }
            Ok(Ok(MediaEvent::AudioOutputSwitched(id))) => {
                panic!(
                    "unexpected AudioOutputSwitched({id:?}) for unconfirmed/failing real worker switch"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        engine.is_worker_running(),
        "real rudis-media-worker must remain running after bad audio device switch"
    );

    engine
        .leave_room()
        .await
        .expect("leave_room shuts down real worker");
    assert!(!engine.is_worker_running());
    reject_task.abort();
}
