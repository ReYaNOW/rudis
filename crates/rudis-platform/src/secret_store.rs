#[cfg(target_os = "linux")]
use crate::resolve_executable;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::io;
#[cfg(any(windows, target_os = "linux"))]
use std::path::PathBuf;

const MAX_SECRET_PURPOSE_BYTES: usize = 512;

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
        crate::atomic_write_secret(&windows_secret_path(purpose), &protected)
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
        let path = windows_secret_path(purpose);
        let protected = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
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
        match std::fs::remove_file(windows_secret_path(purpose)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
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
fn windows_secret_path(purpose: &str) -> PathBuf {
    let encoded = crate::hex_encode(purpose.as_bytes());
    crate::config_dir()
        .join("system-secrets")
        .join(format!("{encoded}.secret"))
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
fn linux_secret_tool_store(purpose: &str, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let program = secret_tool_path()?;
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
    let status = child
        .wait_timeout(Duration::from_secs(30))?
        .ok_or_else(|| {
            let _ = child.terminate(Duration::from_millis(200));
            io::Error::new(io::ErrorKind::TimedOut, "secret-tool store timed out")
        })?;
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
    use std::process::Command;
    use std::time::Duration;

    let mut command = Command::new(secret_tool_path()?);
    command.arg("lookup").args(secret_tool_base_args(purpose));
    let output = crate::run_command_output(&mut command, Duration::from_secs(30))?;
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
    use std::process::Command;
    use std::time::Duration;

    let mut command = Command::new(secret_tool_path()?);
    command.arg("clear").args(secret_tool_base_args(purpose));
    let output = crate::run_command_output(&mut command, Duration::from_secs(30))?;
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
}
