use rudis_platform::notify::{CapturedNotification, DesktopNotifier};
use rudis_platform::{
    ManagedChild, WindowState, atomic_write, load_window_state, save_window_state,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", unique_suffix()));
        fs::create_dir_all(&path).expect("create temporary test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn non_zero_exit_command(code: i32) -> Command {
    #[cfg(unix)]
    {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("exit {code}")]);
        command
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd.exe");
        command.args(["/C", &format!("exit {code}")]);
        command
    }
}

fn long_running_ready_command() -> Command {
    #[cfg(unix)]
    {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'ready\\n'; sleep 60"]);
        command
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd.exe");
        command.args(["/C", "echo ready& ping.exe -n 61 127.0.0.1 >nul"]);
        command
    }
}

fn stdin_echo_command() -> Command {
    #[cfg(unix)]
    {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "cat"]);
        command
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("findstr.exe");
        command.arg(".*");
        command
    }
}

fn wait_for_ready_line(
    stdout: std::process::ChildStdout,
    timeout: Duration,
) -> BufReader<std::process::ChildStdout> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read_result = reader.read_line(&mut line).map(|_| (reader, line));
        let _ = tx.send(read_result);
    });

    let (reader, line) = rx
        .recv_timeout(timeout)
        .expect("timed out waiting for child ready line")
        .expect("failed reading child ready line");
    assert_eq!(
        line.trim(),
        "ready",
        "child should emit ready marker before entering sleep"
    );
    reader
}

// ---------------------------------------------------------------------------
// 1. ManagedChild real OS process lifecycle
// ---------------------------------------------------------------------------

#[test]
fn managed_child_current_exe_help_exits_zero_with_stdout() {
    let exe = std::env::current_exe().expect("resolve current test executable");
    let mut command = Command::new(exe);
    command
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = ManagedChild::spawn(&mut command).expect("spawn current_exe --help");
    let mut stdout = child
        .take_stdout()
        .expect("first take_stdout must return piped stdout");
    assert!(
        child.take_stdout().is_none(),
        "second take_stdout must return None"
    );

    let mut output = String::new();
    stdout
        .read_to_string(&mut output)
        .expect("read stdout from current_exe --help");

    let status = child
        .wait_timeout(Duration::from_secs(10))
        .expect("wait_timeout must not error")
        .expect("current_exe --help must exit within 10s");
    assert!(status.success(), "expected exit status 0, got {status:?}");
    assert_eq!(status.code(), Some(0));
    assert!(
        !output.trim().is_empty(),
        "current_exe --help should produce non-empty help output"
    );

    let cached = child
        .try_wait()
        .expect("try_wait after exit must succeed")
        .expect("exit status must remain observable");
    assert_eq!(cached.code(), Some(0));
}

#[test]
fn managed_child_non_zero_exit_code_is_reported() {
    let mut command = non_zero_exit_command(42);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = ManagedChild::spawn(&mut command).expect("spawn non-zero exit child");
    let status = child
        .wait_timeout(Duration::from_secs(10))
        .expect("wait_timeout must succeed")
        .expect("non-zero child must exit within 10s");

    assert!(
        !status.success(),
        "status 42 must not be considered success"
    );
    assert_eq!(status.code(), Some(42));
}

#[test]
fn managed_child_wait_timeout_expires_then_terminate_reaps_cleanly() {
    let mut command = long_running_ready_command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = ManagedChild::spawn(&mut command).expect("spawn long-running child");
    let stdout = child.take_stdout().expect("take piped stdout");
    let _reader = wait_for_ready_line(stdout, Duration::from_secs(10));

    let still_running = child
        .wait_timeout(Duration::from_millis(80))
        .expect("wait_timeout on running child must succeed");
    assert!(
        still_running.is_none(),
        "live child must not have exited before timeout"
    );

    let terminate_started = Instant::now();
    child
        .terminate(Duration::from_millis(250))
        .expect("terminate must cleanly kill live child");

    let final_status = child
        .wait_timeout(Duration::from_secs(5))
        .expect("wait_timeout after terminate must succeed")
        .expect("terminated child must already be reaped");
    assert!(
        !final_status.success(),
        "terminated child should not report exit 0"
    );
    assert!(
        terminate_started.elapsed() < Duration::from_secs(5),
        "terminate + wait_timeout must finish promptly instead of waiting 60s"
    );
}

