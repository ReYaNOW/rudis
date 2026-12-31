#![cfg(target_os = "macos")]

use rudis_platform::{
    current_process_memory_kb, delete_system_user_secret, load_system_user_secret,
    open_user_secret, seal_user_secret, store_system_user_secret,
};
use std::ffi::c_int;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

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
fn macos_public_system_secret_and_seal_roundtrip() {
    unsafe {
        let _ = SecKeychainSetUserInteractionAllowed(0);
    }

    let kb = current_process_memory_kb().expect("macOS process memory must be available");
    assert!(kb > 0, "expected non-zero resident memory, got {kb} KiB");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let sys_purpose = format!("rudis-test-sys-{pid}-{nanos}");
    let seal_purpose = format!("rudis-test-seal-{pid}-{nanos}");
    let _sys_cleanup = KeychainCleanup {
        purpose: sys_purpose.clone(),
    };
    let _seal_cleanup = KeychainCleanup {
        purpose: seal_purpose.clone(),
    };

    let first = b"macos-system-secret-first-\x00\xff";
    let second = b"macos-system-secret-second-\x01\xfe";
    let strict = std::env::var_os("RUDIS_TEST_MACOS_KEYCHAIN").is_some();

    if let Err(error) = store_system_user_secret(&sys_purpose, first) {
        if !strict && is_locked_keychain_error(&error) {
            eprintln!("skipping macOS keychain integration test on locked keychain: {error}");
            return;
        }
        panic!("store_system_user_secret failed: {error}");
    }

    assert_eq!(
        load_system_user_secret(&sys_purpose).unwrap(),
        Some(first.to_vec())
    );

    store_system_user_secret(&sys_purpose, second).unwrap();
    assert_eq!(
        load_system_user_secret(&sys_purpose).unwrap(),
        Some(second.to_vec())
    );

    delete_system_user_secret(&sys_purpose).unwrap();
    assert_eq!(load_system_user_secret(&sys_purpose).unwrap(), None);
    delete_system_user_secret(&sys_purpose).unwrap();

    let sealed_payload = b"macos-sealed-secret-payload-\x02\xfd";
    let sealed = seal_user_secret(sealed_payload, &seal_purpose).unwrap();
    assert_eq!(sealed, b"rudis-keychain-v1:");
    assert_eq!(
        open_user_secret(&sealed, &seal_purpose).unwrap(),
        sealed_payload
    );

    delete_system_user_secret(&seal_purpose).unwrap();
    let missing = open_user_secret(&sealed, &seal_purpose)
        .expect_err("deleted keychain secret must fail to open");
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
}
