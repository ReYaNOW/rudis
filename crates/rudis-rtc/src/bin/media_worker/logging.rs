//! Rotating file logging, panic crash hook, and lightweight `tracing` subscriber for
//! `rudis-media-worker` (which runs with `stderr(Stdio::null())` and JSON IPC on `stdout`).

use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rudis_platform::{RotatingLogConfig, RotatingLogWriter, ensure_logs_dir, install_panic_hook};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};

const WORKER_LOG_PREFIX: &str = "rudis-media-worker";

#[derive(Default)]
struct EventLineVisitor {
    message: Option<String>,
    fields: String,
}

impl Visit for EventLineVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        } else {
            let _ = write!(self.fields, " {}={value}", field.name());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
}

#[derive(Clone, Debug)]
struct WorkerLogSubscriber {
    writer: RotatingLogWriter,
}

impl WorkerLogSubscriber {
    fn new(writer: RotatingLogWriter) -> Self {
        Self { writer }
    }
}

impl Subscriber for WorkerLogSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let level = *metadata.level();
        level == Level::ERROR || level == Level::WARN || level == Level::INFO
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        let mut visitor = EventLineVisitor::default();
        event.record(&mut visitor);

        let ts = rudis_platform::logging::format_utc_timestamp(SystemTime::now());
        let level = event.metadata().level().as_str();
        let target = event.metadata().target();
        let mut line = String::with_capacity(128);
        let _ = write!(line, "{ts} {level:>5} {target}:");
        if let Some(msg) = visitor.message {
            let _ = write!(line, " {msg}");
        }
        if !visitor.fields.is_empty() {
            line.push_str(&visitor.fields);
        }
        line.push('\n');

        let mut writer = &self.writer;
        let _ = io::Write::write_all(&mut writer, line.as_bytes());
        let _ = io::Write::flush(&mut writer);
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

fn open_worker_log_writer_in(dir: &Path) -> io::Result<RotatingLogWriter> {
    RotatingLogWriter::open(RotatingLogConfig::new(dir, WORKER_LOG_PREFIX))
}

/// Initializes rotating file logging, panic crash reporting, and a global `tracing` subscriber
/// (`INFO`/`WARN`/`ERROR`) for `rudis-media-worker`.
///
/// Degrades cleanly without panicking or writing to `stdout` if the log file cannot be opened.
pub(crate) fn init_worker_logging() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("RUDIS_APP_ROOT").filter(|v| !v.is_empty()) {
        let _ = rudis_platform::set_app_root_override(PathBuf::from(root));
    }
    let logs_dir = ensure_logs_dir().ok()?;
    let writer = open_worker_log_writer_in(&logs_dir).ok()?;
    install_panic_hook(writer.clone(), WORKER_LOG_PREFIX);
    let log_path = writer.current_log_path();
    let _ = tracing::subscriber::set_global_default(WorkerLogSubscriber::new(writer));
    tracing::info!(
        log_path = %log_path.display(),
        "rudis-media-worker logging initialized"
    );
    Some(log_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    struct TempLogDir(PathBuf);

    impl TempLogDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "rudis-media-worker-logging-{label}-{}",
                Uuid::new_v4()
            ));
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
    fn worker_subscriber_writes_info_warn_error_and_filters_debug() {
        let dir = TempLogDir::new("levels");
        let writer = open_worker_log_writer_in(dir.path()).expect("open worker log writer");
        let log_path = writer.current_log_path();
        assert_eq!(log_path, dir.path().join("rudis-media-worker.log"));

        let subscriber = WorkerLogSubscriber::new(writer.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "rudis_rtc::audio", code = 500, "fatal audio error");
            tracing::warn!(target: "rudis_rtc::audio", buffer_size = 480, "wasapi fallback");
            tracing::info!(target: "rudis_media_worker", "worker ready");
            tracing::debug!(target: "rudis_rtc::audio", "debug suppressed");
            tracing::trace!(target: "rudis_rtc::audio", "trace suppressed");
        });

        writer.flush_all().expect("flush worker log");
        let contents = fs::read_to_string(&log_path).expect("read worker log");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 3, "expected exactly 3 lines: {contents}");
        assert!(contents.contains("ERROR rudis_rtc::audio: fatal audio error code=500"));
        assert!(contents.contains("WARN rudis_rtc::audio: wasapi fallback buffer_size=480"));
        assert!(contents.contains("INFO rudis_media_worker: worker ready"));
        assert!(!contents.contains("debug suppressed"));
        assert!(!contents.contains("trace suppressed"));
        for line in lines {
            assert!(
                line.contains('T') && line.contains('Z'),
                "expected UTC timestamp in worker log line: {line}"
            );
        }
    }

    #[test]
    fn worker_log_open_error_degrades_cleanly_without_panic() {
        let dir = TempLogDir::new("error");
        let file_not_dir = dir.path().join("occupied");
        fs::write(&file_not_dir, b"not a dir").expect("write occupying file");
        assert!(open_worker_log_writer_in(&file_not_dir).is_err());
    }
}
