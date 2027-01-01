#![cfg(feature = "worker")]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rudis_core::traits::{
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig,
    ScreenSourceKind,
};
use rudis_platform::ManagedChild;
use rudis_rtc::ipc::{WorkerCommand, WorkerEvent, decode_json_line, encode_json_line};
use rudis_rtc::screen_capture::{
    list_video_sources, open_capture_session, rgba_to_i420, scale_rgba_fit, target_bounding_box,
};
use uuid::Uuid;

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_rudis-media-worker");
const IPC_TIMEOUT: Duration = Duration::from_secs(5);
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
            std::env::temp_dir().join(format!("rudis-evo-screen-worker-{}", Uuid::new_v4()));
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
            .name("rudis-evo-worker-stdout".to_string())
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

    fn send_cmd(&mut self, cmd: &WorkerCommand) {
        let encoded = encode_json_line(cmd).expect("encode WorkerCommand");
        let stdin = self.stdin.as_mut().expect("worker stdin already closed");
        stdin
            .write_all(encoded.as_bytes())
            .and_then(|()| stdin.flush())
            .expect("write to rudis-media-worker stdin");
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

fn wait_for_screen_sources_updated(worker: &RealWorkerHarness, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for ScreenSourcesUpdated");
        match worker.recv_event(remaining) {
            WorkerEvent::ScreenSourcesUpdated { video, audio } => {
                for src in &video {
                    assert!(!src.id.is_empty(), "video source id must be non-empty");
                }
                for src in &audio {
                    assert!(!src.id.is_empty(), "audio source id must be non-empty");
                }
                return;
            }
            // Platform video enumeration on headless runners (e.g. macOS without Screen
            // Recording TCC permission) may emit a trailing Error alongside ScreenSourcesUpdated,
            // and StartScreenShare without an active call may emit Error/ScreenShareStopped.
            WorkerEvent::Error { .. } | WorkerEvent::ScreenShareStopped { .. } => {}
            other => {
                panic!("unexpected WorkerEvent while awaiting ScreenSourcesUpdated: {other:?}")
            }
        }
    }
}

fn make_test_rgba_pattern(width: u32, height: u32) -> Vec<u8> {
    let mut buf = vec![0_u8; (width as usize) * (height as usize) * 4];
    for (idx, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = idx % (width as usize);
        let y = idx / (width as usize);
        px[0] = ((x * 255) / (width as usize).max(1)) as u8;
        px[1] = ((y * 255) / (height as usize).max(1)) as u8;
        px[2] = ((x ^ y) & 0xFF) as u8;
        px[3] = 255;
    }
    buf
}

#[test]
fn real_media_worker_screen_share_ipc_lifecycle_is_resilient() {
    let mut worker = RealWorkerHarness::spawn();
    assert_eq!(worker.recv_event(IPC_TIMEOUT), WorkerEvent::Ready);
    worker.assert_running();

    // 1. ListScreenSources must finish within 5s without hanging or panicking.
    let started = Instant::now();
    worker.send_cmd(&WorkerCommand::ListScreenSources);
    wait_for_screen_sources_updated(&worker, IPC_TIMEOUT);
    assert!(
        started.elapsed() < IPC_TIMEOUT,
        "ListScreenSources exceeded 5s budget: {:?}",
        started.elapsed()
    );
    worker.assert_running();

    // 2. StartScreenShare with an invalid source_id while no call is active, followed by
    //    UpdateScreenShare and StopScreenShare on an inactive share, must keep the worker alive.
    worker.send_cmd(&WorkerCommand::StartScreenShare {
        config: ScreenShareConfig {
            source_id: "invalid:source:nonexistent-999".to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        },
    });
    worker.send_cmd(&WorkerCommand::UpdateScreenShare {
        resolution: ScreenResolution::P1080,
        fps: ScreenFrameRate::Fps60,
        content_type: ScreenContentType::Clarity,
        audio_mode: ScreenAudioMode::System,
    });
    worker.send_cmd(&WorkerCommand::StopScreenShare);
    worker.assert_running();

    // 3. Subsequent ListScreenSources proves the worker remained alive and responsive.
    let ping_started = Instant::now();
    worker.send_cmd(&WorkerCommand::ListScreenSources);
    wait_for_screen_sources_updated(&worker, IPC_TIMEOUT);
    assert!(
        ping_started.elapsed() < IPC_TIMEOUT,
        "follow-up ListScreenSources exceeded 5s budget: {:?}",
        ping_started.elapsed()
    );
    worker.assert_running();

    // 4. Clean Leave shutdown.
    worker.send_cmd(&WorkerCommand::Leave);
    worker.close_stdin();
    let status = worker.wait_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "expected clean exit code 0 on Leave, got {status:?}"
    );
}

