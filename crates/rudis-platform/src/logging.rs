//! Rotating file logging and panic crash reporting for desktop clients.

use std::backtrace::Backtrace;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_MAX_FILES: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotatingLogConfig {
    pub dir: PathBuf,
    pub file_prefix: String,
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl RotatingLogConfig {
    pub fn new(dir: impl Into<PathBuf>, file_prefix: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            file_prefix: file_prefix.into(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
        }
    }
}

impl Default for RotatingLogConfig {
    fn default() -> Self {
        Self::new(crate::dirs::logs_dir(), "rudis")
    }
}

#[derive(Debug)]
struct RotatingLogState {
    file: Option<File>,
    current_size: u64,
}

#[derive(Debug)]
struct RotatingLogInner {
    dir: PathBuf,
    file_prefix: String,
    max_file_bytes: u64,
    max_files: usize,
    state: Mutex<RotatingLogState>,
}

impl RotatingLogInner {
    fn active_log_path(&self) -> PathBuf {
        self.dir.join(format!("{}.log", self.file_prefix))
    }

    fn archived_log_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.log.{index}", self.file_prefix))
    }

    fn lock_state(&self) -> MutexGuard<'_, RotatingLogState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn open_append_file(&self) -> io::Result<(File, u64)> {
        let path = self.active_log_path();
        let file = open_log_file(&path, false)?;
        let size = file.metadata()?.len();
        Ok((file, size))
    }

    fn open_truncated_file(&self) -> io::Result<File> {
        let path = self.active_log_path();
        open_log_file(&path, true)
    }

    fn ensure_open(&self, state: &mut RotatingLogState) -> io::Result<()> {
        if state.file.is_none() {
            let (file, size) = self.open_append_file()?;
            state.file = Some(file);
            state.current_size = size;
        }
        Ok(())
    }

    fn rotate_locked(&self, state: &mut RotatingLogState) -> io::Result<()> {
        if let Some(mut file) = state.file.take() {
            file.flush()?;
        }

        if self.max_files <= 1 {
            let file = self.open_truncated_file()?;
            state.file = Some(file);
            state.current_size = 0;
            return Ok(());
        }

        let oldest = self.archived_log_path(self.max_files - 1);
        remove_if_exists(&oldest)?;

        for index in (1..self.max_files - 1).rev() {
            let src = self.archived_log_path(index);
            let dst = self.archived_log_path(index + 1);
            rename_if_exists(&src, &dst)?;
        }

        let active = self.active_log_path();
        let first_archive = self.archived_log_path(1);
        rename_if_exists(&active, &first_archive)?;

        let file = self.open_truncated_file()?;
        state.file = Some(file);
        state.current_size = 0;
        Ok(())
    }

    fn write_bytes_locked(&self, state: &mut RotatingLogState, buf: &[u8]) -> io::Result<usize> {
        self.ensure_open(state)?;
        let Some(file) = state.file.as_mut() else {
            return Err(io::Error::other("rotating log file unavailable"));
        };
        let mut written = 0;
        while written < buf.len() {
            match file.write(&buf[written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write whole buffer to rotating log",
                    ));
                }
                Ok(count) => {
                    written += count;
                    state.current_size = state.current_size.saturating_add(count as u64);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(written)
    }

    fn write_locked(&self, state: &mut RotatingLogState, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        self.ensure_open(state)?;

        let incoming = buf.len() as u64;
        let mut rotation_failed = false;
        if state.current_size > 0
            && state.current_size.saturating_add(incoming) > self.max_file_bytes
            && self.rotate_locked(state).is_err()
        {
            rotation_failed = true;
        }

        let written = self.write_bytes_locked(state, buf)?;
        if rotation_failed && let Some(file) = state.file.as_mut() {
            file.flush()?;
        }
        Ok(written)
    }
}

#[derive(Clone, Debug)]
pub struct RotatingLogWriter {
    inner: Arc<RotatingLogInner>,
}