#[test]
fn managed_child_drop_kills_live_child_and_closes_stdout_pipe() {
    let mut command = long_running_ready_command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = ManagedChild::spawn(&mut command).expect("spawn long-running child");
    let stdout = child.take_stdout().expect("take piped stdout");
    let mut reader = wait_for_ready_line(stdout, Duration::from_secs(10));

    let drop_started = Instant::now();
    drop(child);

    let (eof_tx, eof_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut remainder = Vec::new();
        let result = reader.read_to_end(&mut remainder);
        let _ = eof_tx.send(result);
    });

    let read_result = eof_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("stdout pipe must reach EOF promptly after ManagedChild::drop");
    assert!(
        read_result.is_ok(),
        "reading stdout to EOF after drop must succeed: {read_result:?}"
    );
    assert!(
        drop_started.elapsed() < Duration::from_secs(10),
        "ManagedChild::drop must terminate child well before its 60s sleep"
    );
}

#[test]
fn managed_child_stdin_and_stdout_pipe_roundtrip() {
    let mut command = stdin_echo_command();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = ManagedChild::spawn(&mut command).expect("spawn stdin echo child");
    let mut stdin = child
        .take_stdin()
        .expect("first take_stdin must return piped stdin");
    assert!(
        child.take_stdin().is_none(),
        "second take_stdin must return None"
    );
    let mut stdout = child
        .take_stdout()
        .expect("first take_stdout must return piped stdout");

    let payload = "rudis-line-alpha-123\nrudis-line-beta-456\nrudis-line-gamma-789\n";
    let writer = thread::spawn(move || {
        stdin
            .write_all(payload.as_bytes())
            .expect("write payload to child stdin");
        stdin.flush().expect("flush child stdin");
        drop(stdin);
    });

    let mut echoed = String::new();
    stdout
        .read_to_string(&mut echoed)
        .expect("read echoed bytes from child stdout");
    writer.join().expect("stdin writer thread must not panic");

    let status = child
        .wait_timeout(Duration::from_secs(10))
        .expect("wait_timeout must succeed")
        .expect("echo child must exit after stdin EOF");
    assert!(status.success(), "echo child must exit cleanly: {status:?}");

    let normalized = echoed.replace("\r\n", "\n");
    assert_eq!(normalized, payload);
}

// ---------------------------------------------------------------------------
// 2. DesktopNotifier burst & payload resilience
// ---------------------------------------------------------------------------

fn build_notification_burst() -> Vec<(String, String)> {
    let long_ascii = "A".repeat(4096);
    let unicode_unit = "Привет 🚀 Рудис — тест уведомления! ";
    let mut long_unicode = String::with_capacity(4200);
    while long_unicode.len() < 4096 {
        long_unicode.push_str(unicode_unit);
    }

    let mut burst = Vec::with_capacity(32);
    for idx in 0..32 {
        let item = match idx % 6 {
            0 => (String::new(), String::new()),
            1 => (format!("Burst #{idx}"), long_ascii.clone()),
            2 => (format!("Уведомление #{idx} 🔔"), long_unicode.clone()),
            3 => (long_unicode.clone(), String::new()),
            4 => (String::new(), format!("Тело без заголовка #{idx} ✅")),
            _ => (
                format!("Rudis #{idx}"),
                format!("Short message #{idx} with emoji 🎉"),
            ),
        };
        burst.push(item);
    }
    burst
}

fn assert_non_blocking_notify_result(result: io::Result<()>, index: usize) {
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => {
            panic!(
                "notification #{index} returned unexpected error (kind={:?}): {error}",
                error.kind()
            );
        }
    }
}

#[cfg(target_os = "linux")]
const ISOLATED_NOTIFY_CHILD_ENV: &str = "RUDIS_NOTIFY_ISOLATED_CHILD";

