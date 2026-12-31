//! Dual-layer logging (`stderr` + rotating log file) and panic hook setup for `rudis-desktop`.

use rudis_platform::{RotatingLogConfig, RotatingLogWriter, ensure_logs_dir, install_panic_hook};
use std::io;
use std::path::PathBuf;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt, registry};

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

/// Initializes desktop tracing with stderr + rotating file logging and panic reporting.
///
/// Falls back cleanly to stderr-only logging without panicking if the log file cannot be opened.
pub fn init_desktop_logging() -> Option<PathBuf> {
    match open_desktop_log_writer() {
        Ok(writer) => {
            install_panic_hook(writer.clone(), DESKTOP_LOG_PREFIX);
            let log_path = writer.current_log_path();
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
            eprintln!("Rudis file logging unavailable, falling back to stderr: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use uuid::Uuid;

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
}
