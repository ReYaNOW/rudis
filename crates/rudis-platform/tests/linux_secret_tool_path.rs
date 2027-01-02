#![cfg(target_os = "linux")]

use rudis_platform::{
    current_process_memory_kb, delete_system_user_secret, load_system_user_secret,
    open_user_secret, seal_user_secret, store_system_user_secret,
};
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static PATH_ENV_LOCK: Mutex<()> = Mutex::new(());

struct PathEnvGuard {
    original: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl PathEnvGuard {
    fn capture() -> Self {
        let lock = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            original: std::env::var_os("PATH"),
            _lock: lock,
        }
    }
}

impl Drop for PathEnvGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(original) => unsafe {
                std::env::set_var("PATH", original);
            },
            None => unsafe {
                std::env::remove_var("PATH");
            },
        }
    }
}

fn shell_single_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "'\\''")
}

#[test]
fn linux_secret_tool_path_lookup_and_process_memory() {
    let kb = current_process_memory_kb().expect("Linux process memory must be available");
    assert!(kb > 0, "expected non-zero VmRSS, got {kb} KiB");

    let temp = TempDirGuard::new("rudis-linux-secret-tool-path");
    let bin_dir = temp.path().join("bin");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let script_path = bin_dir.join("secret-tool");
    let state_quoted = shell_single_quote(&state_dir);
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\n\
set -eu\n\
STATE='{state_quoted}'\n\
cmd=\"$1\"\n\
case \"$cmd\" in\n\
  store)\n\
    purpose=\"$6\"\n\
    cat > \"$STATE/$purpose.bin\"\n\
    ;;\n\
  lookup)\n\
    purpose=\"$5\"\n\
    if [ ! -f \"$STATE/$purpose.bin\" ]; then\n\
      exit 1\n\
    fi\n\
    cat \"$STATE/$purpose.bin\"\n\
    printf '\\n'\n\
    ;;\n\
  clear)\n\
    purpose=\"$5\"\n\
    rm -f \"$STATE/$purpose.bin\"\n\
    ;;\n\
  *)\n\
    printf 'unexpected subcommand: %s\\n' \"$cmd\" >&2\n\
    exit 2\n\
    ;;\n\
esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _path_guard = PathEnvGuard::capture();
    let mut path_entries = vec![bin_dir];
    match std::env::var_os("PATH") {
        Some(existing) if !existing.is_empty() => {
            path_entries.extend(std::env::split_paths(&existing));
        }
        _ => {
            path_entries.push(PathBuf::from("/usr/bin"));
            path_entries.push(PathBuf::from("/bin"));
        }
    }
    let joined_path = std::env::join_paths(path_entries).unwrap();
    unsafe {
        std::env::set_var("PATH", &joined_path);
    }

    let sys_purpose = "rudis-test-path-sys";
    let first = b"first-linux-secret\nwith-newline";
    let second = b"overwritten-linux-secret";

    assert_eq!(load_system_user_secret(sys_purpose).unwrap(), None);

    store_system_user_secret(sys_purpose, first).unwrap();
    assert_eq!(
        load_system_user_secret(sys_purpose).unwrap(),
        Some(first.to_vec())
    );

    store_system_user_secret(sys_purpose, second).unwrap();
    assert_eq!(
        load_system_user_secret(sys_purpose).unwrap(),
        Some(second.to_vec())
    );

    delete_system_user_secret(sys_purpose).unwrap();
    assert_eq!(load_system_user_secret(sys_purpose).unwrap(), None);

    let seal_purpose = "rudis-test-path-seal";
    let sealed_payload = b"sealed-linux-payload\nline-two";
    let sealed = seal_user_secret(sealed_payload, seal_purpose).unwrap();
    assert_eq!(sealed, b"rudis-secret-service-v1:");
    assert_eq!(
        open_user_secret(&sealed, seal_purpose).unwrap(),
        sealed_payload
    );

    delete_system_user_secret(seal_purpose).unwrap();
    let missing = open_user_secret(&sealed, seal_purpose)
        .expect_err("deleted secret service record must fail to open");
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);

    unsafe {
        std::env::set_var("PATH", "");
    }
    assert_eq!(
        store_system_user_secret("rudis-test-missing", b"secret")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        load_system_user_secret("rudis-test-missing")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        delete_system_user_secret("rudis-test-missing")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        seal_user_secret(b"secret", "rudis-test-missing")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}