#[cfg(target_os = "linux")]
fn run_in_isolated_notify_child_if_parent(test_name: &str) -> bool {
    if std::env::var(ISOLATED_NOTIFY_CHILD_ENV).as_deref() == Ok("1") {
        return false;
    }

    let current_exe = std::env::current_exe().expect("resolve current test binary path");
    let exact_name = format!("evo_platform_process_and_notify_real::{test_name}");
    let mut command = Command::new(current_exe);
    command
        .args(["--exact", &exact_name, "--nocapture"])
        .env(ISOLATED_NOTIFY_CHILD_ENV, "1")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent-rudis-test-dbus",
        )
        .env("XDG_RUNTIME_DIR", "/nonexistent-rudis-test-xdg");

    let output = rudis_platform::run_command_output(&mut command, Duration::from_secs(30))
        .expect("spawn isolated notify test child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated notify child for `{test_name}` failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    true
}

#[test]
fn desktop_notifier_burst_over_queue_capacity_never_panics_or_blocks() {
    #[cfg(target_os = "linux")]
    if run_in_isolated_notify_child_if_parent(
        "desktop_notifier_burst_over_queue_capacity_never_panics_or_blocks",
    ) {
        return;
    }

    let burst = build_notification_burst();
    assert!(
        burst.len() > 20,
        "burst must exceed DesktopNotifier queue capacity (16)"
    );

    // Verify headless capture preserves all >20 payloads including empty, 4 KiB, and Unicode/emoji.
    let headless = DesktopNotifier::headless("RudisEvoHeadless");
    assert!(headless.is_intercepted());
    for (title, body) in &burst {
        headless
            .notify(title, body)
            .expect("headless notify must always succeed");
    }
    let captured = headless.take_captured();
    assert_eq!(captured.len(), burst.len());
    for (got, (expected_title, expected_body)) in captured.into_iter().zip(burst.iter()) {
        assert_eq!(
            got,
            CapturedNotification {
                title: expected_title.clone(),
                body: expected_body.clone(),
            }
        );
    }

    // On Linux, the isolated child process has an unreachable D-Bus/XDG env so we can
    // safely exercise the real non-intercepted DesktopNotifier under a >20 burst.
    // On non-Linux (Windows/macOS), use a headless notifier so tests never pop up
    // real desktop Toast / Notification Center windows.
    #[cfg(target_os = "linux")]
    let notifier = DesktopNotifier::new("RudisEvoReal");
    #[cfg(not(target_os = "linux"))]
    let notifier = DesktopNotifier::headless("RudisEvoHeadlessBurst");

    let started = Instant::now();
    for (idx, (title, body)) in burst.iter().enumerate() {
        assert_non_blocking_notify_result(notifier.notify(title, body), idx);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "burst of {} notifications must not block calling thread (elapsed {:?})",
        burst.len(),
        started.elapsed()
    );
}

#[cfg(all(target_os = "linux", feature = "window"))]
#[test]
fn desktop_notifier_burst_inside_tokio_current_and_multi_thread_runtimes() {
    if run_in_isolated_notify_child_if_parent(
        "desktop_notifier_burst_inside_tokio_current_and_multi_thread_runtimes",
    ) {
        return;
    }

    let burst = build_notification_burst();

    let current_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    current_rt.block_on(async {
        assert!(tokio::runtime::Handle::try_current().is_ok());
        let notifier = DesktopNotifier::new("RudisEvoTokioCurrent");
        let started = Instant::now();
        for (idx, (title, body)) in burst.iter().enumerate() {
            assert_non_blocking_notify_result(notifier.notify(title, body), idx);
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "current_thread tokio burst must remain non-blocking"
        );
    });

    let multi_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build multi_thread tokio runtime");
    multi_rt.block_on(async {
        let burst = Arc::new(burst);
        let mut tasks = Vec::new();
        for task_id in 0..2 {
            let burst = Arc::clone(&burst);
            tasks.push(tokio::spawn(async move {
                assert!(tokio::runtime::Handle::try_current().is_ok());
                let notifier = DesktopNotifier::new(format!("RudisEvoTokioMulti-{task_id}"));
                let started = Instant::now();
                for (idx, (title, body)) in burst.iter().enumerate() {
                    assert_non_blocking_notify_result(notifier.notify(title, body), idx);
                }
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "multi_thread tokio burst must remain non-blocking"
                );
            }));
        }
        for handle in tasks {
            handle.await.expect("tokio notify task must not panic");
        }
    });
}

