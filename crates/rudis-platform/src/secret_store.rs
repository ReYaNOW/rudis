#[cfg(target_os = "linux")]
use crate::resolve_executable;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(any(windows, target_os = "linux"))]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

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

    #[cfg(target_os = "linux")]
    struct TempDirGuard(PathBuf);

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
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
