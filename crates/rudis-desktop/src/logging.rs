//! Dual-layer logging (`stderr` + rotating log file) and panic hook setup for `rudis-desktop`.

use rudis_core::diagnostics::{
    build_pending_crash_marker, encode_pending_crash_marker, pending_crash_storage_path,
};
use rudis_platform::{
    RotatingLogConfig, RotatingLogWriter, app_paths, atomic_write_secret, ensure_logs_dir,
    install_panic_hook,
};
use std::backtrace::Backtrace;
use std::io;
use std::panic::{AssertUnwindSafe, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt, registry};
use uuid::Uuid;

const DESKTOP_LOG_PREFIX: &str = "rudis-desktop";
const FILE_LOG_ENV_VAR: &str = "RUDIS_FILE_LOG";
const DEFAULT_STDERR_LOG_FILTER: &str = "warn";
const DEFAULT_FILE_LOG_FILTER: &str =
    "warn,rudis_desktop=info,rudis_core=info,rudis_rtc=info,rudis_platform=info,rudis_ui=warn";

/// Zero-allocation [`MakeWriter`] adapter borrowing a [`RotatingLogWriter`] directly.
#[derive(Clone, Debug)]
struct RotatingMakeWriter(RotatingLogWriter);

impl<'a> MakeWriter<'a> for RotatingMakeWriter {
    type Writer = &'a RotatingLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        &self.0
    }
}

fn stderr_env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::builder().parse_lossy(DEFAULT_STDERR_LOG_FILTER))
}

fn file_env_filter() -> EnvFilter {
    file_env_filter_from_value(std::env::var(FILE_LOG_ENV_VAR).ok().as_deref())
}

fn file_env_filter_from_value(value: Option<&str>) -> EnvFilter {
    if let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(parsed) = EnvFilter::try_new(raw)
    {
        return parsed;
    }
    EnvFilter::builder().parse_lossy(DEFAULT_FILE_LOG_FILTER)
}

fn open_desktop_log_writer() -> io::Result<RotatingLogWriter> {
    let logs_dir = ensure_logs_dir()?;
    RotatingLogWriter::open(RotatingLogConfig::new(logs_dir, DESKTOP_LOG_PREFIX))
}

fn build_dual_subscriber(
    writer: RotatingLogWriter,
    stderr_filter: EnvFilter,
    file_filter: EnvFilter,
) -> impl tracing::Subscriber + Send + Sync + 'static {
    let stderr_layer = fmt::layer()
        .with_writer(io::stderr)
        .with_target(false)
        .with_filter(stderr_filter);

    let file_layer = fmt::layer()
        .with_writer(RotatingMakeWriter(writer))
        .with_ansi(false)
        .with_level(true)
        .with_target(true)
        .with_filter(file_filter);

    registry().with(stderr_layer).with(file_layer)
}

fn init_stderr_only_tracing() {
    let _ = fmt()
        .with_writer(io::stderr)
        .with_env_filter(stderr_env_filter())
        .with_target(false)
        .try_init();
}

fn format_panic_summary(info: &PanicHookInfo<'_>) -> String {
    let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "non-string panic payload"
    };
    match info.location() {
        Some(loc) => format!(
            "panic at {}:{}:{}: {msg}",
            loc.file(),
            loc.line(),
            loc.column()
        ),
        None => format!("panic: {msg}"),
    }
}

static IN_CRASH_MARKER_HOOK: AtomicBool = AtomicBool::new(false);

struct CrashHookGuard;

impl CrashHookGuard {
    fn try_enter() -> Option<Self> {
        IN_CRASH_MARKER_HOOK
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for CrashHookGuard {
    fn drop(&mut self) {
        IN_CRASH_MARKER_HOOK.store(false, Ordering::Release);
    }
}

fn persist_panic_crash_marker(
    state_dir: &Path,
    log_path: Option<&Path>,
    panic_summary: &str,
    backtrace_text: &str,
) -> io::Result<PathBuf> {
    let marker = build_pending_crash_marker(panic_summary, log_path, None, Some(backtrace_text));
    let bytes =
        encode_pending_crash_marker(&marker).map_err(|err| io::Error::other(err.to_string()))?;
    let mut target = state_dir.to_path_buf();
    for segment in pending_crash_storage_path(Uuid::new_v4()).split('/') {
        target.push(segment);
    }
    atomic_write_secret(&target, &bytes)?;
    Ok(target)
}

fn install_crash_marker_panic_hook(log_path: Option<PathBuf>) {
    let state_dir = app_paths().state;
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(_guard) = CrashHookGuard::try_enter() {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let summary = format_panic_summary(info);
                let backtrace = Backtrace::force_capture();
                let extra = format!("{summary}\nbacktrace:\n{backtrace}");
                let _ =
                    persist_panic_crash_marker(&state_dir, log_path.as_deref(), &summary, &extra);
            }));
        }
        prev_hook(info);
    }));
}