impl RotatingLogWriter {
    pub fn open(config: RotatingLogConfig) -> io::Result<Self> {
        validate_file_prefix(&config.file_prefix)?;
        fs::create_dir_all(&config.dir)?;

        let inner = RotatingLogInner {
            dir: config.dir,
            file_prefix: config.file_prefix,
            max_file_bytes: config.max_file_bytes,
            max_files: config.max_files.max(1),
            state: Mutex::new(RotatingLogState {
                file: None,
                current_size: 0,
            }),
        };

        let (file, size) = inner.open_append_file()?;
        {
            let mut state = inner.lock_state();
            state.file = Some(file);
            state.current_size = size;
        }

        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn log_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn current_log_path(&self) -> PathBuf {
        self.inner.active_log_path()
    }

    pub fn write_crash_record(&self, report: &str) -> io::Result<()> {
        let mut state = self.inner.lock_state();
        if !report.is_empty() {
            let needs_newline = !report.ends_with('\n');
            let incoming = (report.len() + usize::from(needs_newline)) as u64;
            self.inner.ensure_open(&mut state)?;
            if state.current_size > 0
                && state.current_size.saturating_add(incoming) > self.inner.max_file_bytes
            {
                let _ = self.inner.rotate_locked(&mut state);
            }
            self.inner
                .write_bytes_locked(&mut state, report.as_bytes())?;
            if needs_newline {
                self.inner.write_bytes_locked(&mut state, b"\n")?;
            }
        }
        if let Some(file) = state.file.as_mut() {
            file.flush()?;
            file.sync_all()?;
        }
        Ok(())
    }

    pub fn flush_all(&self) -> io::Result<()> {
        let mut state = self.inner.lock_state();
        if let Some(file) = state.file.as_mut() {
            file.flush()?;
            file.sync_all()?;
        }
        Ok(())
    }
}

impl Write for &RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.inner.lock_state();
        self.inner.write_locked(&mut state, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut state = self.inner.lock_state();
        if let Some(file) = state.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut writer = &*self;
        writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut writer = &*self;
        writer.flush()
    }
}

pub fn install_panic_hook(writer: RotatingLogWriter, app_name: &'static str) {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let timestamp = format_utc_timestamp(SystemTime::now());
        let backtrace = Backtrace::force_capture();
        let report = format_panic_report(app_name, info, &timestamp, &backtrace);
        let _ = writer.write_crash_record(&report);
        prev_hook(info);
    }));
}

fn validate_file_prefix(prefix: &str) -> io::Result<()> {
    if prefix.is_empty()
        || prefix.trim().is_empty()
        || prefix == "."
        || prefix.contains("..")
        || prefix.contains('/')
        || prefix.contains('\\')
        || prefix.contains(':')
        || prefix.chars().any(char::is_control)
        || is_reserved_windows_device_name(prefix)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid log file prefix",
        ));
    }
    let mut components = Path::new(prefix).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid log file prefix",
        )),
    }
}

fn is_reserved_windows_device_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    if base.eq_ignore_ascii_case("CON")
        || base.eq_ignore_ascii_case("PRN")
        || base.eq_ignore_ascii_case("AUX")
        || base.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && matches!(bytes[3], b'1'..=b'9')
        && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
}