// ---------------------------------------------------------------------------
// 3. Real-disk atomic_write & window_state durability / concurrency
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct ConcurrentStateRecord {
    writer_id: usize,
    seq: usize,
    label: String,
    payload: String,
    checksum: u64,
}

fn fnv1a_record_checksum(writer_id: usize, seq: usize, label: &str, payload: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in (writer_id as u64)
        .to_le_bytes()
        .into_iter()
        .chain((seq as u64).to_le_bytes())
        .chain(label.bytes())
        .chain(payload.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn build_record_bytes(writer_id: usize, seq: usize) -> Vec<u8> {
    let label = format!("поток-{writer_id} шаг-{seq} 🚀");
    let repeat_count = 64
        + (writer_id
            .wrapping_mul(17)
            .wrapping_add(seq.wrapping_mul(13))
            % 64);
    let payload = format!("w{writer_id}-s{seq}-данные-").repeat(repeat_count);
    let checksum = fnv1a_record_checksum(writer_id, seq, &label, &payload);
    let record = ConcurrentStateRecord {
        writer_id,
        seq,
        label,
        payload,
        checksum,
    };
    serde_json::to_vec(&record).expect("serialize ConcurrentStateRecord")
}

fn assert_valid_record_bytes(bytes: &[u8], num_writers: usize, writes_per_writer: usize) {
    let record: ConcurrentStateRecord = serde_json::from_slice(bytes).unwrap_or_else(|err| {
        panic!(
            "observed partial or corrupted JSON during concurrent atomic_write (len={}): {err}",
            bytes.len()
        )
    });
    let is_seed = record.writer_id == usize::MAX && record.seq == 0;
    let is_writer = record.writer_id < num_writers && record.seq < writes_per_writer;
    assert!(
        is_seed || is_writer,
        "unexpected writer_id={} seq={}",
        record.writer_id,
        record.seq
    );
    let expected =
        fnv1a_record_checksum(record.writer_id, record.seq, &record.label, &record.payload);
    assert_eq!(
        record.checksum, expected,
        "checksum mismatch for writer_id={} seq={}",
        record.writer_id, record.seq
    );
}

#[test]
fn atomic_write_and_window_state_cyrillic_spaces_and_nested_dirs() {
    let temp = TempDirGuard::new("rudis-evo-unicode-state");
    let nested_state_dir = temp
        .path()
        .join("Профиль пользователя")
        .join("вложенная папка с пробелами")
        .join("уровень 3 🚀");
    assert!(
        !nested_state_dir.exists(),
        "nested directory must not exist prior to first write"
    );

    let json_path = nested_state_dir.join("состояние клиента.json");
    let initial_bytes = r#"{"status":"initial","user":"Сергей 🚀"}"#.as_bytes();
    atomic_write(&json_path, initial_bytes)
        .expect("atomic_write must create missing Cyrillic/space nested directories");
    assert_eq!(
        fs::read(&json_path).expect("read initial state file"),
        initial_bytes
    );

    let state = WindowState {
        x: Some(240),
        y: Some(120),
        width: 1600,
        height: 900,
        maximized: false,
    };
    save_window_state(&nested_state_dir, &state)
        .expect("save_window_state must succeed in nested Cyrillic path");
    assert_eq!(load_window_state(&nested_state_dir), Some(state));
}

#[test]
fn window_state_recovers_without_panic_from_corrupt_and_zero_byte_files() {
    let temp = TempDirGuard::new("rudis-evo-corrupt-state");
    let state_dir = temp.path().join("данные состояния");
    let state_file = state_dir.join("window_state.json");

    // 1. 0-byte file must return None without panicking.
    atomic_write(&state_file, b"").expect("write 0-byte state file");
    assert_eq!(
        fs::metadata(&state_file).expect("stat 0-byte file").len(),
        0
    );
    assert_eq!(
        load_window_state(&state_dir),
        None,
        "0-byte window_state.json must yield None"
    );

    // 2. Truncated/corrupt JSON must return None without panicking.
    atomic_write(&state_file, br#"{"x":10,"y":20,"width":1280,"height":"#)
        .expect("write truncated JSON");
    assert_eq!(
        load_window_state(&state_dir),
        None,
        "truncated JSON must yield None"
    );

    // 3. Invalid UTF-8 binary garbage must return None without panicking.
    atomic_write(&state_file, b"\x00\xff\xfe\x80\x81corrupt").expect("write binary garbage");
    assert_eq!(
        load_window_state(&state_dir),
        None,
        "binary garbage must yield None"
    );

    // 4. Overwriting the corrupt file with valid state must recover cleanly.
    let recovered = WindowState {
        x: Some(150),
        y: Some(90),
        width: 1440,
        height: 810,
        maximized: true,
    };
    save_window_state(&state_dir, &recovered)
        .expect("save_window_state must overwrite corrupt file cleanly");
    assert_eq!(load_window_state(&state_dir), Some(recovered));

    let entries: Vec<PathBuf> = fs::read_dir(&state_dir)
        .expect("read state dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert_eq!(
        entries,
        vec![state_file],
        "no temporary save files should remain after recovery overwrite"
    );
}

#[test]
fn atomic_write_concurrent_multithread_json_readers_never_see_partial_state() {
    const NUM_WRITERS: usize = 6;
    const WRITES_PER_WRITER: usize = 25;
    const NUM_READERS: usize = 3;

    let temp = TempDirGuard::new("rudis-evo-atomic-concurrent");
    let target = temp.path().join("состояние с пробелом.json");

    let seed = build_record_bytes(usize::MAX, 0);
    atomic_write(&target, &seed).expect("seed atomic_write must succeed");

    let barrier = Arc::new(Barrier::new(NUM_WRITERS + NUM_READERS));
    let done = Arc::new(AtomicBool::new(false));
    let observed_reads = Arc::new(AtomicUsize::new(0));

    let mut reader_handles = Vec::with_capacity(NUM_READERS);
    for _ in 0..NUM_READERS {
        let target = target.clone();
        let barrier = Arc::clone(&barrier);
        let done = Arc::clone(&done);
        let observed_reads = Arc::clone(&observed_reads);
        reader_handles.push(thread::spawn(move || {
            barrier.wait();
            loop {
                match fs::read(&target) {
                    Ok(bytes) => {
                        assert_valid_record_bytes(&bytes, NUM_WRITERS, WRITES_PER_WRITER);
                        observed_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => {
                        #[cfg(windows)]
                        let transient = matches!(err.raw_os_error(), Some(5 | 32 | 33))
                            || matches!(
                                err.kind(),
                                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                            );
                        #[cfg(not(windows))]
                        let transient = false;

                        assert!(
                            transient,
                            "unexpected fs::read error during concurrent atomic_write: {err}"
                        );
                    }
                }
                if done.load(Ordering::Acquire) {
                    break;
                }
                thread::yield_now();
            }
        }));
    }

    let mut writer_handles = Vec::with_capacity(NUM_WRITERS);
    for writer_id in 0..NUM_WRITERS {
        let target = target.clone();
        let barrier = Arc::clone(&barrier);
        writer_handles.push(thread::spawn(move || {
            barrier.wait();
            for seq in 0..WRITES_PER_WRITER {
                let bytes = build_record_bytes(writer_id, seq);
                atomic_write(&target, &bytes).unwrap_or_else(|err| {
                    panic!("atomic_write failed for writer {writer_id} seq {seq}: {err}")
                });
            }
        }));
    }

    for handle in writer_handles {
        handle.join().expect("writer thread panicked");
    }
    done.store(true, Ordering::Release);
    for handle in reader_handles {
        handle.join().expect("reader thread panicked");
    }

    assert!(
        observed_reads.load(Ordering::Relaxed) > 0,
        "readers must observe at least one valid JSON snapshot"
    );

    let final_bytes = fs::read(&target).expect("read final JSON file");
    assert_valid_record_bytes(&final_bytes, NUM_WRITERS, WRITES_PER_WRITER);

    let entries: Vec<PathBuf> = fs::read_dir(temp.path())
        .expect("list temp dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert_eq!(
        entries,
        vec![target],
        "no leftover temporary files may remain after concurrent atomic writes"
    );
}