/// Initializes desktop tracing with stderr + rotating file logging and panic reporting.
///
/// Falls back cleanly to stderr-only logging without panicking if the log file cannot be opened.
pub fn init_desktop_logging() -> Option<PathBuf> {
    match open_desktop_log_writer() {
        Ok(writer) => {
            install_panic_hook(writer.clone(), DESKTOP_LOG_PREFIX);
            let log_path = writer.current_log_path();
            install_crash_marker_panic_hook(Some(log_path.clone()));
            let _ =
                build_dual_subscriber(writer, stderr_env_filter(), file_env_filter()).try_init();
            tracing::info!(
                log_path = %log_path.display(),
                "rudis-desktop logging initialized"
            );
            Some(log_path)
        }
        Err(error) => {
            init_stderr_only_tracing();
            install_crash_marker_panic_hook(None);
            eprintln!("Rudis file logging unavailable, falling back to stderr: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TempLogDir(PathBuf);

    impl TempLogDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("rudis-desktop-logging-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp log dir");
            Self(dir)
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
    fn file_env_filter_uses_override_or_falls_back_to_default() {
        let default_filter = file_env_filter_from_value(None).to_string();
        assert!(default_filter.contains("rudis_desktop=info"));
        assert!(default_filter.contains("rudis_core=info"));
        assert!(default_filter.contains("rudis_rtc=info"));
        assert!(default_filter.contains("rudis_platform=info"));
        assert!(default_filter.contains("rudis_ui=warn"));

        assert_eq!(
            file_env_filter_from_value(Some("   ")).to_string(),
            default_filter
        );
        assert_eq!(
            file_env_filter_from_value(Some("rudis_rtc=notalevel")).to_string(),
            default_filter
        );

        let custom = file_env_filter_from_value(Some("warn,rudis_rtc=debug")).to_string();
        assert!(custom.contains("rudis_rtc=debug"));
    }

    #[test]
    fn file_layer_writes_plain_formatted_events_and_respects_filter() {
        let temp_dir = TempLogDir::new("dual");
        let writer =
            RotatingLogWriter::open(RotatingLogConfig::new(temp_dir.path(), DESKTOP_LOG_PREFIX))
                .expect("open rotating log writer");
        let log_path = writer.current_log_path();

        let subscriber = build_dual_subscriber(
            writer.clone(),
            EnvFilter::builder().parse_lossy("error"),
            file_env_filter_from_value(None),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "rudis_rtc::audio", "rtc audio xrun summary");
            tracing::info!(target: "rudis_ui::panel", "ui info filtered out");
            tracing::warn!(target: "rudis_ui::panel", "ui warn preserved");
            tracing::info!(target: "third_party::noise", "third party info filtered out");
        });

        writer.flush_all().expect("flush rotating log writer");
        let contents = fs::read_to_string(&log_path).expect("read rotating log file");

        assert!(
            !contents.contains('\x1b'),
            "file log must not contain ANSI escapes"
        );
        assert!(contents.contains("INFO"));
        assert!(contents.contains("rudis_rtc::audio"));
        assert!(contents.contains("rtc audio xrun summary"));
        assert!(contents.contains("WARN"));
        assert!(contents.contains("rudis_ui::panel"));
        assert!(contents.contains("ui warn preserved"));
        assert!(!contents.contains("ui info filtered out"));
        assert!(!contents.contains("third party info filtered out"));

        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "expected exactly two logged lines: {contents}"
        );
        for line in lines {
            assert!(
                line.contains('T') && line.contains('Z'),
                "expected UTC timestamp in log line: {line}"
            );
        }
    }

    #[test]
    fn persist_panic_crash_marker_writes_sanitized_atomic_marker() {
        let temp_dir = TempLogDir::new("crash-marker");
        let log_path = temp_dir.path().join("rudis-desktop.log");
        fs::write(
            &log_path,
            "2026-12-31T00:00:00Z INFO startup\n2026-12-31T00:00:01Z WARN Authorization: Bearer secret_tok_99\n",
        )
        .expect("write log file");

        let state_dir = temp_dir.path().join("state");
        let written_path = persist_panic_crash_marker(
            &state_dir,
            Some(&log_path),
            "panic at main.rs:10:5: boom password=hidden",
            "0: rudis_desktop::main\n1: std::rt::lang_start",
        )
        .expect("persist crash marker");
        let second_path = persist_panic_crash_marker(
            &state_dir,
            Some(&log_path),
            "panic at main.rs:20:5: second boom",
            "0: rudis_desktop::main",
        )
        .expect("persist second crash marker");

        assert_ne!(written_path, second_path);
        let rel_path = written_path
            .strip_prefix(&state_dir)
            .expect("marker inside state_dir");
        for component in rel_path.components() {
            let segment = component
                .as_os_str()
                .to_str()
                .expect("UTF-8 crash marker path segment");
            rudis_platform::validate_child_name_for_platform(
                segment,
                rudis_platform::PlatformKind::Windows,
            )
            .expect("crash marker path segment must be Windows-safe");
        }
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        assert!(rudis_core::diagnostics::is_pending_crash_path(&rel));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&written_path)
                .expect("stat marker")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(written_path.parent().expect("marker parent"))
                .expect("stat marker dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let raw = fs::read(&written_path).expect("read written crash marker");
        let decoded = rudis_core::diagnostics::decode_pending_crash_marker(&raw)
            .expect("decode written crash marker");
        assert!(decoded.summary.contains("panic at main.rs:10:5"));
        assert!(!decoded.summary.contains("hidden"));
        assert!(!decoded.log_excerpt.contains("secret_tok_99"));
        assert!(decoded.log_excerpt.contains("rudis_desktop::main"));
    }
}