fn open_log_file(path: &Path, truncate: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true);
    if truncate {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn rename_if_exists(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn format_panic_report(
    app_name: &str,
    info: &PanicHookInfo<'_>,
    timestamp: &str,
    backtrace: &Backtrace,
) -> String {
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let thread_id = thread.id();

    let payload = if let Some(msg) = info.payload().downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = info.payload().downcast_ref::<String>() {
        msg.clone()
    } else {
        "<non-string panic payload>".to_owned()
    };

    let mut report = String::with_capacity(512);
    let _ = writeln!(report, "=== PANIC REPORT ===");
    let _ = writeln!(report, "timestamp: {timestamp}");
    let _ = writeln!(report, "app: {app_name}");
    let _ = writeln!(report, "thread: {thread_name} ({thread_id:?})");
    if let Some(location) = info.location() {
        let _ = writeln!(
            report,
            "location: {}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        );
    } else {
        let _ = writeln!(report, "location: <unknown>");
    }
    let _ = writeln!(report, "message: {payload}");
    let _ = writeln!(report, "backtrace:\n{backtrace}");
    let _ = writeln!(report, "=== END PANIC REPORT ===");
    report
}

pub fn format_utc_timestamp(now: SystemTime) -> String {
    let duration = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(std::time::Duration::ZERO);
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();

    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Converts days since 1970-01-01 to proleptic Gregorian (year, month, day).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    struct TempLogDir(PathBuf);

    impl TempLogDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rudis-logging-test-{label}-{}",
                crate::next_operation_id()
            ));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn basic_write_and_current_log_path() {
        let dir = TempLogDir::new("basic");
        let config = RotatingLogConfig::new(dir.path(), "rudis-desktop");
        let mut writer = RotatingLogWriter::open(config).expect("open rotating log");

        assert_eq!(writer.log_dir(), dir.path());
        assert_eq!(
            writer.current_log_path(),
            dir.path().join("rudis-desktop.log")
        );

        writeln!(writer, "hello world").expect("write via owned writer");
        let mut writer_ref = &writer;
        writeln!(writer_ref, "second line").expect("write via shared ref");
        writer.flush_all().expect("flush_all");

        let content = fs::read_to_string(writer.current_log_path()).expect("read active log");
        assert_eq!(content, "hello world\nsecond line\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(writer.current_log_path())
                .expect("log metadata")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o077,
                0,
                "log file should not be group/world readable"
            );
        }
    }

    #[test]
    fn rotation_orders_archives_and_prunes_oldest() {
        let dir = TempLogDir::new("rotation");
        let config = RotatingLogConfig {
            dir: dir.path().to_path_buf(),
            file_prefix: "client".to_string(),
            max_file_bytes: 10,
            max_files: 3,
        };
        let mut writer = RotatingLogWriter::open(config).expect("open rotating log");

        writer.write_all(b"gen-1\n").expect("write gen 1");
        writer.write_all(b"gen-2\n").expect("write gen 2");
        writer.write_all(b"gen-3\n").expect("write gen 3");
        writer.write_all(b"gen-4\n").expect("write gen 4");
        writer.flush().expect("flush");

        assert_eq!(
            fs::read_to_string(dir.path().join("client.log")).expect("read .log"),
            "gen-4\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("client.log.1")).expect("read .log.1"),
            "gen-3\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("client.log.2")).expect("read .log.2"),
            "gen-2\n"
        );
        assert!(!dir.path().join("client.log.3").exists());
    }

    #[test]
    fn max_files_one_truncates_without_archives() {
        let dir = TempLogDir::new("max1");
        let config = RotatingLogConfig {
            dir: dir.path().to_path_buf(),
            file_prefix: "single".to_string(),
            max_file_bytes: 8,
            max_files: 1,
        };
        let mut writer = RotatingLogWriter::open(config).expect("open rotating log");

        writer.write_all(b"first!\n").expect("write first");
        writer.write_all(b"second\n").expect("write second");
        writer.flush().expect("flush");

        assert_eq!(
            fs::read_to_string(dir.path().join("single.log")).expect("read .log"),
            "second\n"
        );
        assert!(!dir.path().join("single.log.1").exists());
    }

    #[test]
    fn oversized_single_write_does_not_loop_or_drop_data() {
        let dir = TempLogDir::new("oversized");
        let config = RotatingLogConfig {
            dir: dir.path().to_path_buf(),
            file_prefix: "big".to_string(),
            max_file_bytes: 16,
            max_files: 3,
        };
        let mut writer = RotatingLogWriter::open(config).expect("open rotating log");

        let huge = "X".repeat(128) + "\n";
        writer
            .write_all(huge.as_bytes())
            .expect("write huge on empty");
        assert_eq!(
            fs::read_to_string(dir.path().join("big.log")).expect("read active"),
            huge
        );
        assert!(!dir.path().join("big.log.1").exists());

        let huge2 = "Y".repeat(96) + "\n";
        writer
            .write_all(huge2.as_bytes())
            .expect("write second huge");
        assert_eq!(
            fs::read_to_string(dir.path().join("big.log")).expect("read active after rotate"),
            huge2
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("big.log.1")).expect("read archive"),
            huge
        );
    }

    #[test]
    fn rejects_invalid_file_prefixes() {
        let dir = TempLogDir::new("invalid-prefix");
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../evil",
            "a/b",
            r"a\b",
            "foo..bar",
            "c:log",
            "bad\0name",
        ] {
            let config = RotatingLogConfig::new(dir.path(), bad);
            let err = RotatingLogWriter::open(config)
                .expect_err(&format!("expected error for prefix {bad:?}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "prefix {bad:?}");
        }
    }

    #[test]
    fn rejects_windows_reserved_device_name_prefixes() {
        let dir = TempLogDir::new("win-reserved-prefix");
        for bad in [
            "CON", "con", "NUL", "NUL ", "AUX", "PRN", "COM1", "com1", "COM9", "LPT1", "LPT9",
            "con.txt", "con .txt", "lpt5.log",
        ] {
            let config = RotatingLogConfig::new(dir.path(), bad);
            let err = RotatingLogWriter::open(config)
                .expect_err(&format!("expected error for reserved prefix {bad:?}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "prefix {bad:?}");
        }
        assert!(
            !dir.path().exists(),
            "log directory must not be created when prefix validation fails"
        );

        for ok in ["console", "rudis-desktop", "com10", "lpt0"] {
            let config = RotatingLogConfig::new(dir.path(), ok);
            let writer = RotatingLogWriter::open(config)
                .unwrap_or_else(|err| panic!("expected valid prefix {ok:?}, got {err}"));
            assert_eq!(
                writer.current_log_path(),
                dir.path().join(format!("{ok}.log"))
            );
        }
    }

    #[test]
    fn write_crash_record_flushes_to_disk() {
        let dir = TempLogDir::new("crash");
        let config = RotatingLogConfig::new(dir.path(), "crash");
        let writer = RotatingLogWriter::open(config).expect("open rotating log");

        writer
            .write_crash_record("=== PANIC REPORT ===\nboom")
            .expect("write crash record");

        let content = fs::read_to_string(writer.current_log_path()).expect("read crash log");
        assert_eq!(content, "=== PANIC REPORT ===\nboom\n");
    }

    #[test]
    fn concurrent_writes_with_rotation_preserve_complete_lines() {
        let dir = TempLogDir::new("concurrent");
        let config = RotatingLogConfig {
            dir: dir.path().to_path_buf(),
            file_prefix: "multi".to_string(),
            max_file_bytes: 256,
            max_files: 4,
        };
        let writer = RotatingLogWriter::open(config).expect("open rotating log");

        let thread_count = 6;
        let lines_per_thread = 40;
        let mut handles = Vec::new();
        for tid in 0..thread_count {
            let mut w = writer.clone();
            handles.push(thread::spawn(move || {
                for seq in 0..lines_per_thread {
                    let line = format!("T{tid:02}-S{seq:03}-payload\n");
                    w.write_all(line.as_bytes()).expect("concurrent write");
                }
            }));
        }

        for handle in handles {
            handle.join().expect("thread join");
        }
        writer.flush_all().expect("flush_all");

        let mut total_lines = 0usize;
        for name in ["multi.log", "multi.log.1", "multi.log.2", "multi.log.3"] {
            let path = dir.path().join(name);
            if !path.exists() {
                continue;
            }
            let content = fs::read_to_string(&path).expect("read rotated file");
            for line in content.lines() {
                assert!(
                    line.starts_with('T') && line.ends_with("-payload") && line.len() == 16,
                    "corrupted or interleaved line in {name}: {line:?}"
                );
                total_lines += 1;
            }
        }
        assert!(total_lines > 0, "expected persisted log lines");
        assert!(!dir.path().join("multi.log.4").exists());
    }

    #[test]
    fn utc_timestamp_formatting_handles_epoch_and_leap_day() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z = 1709210096.789s
        let leap = UNIX_EPOCH + Duration::new(1_709_210_096, 789_000_000);
        assert_eq!(format_utc_timestamp(leap), "2024-02-29T12:34:56.789Z");
    }

    #[test]
    fn rotation_failure_falls_back_to_append_for_writes_and_crash_records() {
        let dir = TempLogDir::new("rotate-fallback");
        let config = RotatingLogConfig {
            dir: dir.path().to_path_buf(),
            file_prefix: "blocked".to_string(),
            max_file_bytes: 12,
            max_files: 2,
        };
        let mut writer = RotatingLogWriter::open(config).expect("open rotating log");

        // Block rotation by placing a non-empty directory at the archive slot (`blocked.log.1`).
        let blocker = dir.path().join("blocked.log.1");
        fs::create_dir_all(&blocker).expect("create blocker dir");
        fs::write(blocker.join("lock"), b"busy").expect("create blocker child");

        writer.write_all(b"first-line!\n").expect("write first");
        writer
            .write_all(b"second-line\n")
            .expect("write should fall back to append when rotation fails");
        writer
            .write_all(b"third-line!\n")
            .expect("subsequent write should still append");
        writer
            .write_crash_record("=== PANIC REPORT ===\ncrash-body")
            .expect("crash record should append when rotation fails");

        let active = fs::read_to_string(writer.current_log_path()).expect("read active log");
        assert!(active.contains("first-line!\n"));
        assert!(active.contains("second-line\n"));
        assert!(active.contains("third-line!\n"));
        assert!(active.contains("=== PANIC REPORT ===\ncrash-body\n"));

        // Once the blocker is cleared, normal rotation resumes cleanly.
        fs::remove_dir_all(&blocker).expect("remove blocker dir");
        writer
            .write_all(b"after-unblock\n")
            .expect("write after unblock");
        writer.flush().expect("flush after unblock");

        assert_eq!(
            fs::read_to_string(dir.path().join("blocked.log")).expect("read rotated active"),
            "after-unblock\n"
        );
        let archived =
            fs::read_to_string(dir.path().join("blocked.log.1")).expect("read archived log");
        assert!(archived.contains("=== PANIC REPORT ===\ncrash-body\n"));
    }
}
