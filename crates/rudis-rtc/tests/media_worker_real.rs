#![cfg(feature = "worker")]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rudis_core::traits::{
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig,
    ScreenSourceKind, VoiceMode,
};
use rudis_platform::ManagedChild;
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_SCREEN_ID, WorkerCommand, WorkerEvent, decode_json_line,
    encode_json_line,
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
}

impl RealWorkerHarness {
    fn spawn() -> Self {
        let app_root =
            std::env::temp_dir().join(format!("rudis-real-worker-root-{}", Uuid::new_v4()));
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
        let _ = std::fs::remove_dir_all(&self.app_root);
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
