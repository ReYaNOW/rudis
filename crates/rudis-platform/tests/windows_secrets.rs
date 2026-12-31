#![cfg(target_os = "windows")]

use rudis_platform::{
    current_process_memory_kb, delete_system_user_secret, load_system_user_secret,
    open_user_secret, seal_user_secret, set_app_root_override, store_system_user_secret,
};
use std::path::{Path, PathBuf};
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

#[test]
fn windows_system_secrets_and_dpapi_seal_roundtrip() {
    let temp = TempDirGuard::new("rudis-win-secrets");
    set_app_root_override(temp.path().to_path_buf()).expect("app root override must be unset");

    let kb = current_process_memory_kb().expect("Windows process memory must be available");
    assert!(kb > 0, "expected non-zero working set, got {kb} KiB");

    let purpose = "rudis:test:windows:system-secret";
    let first = b"first-windows-secret-\x00\xff";
    let second = b"overwritten-windows-secret-\x01\xfe";

    assert_eq!(load_system_user_secret(purpose).unwrap(), None);

    store_system_user_secret(purpose, first).unwrap();
    assert_eq!(
        load_system_user_secret(purpose).unwrap(),
        Some(first.to_vec())
    );

    let secrets_dir = temp.path().join("config").join("system-secrets");
    assert!(
        secrets_dir.is_dir(),
        "system secrets must be isolated under the overridden app root"
    );

    store_system_user_secret(purpose, second).unwrap();
    assert_eq!(
        load_system_user_secret(purpose).unwrap(),
        Some(second.to_vec())
    );

    delete_system_user_secret(purpose).unwrap();
    assert_eq!(load_system_user_secret(purpose).unwrap(), None);
    delete_system_user_secret(purpose).unwrap();

    // Windows seal_user_secret embeds a self-contained DPAPI blob inline
    // (`rudis-dpapi-v1:<hex>`), independent of the `system-secrets` directory.
    let seal_purpose = "rudis:test:windows:sealed-secret";
    let payload = b"sealed-windows-dpapi-payload-\x00\x80\xff";
    let sealed = seal_user_secret(payload, seal_purpose).unwrap();
    assert!(sealed.starts_with(b"rudis-dpapi-v1:"));
    assert_ne!(sealed.as_slice(), payload.as_slice());
    assert_eq!(open_user_secret(&sealed, seal_purpose).unwrap(), payload);
    assert!(open_user_secret(&sealed, "rudis:test:windows:wrong-purpose").is_err());

    let mut corrupted = sealed.clone();
    let last = corrupted
        .last_mut()
        .expect("sealed record must not be empty");
    *last = if *last == b'0' { b'1' } else { b'0' };
    assert!(open_user_secret(&corrupted, seal_purpose).is_err());

    delete_system_user_secret(seal_purpose).unwrap();
    assert_eq!(load_system_user_secret(seal_purpose).unwrap(), None);
}
