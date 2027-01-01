use rudis_platform::{
    CURRENT_PLATFORM, PlatformKind, WindowState, app_paths_for_root, atomic_write,
    atomic_write_secret, delete_system_user_secret, load_system_user_secret, load_window_state,
    save_window_state, store_system_user_secret, validate_child_name,
    validate_child_name_for_platform,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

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
        fs::create_dir_all(&path).expect("failed to create temporary test directory");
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

struct SecretCleanupGuard {
    purpose: String,
}

impl Drop for SecretCleanupGuard {
    fn drop(&mut self) {
        let _ = delete_system_user_secret(&self.purpose);
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct StressPayload {
    writer_id: usize,
    seq: usize,
    checksum: u64,
    padding: String,
}

const SEED_WRITER_ID: usize = 999;

fn deterministic_padding(writer_id: usize, seq: usize) -> String {
    let target_len = 2048 + ((writer_id.wrapping_mul(131) + seq.wrapping_mul(37)) % 1536);
    let chunk = format!("w{writer_id:03}-s{seq:03}-rudis-atomic-");
    let mut out = String::with_capacity(target_len + chunk.len());
    while out.len() < target_len {
        out.push_str(&chunk);
    }
    out.truncate(target_len);
    out
}

fn payload_checksum(writer_id: usize, seq: usize, padding: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in (writer_id as u64)
        .to_le_bytes()
        .into_iter()
        .chain((seq as u64).to_le_bytes())
        .chain(padding.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn build_stress_payload(writer_id: usize, seq: usize) -> Vec<u8> {
    let padding = deterministic_padding(writer_id, seq);
    let checksum = payload_checksum(writer_id, seq, &padding);
    let payload = StressPayload {
        writer_id,
        seq,
        checksum,
        padding,
    };
    serde_json::to_vec(&payload).expect("stress payload must serialize to JSON")
}

fn verify_stress_payload(bytes: &[u8], num_writers: usize, writes_per_writer: usize) {
    let payload: StressPayload = serde_json::from_slice(bytes).unwrap_or_else(|err| {
        panic!(
            "corrupted or truncated JSON observed during concurrent atomic_write (len={}): {err}",
            bytes.len()
        )
    });
    let valid_source = (payload.writer_id == SEED_WRITER_ID && payload.seq == 0)
        || (payload.writer_id < num_writers && payload.seq < writes_per_writer);
    assert!(
        valid_source,
        "unexpected writer/seq in payload: writer_id={}, seq={}",
        payload.writer_id, payload.seq
    );
    let expected_padding = deterministic_padding(payload.writer_id, payload.seq);
    assert_eq!(
        payload.padding, expected_padding,
        "padding mismatch for writer_id={}, seq={}",
        payload.writer_id, payload.seq
    );
    let expected_checksum = payload_checksum(payload.writer_id, payload.seq, &payload.padding);
    assert_eq!(
        payload.checksum, expected_checksum,
        "checksum mismatch for writer_id={}, seq={}",
        payload.writer_id, payload.seq
    );
}

#[test]
fn atomic_write_concurrent_writers_and_readers_never_observe_corrupt_json() {
    const NUM_WRITERS: usize = 8;
    const WRITES_PER_WRITER: usize = 30;
    const NUM_READERS: usize = 2;

    let temp = TempDirGuard::new("rudis-atomic-stress");
    let target = temp.path().join("state.json");

    let seed = build_stress_payload(SEED_WRITER_ID, 0);
    assert!(
        (2048..=4096).contains(&seed.len()),
        "expected ~2-4 KiB payload, got {} bytes",
        seed.len()
    );
    atomic_write(&target, &seed).expect("initial seed atomic_write must succeed");

    let done = Arc::new(AtomicBool::new(false));
    let successful_reads = Arc::new(AtomicUsize::new(0));

    let mut reader_handles = Vec::with_capacity(NUM_READERS);
    for _ in 0..NUM_READERS {
        let target = target.clone();
        let done = Arc::clone(&done);
        let successful_reads = Arc::clone(&successful_reads);
        reader_handles.push(thread::spawn(move || {
            loop {
                match fs::read(&target) {
                    Ok(bytes) => {
                        verify_stress_payload(&bytes, NUM_WRITERS, WRITES_PER_WRITER);
                        successful_reads.fetch_add(1, Ordering::Relaxed);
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
        writer_handles.push(thread::spawn(move || {
            for seq in 0..WRITES_PER_WRITER {
                let bytes = build_stress_payload(writer_id, seq);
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
        successful_reads.load(Ordering::Relaxed) > 0,
        "readers must have observed at least one valid snapshot"
    );

    let final_bytes = fs::read(&target).expect("final target file must be readable");
    verify_stress_payload(&final_bytes, NUM_WRITERS, WRITES_PER_WRITER);

    let remaining_entries: Vec<PathBuf> = fs::read_dir(temp.path())
        .expect("temp dir must be readable")
        .map(|entry| entry.expect("dir entry must be readable").path())
        .collect();
    assert_eq!(
        remaining_entries,
        vec![target],
        "no leftover temporary files may remain after concurrent atomic_write"
    );
}

#[test]
fn unicode_spaces_and_deep_paths_roundtrip_all_fs_apis() {
    let temp = TempDirGuard::new("rudis-unicode-paths");
    let root = temp
        .path()
        .join("Ünïcodé папка с пробелами 🚀")
        .join("nested")
        .join("dir");

    let paths = app_paths_for_root(&root);
    assert_eq!(paths.config, root.join("config"));
    assert_eq!(paths.data, root.join("data"));
    assert_eq!(paths.cache, root.join("cache"));
    assert_eq!(paths.state, root.join("state"));

    let logs_dir = paths
        .ensure_logs_dir()
        .expect("ensure_logs_dir must create nested Unicode path");
    assert_eq!(logs_dir, root.join("state").join("logs"));
    assert!(logs_dir.is_dir());

    let data_file = paths.data.join("профиль пользователя.json");
    let initial = r#"{"name":"Rudis 🚀","step":1}"#.as_bytes();
    let updated = r#"{"name":"Rudis 🚀","step":2,"extra":"updated"}"#.as_bytes();
    atomic_write(&data_file, initial).expect("atomic_write must create deep Unicode file");
    assert_eq!(fs::read(&data_file).expect("read initial"), initial);
    atomic_write(&data_file, updated).expect("atomic_write must overwrite deep Unicode file");
    assert_eq!(fs::read(&data_file).expect("read updated"), updated);

    let secret_dir = paths.config.join("секреты ключа");
    let secret_file = secret_dir.join("session token.bin");
    let secret_bytes = b"top-secret-unicode-path-bytes-\x00\x7f\xff";
    atomic_write_secret(&secret_file, secret_bytes)
        .expect("atomic_write_secret must write inside deep Unicode path");
    assert_eq!(fs::read(&secret_file).expect("read secret"), secret_bytes);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&secret_dir)
            .expect("secret dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&secret_file)
            .expect("secret file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "secret parent dir must be 0700 on Unix");
        assert_eq!(file_mode, 0o600, "secret file must be 0600 on Unix");
    }

    let state = WindowState {
        x: Some(320),
        y: Some(180),
        width: 1920,
        height: 1080,
        maximized: true,
    };
    save_window_state(&paths.state, &state)
        .expect("save_window_state must succeed in deep Unicode path");
    let loaded = load_window_state(&paths.state)
        .expect("load_window_state must return saved state from deep Unicode path");
    assert_eq!(loaded, state);
}

#[test]
fn validate_child_name_enforces_cross_platform_and_windows_rules() {
    let all_platforms = [
        PlatformKind::Linux,
        PlatformKind::Macos,
        PlatformKind::Windows,
    ];

    let always_invalid = [
        "",
        ".",
        "..",
        "a/b",
        "/abs",
        "dir/",
        "a\\b",
        "..\\escape",
        "nul\0byte",
    ];
    for name in always_invalid {
        assert!(
            validate_child_name(name).is_err(),
            "validate_child_name must reject {name:?} on current OS"
        );
        for platform in all_platforms {
            assert!(
                validate_child_name_for_platform(name, platform).is_err(),
                "validate_child_name_for_platform must reject {name:?} on {platform:?}"
            );
        }
    }

    let windows_only_invalid = [
        "CON",
        "con",
        "PRN",
        "AUX",
        "AUX.txt",
        "NUL",
        "nul.json",
        "COM1",
        "com9.log",
        "LPT1",
        "lpt9.dat",
        "trailing.",
        "trailing ",
        "both. ",
        "bad:colon",
        "bad*star",
        "bad?qmark",
        "bad\"quote",
        "bad<lt",
        "bad>gt",
        "bad|pipe",
        "ctrl\x01char",
    ];
    for name in windows_only_invalid {
        assert!(
            validate_child_name_for_platform(name, PlatformKind::Windows).is_err(),
            "Windows must reject {name:?}"
        );
        assert!(
            validate_child_name_for_platform(name, PlatformKind::Linux).is_ok(),
            "Linux must allow {name:?}"
        );
        assert!(
            validate_child_name_for_platform(name, PlatformKind::Macos).is_ok(),
            "macOS must allow {name:?}"
        );
        assert_eq!(
            validate_child_name(name).is_ok(),
            validate_child_name_for_platform(name, CURRENT_PLATFORM).is_ok(),
            "validate_child_name must match CURRENT_PLATFORM for {name:?}"
        );
    }

    let always_valid = [
        "settings.json",
        "Ünïcodé файл 🚀.txt",
        ".hidden",
        "COM0",
        "LPT0",
        "CONSOLE",
        "multi.dot.name.log",
    ];
    for name in always_valid {
        assert!(
            validate_child_name(name).is_ok(),
            "validate_child_name must allow {name:?} on current OS"
        );
        for platform in all_platforms {
            assert!(
                validate_child_name_for_platform(name, platform).is_ok(),
                "validate_child_name_for_platform must allow {name:?} on {platform:?}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn is_linux_secret_backend_unavailable(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::NotFound {
        return true;
    }
    let message = error.to_string().to_ascii_lowercase();
    [
        "secret-tool was not found",
        "d-bus",
        "dbus",
        "keyring",
        "org.freedesktop.secrets",
        "secret service",
        "no such interface",
        "serviceunknown",
        "cannot autolaunch",
        "failed to unlock",
        "secret-tool store failed",
        "secret-tool lookup failed",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[test]
fn system_user_secret_store_real_os_roundtrip() {
    for invalid in ["", "line\nbreak", &"x".repeat(513)] {
        let err = store_system_user_secret(invalid, b"v")
            .expect_err("invalid secret purpose must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    let purpose = format!("rudis-real-secret-test-{}", unique_suffix());
    let _cleanup = SecretCleanupGuard {
        purpose: purpose.clone(),
    };

    let first = b"rudis-real-secret-payload-v1-0123456789abcdef-!@#$%^&*()";
    let second = b"rudis-real-secret-payload-v2-zyxwvutsrqponmlkjihgfedcba";

    match load_system_user_secret(&purpose) {
        Ok(value) => assert_eq!(
            value, None,
            "fresh unique secret purpose must not exist prior to store"
        ),
        #[cfg(target_os = "linux")]
        Err(err) if is_linux_secret_backend_unavailable(&err) => {
            eprintln!("skipping Linux real secret store test (backend unavailable): {err}");
            return;
        }
        Err(err) => panic!("initial load_system_user_secret failed: {err}"),
    }

    match store_system_user_secret(&purpose, first) {
        Ok(()) => {}
        #[cfg(target_os = "linux")]
        Err(err) if is_linux_secret_backend_unavailable(&err) => {
            eprintln!("skipping Linux real secret store test (backend unavailable): {err}");
            return;
        }
        Err(err) => panic!("store_system_user_secret failed: {err}"),
    }

    let loaded_first =
        load_system_user_secret(&purpose).expect("load_system_user_secret must succeed");
    assert_eq!(
        loaded_first.as_deref(),
        Some(first.as_slice()),
        "stored secret must match byte-for-byte"
    );

    store_system_user_secret(&purpose, second).expect("overwriting existing secret must succeed");
    let loaded_second = load_system_user_secret(&purpose)
        .expect("load_system_user_secret after overwrite must succeed");
    assert_eq!(
        loaded_second.as_deref(),
        Some(second.as_slice()),
        "overwritten secret must match byte-for-byte"
    );

    delete_system_user_secret(&purpose).expect("delete_system_user_secret must succeed");
    let after_delete = load_system_user_secret(&purpose)
        .expect("load_system_user_secret after delete must succeed");
    assert_eq!(
        after_delete, None,
        "deleted secret must return None on subsequent lookup"
    );

    delete_system_user_secret(&purpose)
        .expect("deleting an already-absent secret must be idempotent");
}
