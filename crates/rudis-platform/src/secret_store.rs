#[cfg(target_os = "linux")]
use crate::resolve_executable;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::io;
#[cfg(any(windows, target_os = "linux", test))]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::time::Duration;

const MAX_SECRET_PURPOSE_BYTES: usize = 512;
#[cfg(any(windows, test))]
const WINDOWS_LEGACY_SECRET_PURPOSE_MAX_BYTES: usize = 120;

pub(crate) fn validate_purpose(purpose: &str) -> io::Result<()> {
    if purpose.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "system secret purpose is empty",
        ));
    }
    if purpose.len() > MAX_SECRET_PURPOSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "system secret purpose is too long",
        ));
    }
    if purpose.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "system secret purpose contains control characters",
        ));
    }
    Ok(())
}

/// Stores a secret using the current operating system's user secret service.
///
/// This API deliberately has no plaintext fallback. Callers may keep a value
/// in memory for the current session when the service is unavailable, but must
/// not persist it by another means.
pub fn store_system_user_secret(purpose: &str, bytes: &[u8]) -> io::Result<()> {
    store_secret_for(crate::headless_policy(), purpose, bytes)
}

// Headless keeps no secrets: the OS store lives outside the profile, is shared with the
// live app, and unlocking it could show a prompt. Lookups find nothing, deletes succeed,
// stores fail as an unavailable service.
pub(crate) fn store_secret_for(
    headless: Option<crate::HeadlessPolicy>,
    purpose: &str,
    bytes: &[u8],
) -> io::Result<()> {
    validate_purpose(purpose)?;
    if headless.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "system secret storage is disabled in headless mode",
        ));
    }

    #[cfg(windows)]
    {
        let protected = crate::windows::protect_user_secret(bytes, purpose)?;
        windows_store_protected_in(&windows_secrets_dir(), purpose, &protected)
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos::store_keychain_secret(purpose, bytes)
    }

    #[cfg(target_os = "linux")]
    {
        linux_secret_tool_store(purpose, bytes)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = bytes;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform does not provide a supported system secret service",
        ))
    }
}

/// Loads a secret from the current operating system's user secret service.
pub fn load_system_user_secret(purpose: &str) -> io::Result<Option<Vec<u8>>> {
    load_secret_for(crate::headless_policy(), purpose)
}

pub(crate) fn load_secret_for(
    headless: Option<crate::HeadlessPolicy>,
    purpose: &str,
) -> io::Result<Option<Vec<u8>>> {
    validate_purpose(purpose)?;
    if headless.is_some() {
        return Ok(None);
    }

    #[cfg(windows)]
    {
        let Some(protected) = windows_load_protected_in(&windows_secrets_dir(), purpose)? else {
            return Ok(None);
        };
        crate::windows::unprotect_user_secret(&protected, purpose).map(Some)
    }

    #[cfg(target_os = "macos")]
    {
        match crate::macos::load_keychain_secret(purpose) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if crate::macos::is_keychain_item_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[cfg(target_os = "linux")]
    {
        linux_secret_tool_lookup(purpose)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform does not provide a supported system secret service",
        ))
    }
}

/// Deletes a secret from the current operating system's user secret service.
pub fn delete_system_user_secret(purpose: &str) -> io::Result<()> {
    delete_secret_for(crate::headless_policy(), purpose)
}

pub(crate) fn delete_secret_for(
    headless: Option<crate::HeadlessPolicy>,
    purpose: &str,
) -> io::Result<()> {
    validate_purpose(purpose)?;
    if headless.is_some() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        windows_delete_protected_in(&windows_secrets_dir(), purpose)
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos::delete_keychain_secret(purpose)
    }

    #[cfg(target_os = "linux")]
    {
        linux_secret_tool_clear(purpose)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform does not provide a supported system secret service",
        ))
    }
}

#[cfg(windows)]
fn windows_secrets_dir() -> PathBuf {
    crate::config_dir().join("system-secrets")
}

#[cfg(any(windows, test))]
fn sha256(data: &[u8]) -> [u8; 32] {
    const INIT: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = INIT;
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, word) in w.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (&k, &wi) in K.iter().zip(&w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *slot = word.to_be_bytes();
    }
    out
}

#[cfg(any(windows, test))]
fn windows_secret_file_name(purpose: &str) -> String {
    let digest = sha256(purpose.as_bytes());
    let encoded = crate::hex_encode(&digest);
    format!("{encoded}.secret")
}