#[test]
fn screen_share_scale_and_i420_pipeline_real_presets() {
    let cases = [
        ("1080p->720p", 1920_u32, 1080_u32, ScreenResolution::P720),
        ("1440p->1080p", 2560_u32, 1440_u32, ScreenResolution::P1080),
        ("4K->1080p", 3840_u32, 2160_u32, ScreenResolution::P1080),
        (
            "odd-1365x767->720p",
            1365_u32,
            767_u32,
            ScreenResolution::P720,
        ),
        (
            "odd-801x601->1080p",
            801_u32,
            601_u32,
            ScreenResolution::P1080,
        ),
        (
            "odd-333x199->720p",
            333_u32,
            199_u32,
            ScreenResolution::P720,
        ),
    ];

    let mut scaled = Vec::new();
    let mut y_plane = Vec::new();
    let mut u_plane = Vec::new();
    let mut v_plane = Vec::new();

    for (label, src_w, src_h, preset) in cases {
        let (max_w, max_h) = target_bounding_box(preset);
        let src = make_test_rgba_pattern(src_w, src_h);

        let (dst_w, dst_h) = scale_rgba_fit(&src, src_w, src_h, max_w, max_h, &mut scaled)
            .unwrap_or_else(|| panic!("{label}: scale_rgba_fit returned None"));

        assert!(dst_w > 0 && dst_h > 0, "{label}: output dims must be > 0");
        assert_eq!(dst_w % 2, 0, "{label}: output width {dst_w} must be even");
        assert_eq!(dst_h % 2, 0, "{label}: output height {dst_h} must be even");
        assert!(
            dst_w <= max_w && dst_h <= max_h,
            "{label}: output {dst_w}x{dst_h} exceeds {max_w}x{max_h}"
        );
        assert_eq!(
            scaled.len(),
            (dst_w as usize) * (dst_h as usize) * 4,
            "{label}: scaled RGBA buffer length mismatch"
        );

        let converted = rgba_to_i420(
            &scaled,
            dst_w,
            dst_h,
            &mut y_plane,
            &mut u_plane,
            &mut v_plane,
        );
        assert!(
            converted,
            "{label}: rgba_to_i420 failed for {dst_w}x{dst_h}"
        );

        let expected_y = (dst_w as usize) * (dst_h as usize);
        let expected_c = ((dst_w / 2) as usize) * ((dst_h / 2) as usize);
        assert_eq!(y_plane.len(), expected_y, "{label}: Y plane size mismatch");
        assert_eq!(u_plane.len(), expected_c, "{label}: U plane size mismatch");
        assert_eq!(v_plane.len(), expected_c, "{label}: V plane size mismatch");
        assert!(
            y_plane.iter().any(|&v| v > 16),
            "{label}: Y plane must contain non-black luma samples"
        );
        assert!(
            u_plane.iter().any(|&v| v != 128) || v_plane.iter().any(|&v| v != 128),
            "{label}: chroma planes must reflect color gradient"
        );
    }
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;
    use rudis_rtc::screen_capture::{LinuxDisplayBackend, detect_linux_backend, linux_x11};

    const WRAPPED_PW_SYMBOLS: [&str; 12] = [
        "__wrap_pw_init",
        "__wrap_pw_context_new",
        "__wrap_pw_context_destroy",
        "__wrap_pw_context_connect_fd",
        "__wrap_pw_core_disconnect",
        "__wrap_pw_stream_new",
        "__wrap_pw_stream_destroy",
        "__wrap_pw_stream_connect",
        "__wrap_pw_stream_add_listener",
        "__wrap_pw_stream_update_params",
        "__wrap_pw_stream_dequeue_buffer",
        "__wrap_pw_stream_queue_buffer",
    ];

    #[test]
    fn linux_x11_xvfb_list_capture_and_stop() {
        let has_display = std::env::var("DISPLAY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if !has_display {
            eprintln!("skipping linux_x11_xvfb_list_capture_and_stop: DISPLAY is not set");
            return;
        }

        let sources = if detect_linux_backend() == LinuxDisplayBackend::X11 {
            list_video_sources().expect("list_video_sources failed under X11 DISPLAY")
        } else {
            linux_x11::list_video_sources()
                .expect("linux_x11::list_video_sources failed with DISPLAY set")
        };

        let monitor = sources
            .iter()
            .find(|s| s.id.starts_with(linux_x11::X11_MONITOR_PREFIX))
            .unwrap_or_else(|| {
                panic!("expected at least one x11:monitor:* source under DISPLAY, got {sources:?}")
            });

        let config = ScreenShareConfig {
            source_id: monitor.id.clone(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        };
        let mut session = open_capture_session(&config)
            .unwrap_or_else(|err| panic!("failed to open X11 monitor '{}': {err}", monitor.id));

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut captured = None;
        while Instant::now() < deadline {
            match session.next_video_frame(Duration::from_millis(250)) {
                Ok(Some(frame)) => {
                    captured = Some(frame);
                    break;
                }
                Ok(None) => {}
                Err(err) => panic!("X11 next_video_frame returned error: {err}"),
            }
        }

        let frame = captured.expect("did not receive a video frame from X11 monitor within 5s");
        assert!(
            frame.width > 0 && frame.height > 0,
            "frame dims must be > 0"
        );
        assert_eq!(frame.width % 2, 0, "frame width must be even");
        assert_eq!(frame.height % 2, 0, "frame height must be even");
        assert!(
            !frame.rgba.is_empty(),
            "frame rgba payload must be non-empty"
        );
        assert_eq!(
            frame.rgba.len(),
            (frame.width as usize) * (frame.height as usize) * 4,
            "frame rgba length must match width*height*4"
        );

        let mut y = Vec::new();
        let mut u = Vec::new();
        let mut v = Vec::new();
        assert!(
            rgba_to_i420(
                &frame.rgba,
                frame.width,
                frame.height,
                &mut y,
                &mut u,
                &mut v
            ),
            "rgba_to_i420 failed on captured X11 frame"
        );

        let stop_started = Instant::now();
        session.stop();
        assert!(
            stop_started.elapsed() < Duration::from_secs(5),
            "X11 session.stop() took too long: {:?}",
            stop_started.elapsed()
        );
    }

    #[test]
    fn linux_open_capture_session_rejects_invalid_sources() {
        let invalid_cases = [
            ("x11:monitor:nonexistent-999", ScreenSourceKind::Monitor),
            ("wayland:invalid", ScreenSourceKind::Portal),
            ("", ScreenSourceKind::Monitor),
        ];

        for (source_id, source_kind) in invalid_cases {
            let cfg = ScreenShareConfig {
                source_id: source_id.to_string(),
                source_kind,
                resolution: ScreenResolution::P720,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Smoothness,
                audio_mode: ScreenAudioMode::None,
            };
            let result = open_capture_session(&cfg);
            assert!(
                result.is_err(),
                "expected Err for invalid Linux source_id '{source_id}'"
            );
        }
    }

    #[test]
    fn linux_media_worker_pipewire_wrap_symbols_resolved() {
        let mut cmd = Command::new("nm");
        cmd.arg("-u").arg(WORKER_BIN);

        let output = match rudis_platform::run_command_output(&mut cmd, Duration::from_secs(10)) {
            Ok(output) => output,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!(
                    "skipping linux_media_worker_pipewire_wrap_symbols_resolved: nm not found"
                );
                return;
            }
            Err(err) => panic!("failed to run nm -u on {WORKER_BIN}: {err}"),
        };

        assert!(
            output.status.success(),
            "nm -u {WORKER_BIN} failed with {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut unresolved = Vec::new();
        for line in stdout.lines() {
            let Some(sym) = line.split_whitespace().last() else {
                continue;
            };
            let base_sym = sym.split('@').next().unwrap_or(sym);
            if WRAPPED_PW_SYMBOLS.contains(&base_sym) {
                unresolved.push(line.trim().to_string());
            }
        }

        assert!(
            unresolved.is_empty(),
            "rudis-media-worker has unresolved __wrap_pw_* symbols (LTO/whole-archive regression): {unresolved:?}"
        );
    }
}

#[cfg(target_os = "windows")]
mod windows_tests {
    use super::*;
    use rudis_core::traits::MediaEngineError;
    use rudis_rtc::screen_capture::list_audio_app_sources;

    #[test]
    fn windows_list_sources_graceful_and_excludes_self_pid() {
        let self_pid = std::process::id();

        let video_started = Instant::now();
        let video_sources = list_video_sources().expect("Windows list_video_sources failed");
        assert!(
            video_started.elapsed() < Duration::from_secs(5),
            "list_video_sources exceeded 5s: {:?}",
            video_started.elapsed()
        );
        for src in &video_sources {
            assert!(!src.id.is_empty(), "video source id must be non-empty");
            assert_ne!(
                src.pid,
                Some(self_pid),
                "self PID must be excluded from Windows video sources"
            );
        }

        let audio_started = Instant::now();
        let audio_sources =
            list_audio_app_sources().expect("Windows list_audio_app_sources failed");
        assert!(
            audio_started.elapsed() < Duration::from_secs(5),
            "list_audio_app_sources exceeded 5s: {:?}",
            audio_started.elapsed()
        );
        for src in &audio_sources {
            assert!(!src.id.is_empty(), "audio app source id must be non-empty");
            assert_ne!(
                src.pid,
                Some(self_pid),
                "self PID must be excluded from Windows audio app sources"
            );
        }
    }

    #[test]
    fn windows_open_capture_session_rejects_invalid_sources() {
        let invalid_cases = [
            ("win:monitor:999999", ScreenSourceKind::Monitor),
            ("win:monitor:-1", ScreenSourceKind::Monitor),
            ("win:monitor:0", ScreenSourceKind::Monitor),
            ("win:window:-1", ScreenSourceKind::Window),
            ("win:window:0", ScreenSourceKind::Window),
            ("monitor:-1", ScreenSourceKind::Monitor),
            ("monitor:0", ScreenSourceKind::Monitor),
            ("window:-1", ScreenSourceKind::Window),
            ("window:0", ScreenSourceKind::Window),
            ("", ScreenSourceKind::Monitor),
        ];

        for (source_id, source_kind) in invalid_cases {
            let cfg = ScreenShareConfig {
                source_id: source_id.to_string(),
                source_kind,
                resolution: ScreenResolution::P720,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Smoothness,
                audio_mode: ScreenAudioMode::None,
            };
            match open_capture_session(&cfg) {
                Err(MediaEngineError::InvalidArgument(_)) => {}
                Ok(_) => panic!(
                    "expected InvalidArgument for invalid Windows source_id '{source_id}', got Ok"
                ),
                Err(other) => panic!(
                    "expected InvalidArgument for invalid Windows source_id '{source_id}', got Err({other:?})"
                ),
            }
        }
    }

    #[test]
    fn windows_monitor_capture_probe_does_not_hang_or_panic() {
        let sources = list_video_sources().expect("Windows list_video_sources failed");
        let monitor = sources
            .into_iter()
            .find(|s| s.kind == ScreenSourceKind::Monitor)
            .expect("expected at least one Monitor source from Windows list_video_sources");

        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("rudis-win-capture-probe".to_string())
            .spawn(move || {
                let cfg = ScreenShareConfig {
                    source_id: monitor.id.clone(),
                    source_kind: ScreenSourceKind::Monitor,
                    resolution: ScreenResolution::P720,
                    fps: ScreenFrameRate::Fps30,
                    content_type: ScreenContentType::Smoothness,
                    audio_mode: ScreenAudioMode::None,
                };
                match open_capture_session(&cfg) {
                    Ok(mut session) => {
                        match session.next_video_frame(Duration::from_secs(2)) {
                            Ok(Some(frame)) => {
                                assert!(frame.width > 0 && frame.height > 0);
                                assert_eq!(frame.width % 2, 0);
                                assert_eq!(frame.height % 2, 0);
                                assert_eq!(
                                    frame.rgba.len(),
                                    (frame.width as usize) * (frame.height as usize) * 4
                                );
                            }
                            Ok(None) => {}
                            Err(err) => {
                                assert!(
                                    !err.to_string().trim().is_empty(),
                                    "Windows next_video_frame error must be non-empty"
                                );
                            }
                        }
                        session.stop();
                    }
                    Err(MediaEngineError::OperationFailed(msg))
                    | Err(MediaEngineError::Unavailable(msg)) => {
                        assert!(
                            !msg.trim().is_empty(),
                            "Windows monitor open error must be non-empty"
                        );
                    }
                    Err(other) => {
                        panic!(
                            "unexpected error opening real Windows monitor '{}': {other:?}",
                            monitor.id
                        );
                    }
                }
                let _ = tx.send(());
            })
            .expect("spawn Windows capture probe thread");

        rx.recv_timeout(Duration::from_secs(5))
            .expect("Windows monitor capture probe hung beyond 5s");
        handle
            .join()
            .expect("Windows monitor capture probe thread panicked");
    }
}

#[cfg(target_os = "macos")]
mod macos_tests {
    use super::*;
    use rudis_core::traits::MediaEngineError;
    use rudis_rtc::screen_capture::list_audio_app_sources;

    #[test]
    fn macos_list_sources_valid_or_tcc_error_within_timeout() {
        let video_started = Instant::now();
        let video_res = list_video_sources();
        assert!(
            video_started.elapsed() < Duration::from_secs(5),
            "macOS list_video_sources exceeded 5s: {:?}",
            video_started.elapsed()
        );
        match video_res {
            Ok(sources) => {
                for src in &sources {
                    assert!(
                        !src.id.is_empty(),
                        "macOS video source id must be non-empty"
                    );
                }
            }
            Err(err) => {
                assert!(
                    !err.to_string().is_empty(),
                    "macOS list_video_sources error must be non-empty"
                );
            }
        }

        let audio_started = Instant::now();
        let audio_res = list_audio_app_sources();
        assert!(
            audio_started.elapsed() < Duration::from_secs(5),
            "macOS list_audio_app_sources exceeded 5s: {:?}",
            audio_started.elapsed()
        );
        match audio_res {
            Ok(sources) => {
                for src in &sources {
                    assert!(
                        !src.id.is_empty(),
                        "macOS audio source id must be non-empty"
                    );
                }
            }
            Err(err) => {
                assert!(
                    !err.to_string().is_empty(),
                    "macOS list_audio_app_sources error must be non-empty"
                );
            }
        }
    }

    #[test]
    fn macos_open_capture_session_rejects_invalid_sources() {
        let invalid_cases = [
            ("mac:display:999999", ScreenSourceKind::Monitor),
            ("", ScreenSourceKind::Monitor),
            ("macos:display:0", ScreenSourceKind::Monitor),
            ("macos:display:notanumber", ScreenSourceKind::Monitor),
            ("macos:window:0", ScreenSourceKind::Window),
            ("macos:window:notanumber", ScreenSourceKind::Window),
            ("macos:display:1", ScreenSourceKind::Window),
            ("macos:window:1", ScreenSourceKind::Monitor),
        ];

        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("rudis-macos-invalid-source".to_string())
            .spawn(move || {
                for (source_id, source_kind) in invalid_cases {
                    let cfg = ScreenShareConfig {
                        source_id: source_id.to_string(),
                        source_kind,
                        resolution: ScreenResolution::P720,
                        fps: ScreenFrameRate::Fps30,
                        content_type: ScreenContentType::Smoothness,
                        audio_mode: ScreenAudioMode::None,
                    };
                    match open_capture_session(&cfg) {
                        Err(MediaEngineError::InvalidArgument(_)) => {}
                        Ok(_) => panic!(
                            "expected InvalidArgument for invalid macOS source_id '{source_id}', got Ok"
                        ),
                        Err(other) => panic!(
                            "expected InvalidArgument for invalid macOS source_id '{source_id}', got Err({other:?})"
                        ),
                    }
                }
                let _ = tx.send(());
            })
            .expect("spawn macOS invalid source test thread");

        rx.recv_timeout(Duration::from_secs(10))
            .expect("macOS invalid source check hung beyond 10s");
        handle
            .join()
            .expect("macOS invalid source test thread panicked");
    }
}

#[test]
#[ignore = "requires a real GPU/display and explicit RUDIS_GPU_SMOKE=1 opt-in"]
fn real_gpu_and_display_screen_share_smoke() {
    if std::env::var("RUDIS_GPU_SMOKE").as_deref() != Ok("1") {
        eprintln!("skipping real_gpu_and_display_screen_share_smoke: set RUDIS_GPU_SMOKE=1 to run");
        return;
    }

    let sources = list_video_sources().expect("list_video_sources failed in GPU smoke test");
    let monitor = sources
        .into_iter()
        .find(|s| s.kind == ScreenSourceKind::Monitor)
        .expect("expected at least one real Monitor source when RUDIS_GPU_SMOKE=1");

    let cfg = ScreenShareConfig {
        source_id: monitor.id.clone(),
        source_kind: ScreenSourceKind::Monitor,
        resolution: ScreenResolution::P1080,
        fps: ScreenFrameRate::Fps30,
        content_type: ScreenContentType::Smoothness,
        audio_mode: ScreenAudioMode::None,
    };
    let mut session = open_capture_session(&cfg)
        .unwrap_or_else(|err| panic!("failed to open monitor '{}': {err}", monitor.id));

    let mut frames_read = 0_u32;
    let deadline = Instant::now() + Duration::from_secs(10);
    while frames_read < 5 && Instant::now() < deadline {
        match session.next_video_frame(Duration::from_millis(500)) {
            Ok(Some(frame)) => {
                assert!(frame.width > 0 && frame.height > 0);
                assert_eq!(frame.width % 2, 0);
                assert_eq!(frame.height % 2, 0);
                assert_eq!(
                    frame.rgba.len(),
                    (frame.width as usize) * (frame.height as usize) * 4
                );
                frames_read += 1;
            }
            Ok(None) => {}
            Err(err) => panic!("next_video_frame failed on frame #{frames_read}: {err}"),
        }
    }

    assert_eq!(
        frames_read, 5,
        "expected 5 real monitor frames within 10s, got {frames_read}"
    );
    session.stop();
}
