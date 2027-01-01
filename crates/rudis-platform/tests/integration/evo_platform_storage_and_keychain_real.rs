use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rudis_platform::atomic_write_secret;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rudis-evo-platform-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn try_symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("create file symlink");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                // Windows without Developer Mode / SeCreateSymbolicLinkPrivilege denies
                // symlink creation; skip only the symlink assertion in that environment.
                eprintln!("skipping file symlink assertion on Windows without privilege: {err}");
                false
            }
            Err(err) => panic!("create file symlink failed: {err}"),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("create directory symlink");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                // Windows without Developer Mode / SeCreateSymbolicLinkPrivilege denies
                // symlink creation; skip only the symlink assertion in that environment.
                eprintln!(
                    "skipping directory symlink assertion on Windows without privilege: {err}"
                );
                false
            }
            Err(err) => panic!("create directory symlink failed: {err}"),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

#[test]
fn atomic_write_secret_rejects_symlink_file_and_parent_dir_escape() {
    let dir = TempDirGuard::new("secret-symlink");
    let root = dir.path().join("storage");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).expect("create storage dir");
    fs::create_dir_all(&outside).expect("create outside dir");

    let victim = outside.join("victim.bin");
    let original = b"outside-secret-untouched";
    fs::write(&victim, original).expect("seed outside victim file");

    // 1. Existing file symlink pointing outside must be rejected without modifying the target.
    let file_link = root.join("token.sealed");
    if try_symlink_file(&victim, &file_link) {
        let err = atomic_write_secret(&file_link, b"overwritten")
            .expect_err("atomic_write_secret must reject file symlink");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&victim).expect("read outside victim after file symlink attempt"),
            original
        );
    }

    // 2. Dangling file symlink pointing outside must be rejected without creating the target.
    let dangling_target = outside.join("must-not-exist.bin");
    let dangling_link = root.join("dangling.sealed");
    if try_symlink_file(&dangling_target, &dangling_link) {
        let err = atomic_write_secret(&dangling_link, b"created")
            .expect_err("atomic_write_secret must reject dangling symlink");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !dangling_target.exists(),
            "dangling symlink target outside storage must not be created"
        );
    }

    // 3. Parent directory symlink pointing outside must be rejected without writing outside.
    let dir_link = root.join("linked_secrets");
    if try_symlink_dir(&outside, &dir_link) {
        let escaped_file = dir_link.join("escaped.sealed");
        let err = atomic_write_secret(&escaped_file, b"escaped")
            .expect_err("atomic_write_secret must reject symlink parent directory");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !outside.join("escaped.sealed").exists(),
            "file must not be written through symlink parent directory"
        );
        assert_eq!(
            fs::read(&victim).expect("read outside victim after dir symlink attempt"),
            original
        );
    }
}

#[cfg(target_os = "macos")]
mod macos_keychain_race {
    use std::ffi::c_int;
    use std::io;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rudis_platform::{
        delete_system_user_secret, load_system_user_secret, store_system_user_secret,
    };

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainSetUserInteractionAllowed(state: u8) -> c_int;
    }

    struct KeychainCleanup {
        purpose: String,
    }

    impl Drop for KeychainCleanup {
        fn drop(&mut self) {
            let _ = delete_system_user_secret(&self.purpose);
        }
    }

    fn is_locked_keychain_error(error: &io::Error) -> bool {
        let message = error.to_string();
        message.contains("-25308") || message.contains("-25293")
    }

    #[test]
    fn macos_keychain_concurrent_store_handles_duplicate_item_race() {
        const WORKERS: usize = 4;

        unsafe {
            let _ = SecKeychainSetUserInteractionAllowed(0);
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let purpose = format!("rudis-evo-race-{}-{nanos}", std::process::id());
        let _cleanup = KeychainCleanup {
            purpose: purpose.clone(),
        };

        let strict = std::env::var_os("RUDIS_TEST_MACOS_KEYCHAIN").is_some()
            || std::env::var_os("RUDIS_REQUIRE_REAL_KEYCHAIN").is_some();

        let barrier = Arc::new(Barrier::new(WORKERS));
        let expected_payloads: Vec<Vec<u8>> = (0..WORKERS)
            .map(|idx| format!("rudis-concurrent-keychain-secret-worker-{idx}").into_bytes())
            .collect();

        let mut handles = Vec::with_capacity(WORKERS);
        for payload in &expected_payloads {
            let barrier = Arc::clone(&barrier);
            let purpose = purpose.clone();
            let payload = payload.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                store_system_user_secret(&purpose, &payload)
            }));
        }

        let mut results = Vec::with_capacity(WORKERS);
        for handle in handles {
            results.push(handle.join().expect("keychain writer thread panicked"));
        }

        if !strict
            && results
                .iter()
                .any(|res| matches!(res, Err(err) if is_locked_keychain_error(err)))
        {
            eprintln!("skipping concurrent macOS keychain test on locked keychain");
            return;
        }

        for (idx, res) in results.into_iter().enumerate() {
            res.unwrap_or_else(|err| {
                panic!("concurrent store_system_user_secret worker {idx} failed: {err}")
            });
        }

        let stored = load_system_user_secret(&purpose)
            .expect("load_system_user_secret after concurrent writes")
            .expect("keychain secret must exist after concurrent writes");
        assert!(
            expected_payloads.contains(&stored),
            "stored secret must match one of the concurrent payloads, got: {stored:?}"
        );

        delete_system_user_secret(&purpose).expect("delete_system_user_secret after race test");
        assert_eq!(
            load_system_user_secret(&purpose).expect("load_system_user_secret after delete"),
            None
        );
    }
}