#[cfg(any(windows, test))]
fn windows_legacy_secret_file_name(purpose: &str) -> Option<String> {
    if purpose.len() > WINDOWS_LEGACY_SECRET_PURPOSE_MAX_BYTES {
        return None;
    }
    let encoded = crate::hex_encode(purpose.as_bytes());
    Some(format!("{encoded}.secret"))
}

#[cfg(any(windows, test))]
fn windows_secret_path_in(dir: &Path, purpose: &str) -> PathBuf {
    dir.join(windows_secret_file_name(purpose))
}

#[cfg(any(windows, test))]
fn windows_legacy_secret_path_in(dir: &Path, purpose: &str) -> Option<PathBuf> {
    windows_legacy_secret_file_name(purpose).map(|name| dir.join(name))
}

#[cfg(any(windows, test))]
fn windows_store_protected_in(dir: &Path, purpose: &str, protected: &[u8]) -> io::Result<()> {
    let path = windows_secret_path_in(dir, purpose);
    crate::atomic_write_secret(&path, protected)?;
    if let Some(legacy_path) = windows_legacy_secret_path_in(dir, purpose)
        && legacy_path != path
    {
        match std::fs::remove_file(legacy_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn windows_load_protected_in(dir: &Path, purpose: &str) -> io::Result<Option<Vec<u8>>> {
    let path = windows_secret_path_in(dir, purpose);
    match std::fs::read(&path) {
        Ok(bytes) => return Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(legacy_path) = windows_legacy_secret_path_in(dir, purpose)
        && legacy_path != path
    {
        match std::fs::read(legacy_path) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

#[cfg(any(windows, test))]
fn windows_delete_protected_in(dir: &Path, purpose: &str) -> io::Result<()> {
    let path = windows_secret_path_in(dir, purpose);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(legacy_path) = windows_legacy_secret_path_in(dir, purpose)
        && legacy_path != path
    {
        match std::fs::remove_file(legacy_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn secret_tool_path() -> io::Result<PathBuf> {
    resolve_executable(OsStr::new("secret-tool")).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "system secret storage is unavailable: secret-tool was not found",
        )
    })
}

#[cfg(target_os = "linux")]
fn secret_tool_base_args(purpose: &str) -> [String; 4] {
    [
        "application".to_string(),
        "rudis".to_string(),
        "purpose".to_string(),
        purpose.to_string(),
    ]
}

#[cfg(target_os = "linux")]
const SECRET_TOOL_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
fn linux_secret_tool_store(purpose: &str, bytes: &[u8]) -> io::Result<()> {
    let program = secret_tool_path()?;
    linux_secret_tool_store_with(&program, purpose, bytes, SECRET_TOOL_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn linux_secret_tool_store_with(
    program: &Path,
    purpose: &str,
    bytes: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command
        .arg("store")
        .arg("--label=Rudis secret")
        .args(secret_tool_base_args(purpose))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = crate::ManagedChild::spawn(&mut command)?;
    let mut stdin = child
        .take_stdin()
        .ok_or_else(|| io::Error::other("secret-tool stdin was not piped"))?;
    stdin.write_all(bytes)?;
    drop(stdin);
    let stdout = child
        .take_stdout()
        .ok_or_else(|| io::Error::other("secret-tool stdout was not piped"))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| io::Error::other("secret-tool stderr was not piped"))?;
    let stdout_reader =
        crate::spawn_named("rudis-secret-store-stdout", move || read_bounded(stdout))?;
    let stderr_reader =
        match crate::spawn_named("rudis-secret-store-stderr", move || read_bounded(stderr)) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.terminate(Duration::from_millis(200));
                let _ = join_bounded_reader(stdout_reader);
                return Err(error);
            }
        };
    let Some(status) = child.wait_timeout(timeout)? else {
        let _ = child.terminate(Duration::from_millis(200));
        let _ = join_bounded_reader(stdout_reader);
        let _ = join_bounded_reader(stderr_reader);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "secret-tool store timed out",
        ));
    };
    let _ = join_bounded_reader(stdout_reader)?;
    let stderr = join_bounded_reader(stderr_reader)?;
    if status.success() {
        Ok(())
    } else {
        Err(command_status_error("secret-tool store", &stderr))
    }
}

#[cfg(target_os = "linux")]
fn linux_secret_tool_lookup(purpose: &str) -> io::Result<Option<Vec<u8>>> {
    let program = secret_tool_path()?;
    linux_secret_tool_lookup_with(&program, purpose, SECRET_TOOL_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn linux_secret_tool_lookup_with(
    program: &Path,
    purpose: &str,
    timeout: Duration,
) -> io::Result<Option<Vec<u8>>> {
    use std::process::Command;

    let mut command = Command::new(program);
    command.arg("lookup").args(secret_tool_base_args(purpose));
    let output = crate::run_command_output(&mut command, timeout)?;
    if output.status.success() {
        return Ok(Some(trim_single_trailing_newline(output.stdout)));
    }
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(None);
    }
    Err(command_status_error("secret-tool lookup", &output.stderr))
}

#[cfg(target_os = "linux")]
fn linux_secret_tool_clear(purpose: &str) -> io::Result<()> {
    let program = secret_tool_path()?;
    linux_secret_tool_clear_with(&program, purpose, SECRET_TOOL_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn linux_secret_tool_clear_with(
    program: &Path,
    purpose: &str,
    timeout: Duration,
) -> io::Result<()> {
    use std::process::Command;

    let mut command = Command::new(program);
    command.arg("clear").args(secret_tool_base_args(purpose));
    let output = crate::run_command_output(&mut command, timeout)?;
    if output.status.success() || (output.status.code() == Some(1) && output.stderr.is_empty()) {
        return Ok(());
    }
    Err(command_status_error("secret-tool clear", &output.stderr))
}

#[cfg(target_os = "linux")]
fn trim_single_trailing_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    bytes
}

#[cfg(target_os = "linux")]
fn command_status_error(operation: &str, stderr: &[u8]) -> io::Error {
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    let message = if detail.is_empty() {
        format!("{operation} failed")
    } else {
        format!("{operation} failed: {detail}")
    };
    io::Error::other(message)
}

#[cfg(target_os = "linux")]
fn read_bounded(mut reader: impl std::io::Read) -> io::Result<Vec<u8>> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024;
    let mut bytes = Vec::new();
    reader.by_ref().take(LIMIT).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn join_bounded_reader(
    handle: std::thread::JoinHandle<io::Result<Vec<u8>>>,
) -> io::Result<Vec<u8>> {
    handle
        .join()
        .map_err(|_| io::Error::other("secret-tool output reader panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purpose_validation_rejects_empty_control_and_oversized_values() {
        assert!(validate_purpose("").is_err());
        assert!(validate_purpose("account\ntoken").is_err());
        assert!(validate_purpose(&"x".repeat(MAX_SECRET_PURPOSE_BYTES + 1)).is_err());
        assert!(validate_purpose("rudis:session:refresh_token").is_ok());
    }

    #[test]
    fn headless_keeps_no_system_secrets() {
        let headless = Some(crate::HeadlessPolicy { allow_writes: true });
        let purpose = "rudis:session:refresh_token";
        let stored = store_secret_for(headless, purpose, b"value");
        assert_eq!(
            stored.map_err(|error| error.kind()),
            Err(io::ErrorKind::Unsupported)
        );
        assert!(matches!(load_secret_for(headless, purpose), Ok(None)));
        assert!(delete_secret_for(headless, purpose).is_ok());
        assert!(load_secret_for(headless, "").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn secret_tool_attributes_use_rudis_and_do_not_contain_secret_material() {
        let args = secret_tool_base_args("rudis:session:token");
        assert_eq!(args[0], "application");
        assert_eq!(args[1], "rudis");
        assert_eq!(args[2], "purpose");
        assert_eq!(args[3], "rudis:session:token");
        assert!(!args.iter().any(|arg| arg.contains("actual-password")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lookup_trims_only_the_protocol_newline() {
        assert_eq!(trim_single_trailing_newline(b"value\n".to_vec()), b"value");
        assert_eq!(
            trim_single_trailing_newline(b"value\r\n".to_vec()),
            b"value"
        );
        assert_eq!(
            trim_single_trailing_newline(b"value\n\n".to_vec()),
            b"value\n"
        );
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}", crate::next_operation_id()));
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
    fn windows_secret_file_name_uses_sha256_and_fits_ntfs_limit() {
        assert_eq!(
            crate::hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            crate::hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            crate::hex_encode(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let max_purpose = "a".repeat(MAX_SECRET_PURPOSE_BYTES);
        let max_name = windows_secret_file_name(&max_purpose);
        assert_eq!(max_name.len(), 71);
        assert!(max_name.len() <= 255);
        assert!(max_name.ends_with(".secret"));

        let mut other_max_purpose = "a".repeat(MAX_SECRET_PURPOSE_BYTES - 1);
        other_max_purpose.push('b');
        assert_ne!(max_name, windows_secret_file_name(&other_max_purpose));

        let legacy_at_limit = "x".repeat(WINDOWS_LEGACY_SECRET_PURPOSE_MAX_BYTES);
        let legacy_name = windows_legacy_secret_file_name(&legacy_at_limit).unwrap();
        assert!(legacy_name.len() <= 255);
        assert!(
            windows_legacy_secret_file_name(
                &"x".repeat(WINDOWS_LEGACY_SECRET_PURPOSE_MAX_BYTES + 1)
            )
            .is_none()
        );
        assert!(windows_legacy_secret_file_name(&max_purpose).is_none());
    }

    #[test]
    fn windows_secret_storage_migrates_legacy_and_handles_long_purpose() {
        let temp = TempDirGuard::new("rudis-windows-secret-paths");
        let dir = temp.path();

        let short_purpose = "rudis:session:refresh_token";
        let legacy_path = windows_legacy_secret_path_in(dir, short_purpose).unwrap();
        let new_path = windows_secret_path_in(dir, short_purpose);
        assert_ne!(legacy_path, new_path);

        std::fs::write(&legacy_path, b"legacy-blob").unwrap();
        assert_eq!(
            windows_load_protected_in(dir, short_purpose).unwrap(),
            Some(b"legacy-blob".to_vec())
        );

        windows_store_protected_in(dir, short_purpose, b"migrated-blob").unwrap();
        assert!(new_path.exists());
        assert!(!legacy_path.exists());
        assert_eq!(
            windows_load_protected_in(dir, short_purpose).unwrap(),
            Some(b"migrated-blob".to_vec())
        );

        std::fs::write(&legacy_path, b"stale-legacy").unwrap();
        windows_delete_protected_in(dir, short_purpose).unwrap();
        assert!(!new_path.exists());
        assert!(!legacy_path.exists());
        assert_eq!(windows_load_protected_in(dir, short_purpose).unwrap(), None);

        let long_purpose = "p".repeat(MAX_SECRET_PURPOSE_BYTES);
        windows_store_protected_in(dir, &long_purpose, b"long-blob").unwrap();
        assert_eq!(
            windows_load_protected_in(dir, &long_purpose).unwrap(),
            Some(b"long-blob".to_vec())
        );
        windows_delete_protected_in(dir, &long_purpose).unwrap();
        assert_eq!(windows_load_protected_in(dir, &long_purpose).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn shell_single_quote(path: &Path) -> String {
        path.to_string_lossy().replace('\'', "'\\''")
    }

    #[cfg(target_os = "linux")]
    fn assert_pid_terminated(pid_file: &Path) {
        let pid: libc::pid_t = std::fs::read_to_string(pid_file)
            .expect("hanging script must record its pid before timing out")
            .trim()
            .parse()
            .expect("recorded pid must be an integer");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let rc = unsafe { libc::kill(pid, 0) };
            if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed-out child process {pid} is still alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_store_lookup_and_clear_roundtrip() {
        let temp = TempDirGuard::new("rudis-secret-tool-roundtrip");
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let script = temp.path().join("fake-secret-tool");
        let state_quoted = shell_single_quote(&state_dir);
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\n\
set -eu\n\
STATE='{state_quoted}'\n\
cmd=\"$1\"\n\
case \"$cmd\" in\n\
  store)\n\
    printf '%s\\n' \"$@\" > \"$STATE/store-args.txt\"\n\
    cat > \"$STATE/secret.bin\"\n\
    ;;\n\
  lookup)\n\
    printf '%s\\n' \"$@\" > \"$STATE/lookup-args.txt\"\n\
    if [ ! -f \"$STATE/secret.bin\" ]; then\n\
      exit 1\n\
    fi\n\
    cat \"$STATE/secret.bin\"\n\
    printf '\\n'\n\
    ;;\n\
  clear)\n\
    printf '%s\\n' \"$@\" > \"$STATE/clear-args.txt\"\n\
    rm -f \"$STATE/secret.bin\"\n\
    ;;\n\
  *)\n\
    printf 'unexpected subcommand: %s\\n' \"$cmd\" >&2\n\
    exit 2\n\
    ;;\n\
esac\n"
            ),
        );

        let purpose = "rudis:session:refresh-token";
        let secret = b"  line one \n line two\t\n  trailing spaces  ";
        let timeout = Duration::from_secs(5);

        linux_secret_tool_store_with(&script, purpose, secret, timeout).unwrap();
        let store_args = std::fs::read_to_string(state_dir.join("store-args.txt")).unwrap();
        let arg_lines: Vec<&str> = store_args.lines().collect();
        assert_eq!(
            arg_lines,
            vec![
                "store",
                "--label=Rudis secret",
                "application",
                "rudis",
                "purpose",
                purpose,
            ]
        );
        assert_eq!(
            linux_secret_tool_lookup_with(&script, purpose, timeout).unwrap(),
            Some(secret.to_vec())
        );

        let trailing_newline_secret = b"first-line\nsecond-line\n";
        linux_secret_tool_store_with(&script, purpose, trailing_newline_secret, timeout).unwrap();
        assert_eq!(
            linux_secret_tool_lookup_with(&script, purpose, timeout).unwrap(),
            Some(trailing_newline_secret.to_vec())
        );

        linux_secret_tool_clear_with(&script, purpose, timeout).unwrap();
        assert_eq!(
            linux_secret_tool_lookup_with(&script, purpose, timeout).unwrap(),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_lookup_exit_1_without_stderr_returns_none() {
        let temp = TempDirGuard::new("rudis-secret-tool-lookup-none");
        let script = temp.path().join("fake-secret-tool");
        write_executable_script(&script, "#!/bin/sh\nexit 1\n");

        let loaded =
            linux_secret_tool_lookup_with(&script, "rudis:test:missing", Duration::from_secs(5))
                .unwrap();
        assert_eq!(loaded, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_lookup_exit_1_with_stderr_returns_error() {
        let temp = TempDirGuard::new("rudis-secret-tool-lookup-err");
        let script = temp.path().join("fake-secret-tool");
        write_executable_script(
            &script,
            "#!/bin/sh\nprintf 'dbus secret service unavailable\\n' >&2\nexit 1\n",
        );

        let error = linux_secret_tool_lookup_with(
            &script,
            "rudis:test:lookup-error",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("dbus secret service unavailable"),
            "expected stderr text in error, got: {error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_store_exit_1_with_stderr_returns_error() {
        let temp = TempDirGuard::new("rudis-secret-tool-store-err");
        let script = temp.path().join("fake-secret-tool");
        write_executable_script(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf 'keyring locked by user\\n' >&2\nexit 1\n",
        );

        let error = linux_secret_tool_store_with(
            &script,
            "rudis:test:store-error",
            b"secret-value",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("keyring locked by user"),
            "expected stderr text in error, got: {error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_clear_handles_exit_0_empty_exit_1_and_stderr_error() {
        let temp = TempDirGuard::new("rudis-secret-tool-clear");
        let timeout = Duration::from_secs(5);

        let ok_script = temp.path().join("clear-ok");
        write_executable_script(&ok_script, "#!/bin/sh\nexit 0\n");
        linux_secret_tool_clear_with(&ok_script, "rudis:test:clear", timeout).unwrap();

        let absent_script = temp.path().join("clear-absent");
        write_executable_script(&absent_script, "#!/bin/sh\nexit 1\n");
        linux_secret_tool_clear_with(&absent_script, "rudis:test:clear", timeout).unwrap();

        let fail_script = temp.path().join("clear-fail");
        write_executable_script(
            &fail_script,
            "#!/bin/sh\nprintf 'collection is read-only\\n' >&2\nexit 1\n",
        );
        let error =
            linux_secret_tool_clear_with(&fail_script, "rudis:test:clear", timeout).unwrap_err();
        assert!(
            error.to_string().contains("collection is read-only"),
            "expected stderr text in error, got: {error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_tool_store_and_lookup_timeout_kills_child_process() {
        let temp = TempDirGuard::new("rudis-secret-tool-timeout");
        let store_pid_file = temp.path().join("store.pid");
        let lookup_pid_file = temp.path().join("lookup.pid");
        let store_script = temp.path().join("hang-store");
        let lookup_script = temp.path().join("hang-lookup");

        let store_pid_quoted = shell_single_quote(&store_pid_file);
        write_executable_script(
            &store_script,
            &format!(
                "#!/bin/sh\necho $$ > '{store_pid_quoted}.tmp'\nmv '{store_pid_quoted}.tmp' '{store_pid_quoted}'\nexec sleep 5\n"
            ),
        );

        let lookup_pid_quoted = shell_single_quote(&lookup_pid_file);
        write_executable_script(
            &lookup_script,
            &format!(
                "#!/bin/sh\necho $$ > '{lookup_pid_quoted}.tmp'\nmv '{lookup_pid_quoted}.tmp' '{lookup_pid_quoted}'\nexec sleep 5\n"
            ),
        );

        let started = std::time::Instant::now();
        let store_err = linux_secret_tool_store_with(
            &store_script,
            "rudis:test:hang-store",
            b"secret",
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(store_err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_pid_terminated(&store_pid_file);

        let started = std::time::Instant::now();
        let lookup_err = linux_secret_tool_lookup_with(
            &lookup_script,
            "rudis:test:hang-lookup",
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(lookup_err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_pid_terminated(&lookup_pid_file);
    }
}
