//! Server structured logging (`text` / `json` via `RUDIS_LOG_FORMAT`) with
//! span-field propagation (including `request_id`).

use std::fmt;

use chrono::{SecondsFormat, Utc};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer};

/// Output format for server logs, configured via `RUDIS_LOG_FORMAT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    /// Parses `RUDIS_LOG_FORMAT`: `"json"` (case-insensitive, trimmed) selects JSON;
    /// anything else or unset selects text format.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("json") => Self::Json,
            _ => Self::Text,
        }
    }

    /// Reads `RUDIS_LOG_FORMAT` from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::parse(std::env::var("RUDIS_LOG_FORMAT").ok().as_deref())
    }
}

#[derive(Debug, Default)]
struct SpanFields {
    fields: serde_json::Map<String, serde_json::Value>,
}

struct JsonVisitor<'a> {
    fields: &'a mut serde_json::Map<String, serde_json::Value>,
}

impl Visit for JsonVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        let json_val = serde_json::Number::from_f64(value).map_or_else(
            || serde_json::Value::String(value.to_string()),
            serde_json::Value::Number,
        );
        self.fields.insert(field.name().to_owned(), json_val);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.insert(
            field.name().to_owned(),
            serde_json::Value::Number(serde_json::Number::from(value)),
        );
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.insert(
            field.name().to_owned(),
            serde_json::Value::Number(serde_json::Number::from(value)),
        );
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_owned(), serde_json::Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.insert(
            field.name().to_owned(),
            serde_json::Value::String(value.to_owned()),
        );
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields.insert(
            field.name().to_owned(),
            serde_json::Value::String(value.to_string()),
        );
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields.insert(
            field.name().to_owned(),
            serde_json::Value::String(format!("{value:?}")),
        );
    }
}

/// Captures structured fields attached to tracing spans so [`JsonEventFormatter`]
/// can include active span attributes (such as `request_id`, `method`, `path`)
/// in every emitted JSON log line.
pub struct SpanFieldsLayer;

impl<S> Layer<S> for SpanFieldsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut span_fields = SpanFields::default();
            let mut visitor = JsonVisitor {
                fields: &mut span_fields.fields,
            };
            attrs.record(&mut visitor);
            span.extensions_mut().insert(span_fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut exts = span.extensions_mut();
            if let Some(span_fields) = exts.get_mut::<SpanFields>() {
                let mut visitor = JsonVisitor {
                    fields: &mut span_fields.fields,
                };
                values.record(&mut visitor);
            } else {
                let mut span_fields = SpanFields::default();
                let mut visitor = JsonVisitor {
                    fields: &mut span_fields.fields,
                };
                values.record(&mut visitor);
                exts.insert(span_fields);
            }
        }
    }
}

/// Lightweight single-line JSON event formatter built on `serde_json::Map`.
///
/// Emits `ts` (UTC RFC3339), `level`, `target`, optional `request_id`, `message`,
/// and any remaining structured fields from active spans and the event itself.
pub struct JsonEventFormatter;

impl<S, N> FormatEvent<S, N> for JsonEventFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let mut merged = serde_json::Map::new();

        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                let exts = span.extensions();
                if let Some(span_fields) = exts.get::<SpanFields>() {
                    for (k, v) in &span_fields.fields {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
        }

        let mut event_fields = serde_json::Map::new();
        let mut visitor = JsonVisitor {
            fields: &mut event_fields,
        };
        event.record(&mut visitor);
        for (k, v) in event_fields {
            merged.insert(k, v);
        }

        let request_id = merged.remove("request_id");
        let message = merged
            .remove("message")
            .unwrap_or_else(|| serde_json::Value::String(String::new()));

        let mut obj = serde_json::Map::new();
        obj.insert(
            "ts".to_owned(),
            serde_json::Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        obj.insert(
            "level".to_owned(),
            serde_json::Value::String(meta.level().as_str().to_owned()),
        );
        obj.insert(
            "target".to_owned(),
            serde_json::Value::String(meta.target().to_owned()),
        );
        if let Some(req_id) = request_id {
            obj.insert("request_id".to_owned(), req_id);
        }
        obj.insert("message".to_owned(), message);

        for (k, v) in merged {
            if !matches!(k.as_str(), "ts" | "level" | "target") {
                obj.insert(k, v);
            }
        }

        let line =
            serde_json::to_string(&serde_json::Value::Object(obj)).map_err(|_| fmt::Error)?;
        fmt::Write::write_str(&mut writer, &line)?;
        fmt::Write::write_char(&mut writer, '\n')
    }
}

/// Initializes global tracing subscriber using `RUDIS_LOG_FORMAT` (`text` or `json`)
/// and `RUST_LOG` (defaulting to `"info"`).
pub fn init_tracing() {
    let format = LogFormat::from_env();
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    match format {
        LogFormat::Text => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .try_init();
        }
        LogFormat::Json => {
            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(SpanFieldsLayer)
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .event_format(JsonEventFormatter),
                )
                .try_init();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct BufMakeWriter(Arc<Mutex<Vec<u8>>>);

    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().expect("lock log buffer");
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufMakeWriter {
        type Writer = BufWriter;

        fn make_writer(&'a self) -> Self::Writer {
            BufWriter(Arc::clone(&self.0))
        }
    }

    #[test]
    fn log_format_parse_defaults_to_text_and_accepts_json() {
        assert_eq!(LogFormat::parse(None), LogFormat::Text);
        assert_eq!(LogFormat::parse(Some("")), LogFormat::Text);
        assert_eq!(LogFormat::parse(Some("text")), LogFormat::Text);
        assert_eq!(LogFormat::parse(Some("pretty")), LogFormat::Text);
        assert_eq!(LogFormat::parse(Some("json")), LogFormat::Json);
        assert_eq!(LogFormat::parse(Some("  JSON  ")), LogFormat::Json);
    }

    #[test]
    fn json_event_formatter_emits_valid_json_with_span_request_id() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::registry().with(SpanFieldsLayer).with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(BufMakeWriter(Arc::clone(&buf)))
                .event_format(JsonEventFormatter),
        );

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "http_request",
                request_id = "req-1234",
                method = "GET",
                path = "/api/v1/healthz",
            );
            let _enter = span.enter();
            tracing::info!(status = 200u16, latency_ms = 12u64, "http response");
        });

        let raw = String::from_utf8(buf.lock().expect("lock log buffer").clone())
            .expect("valid utf8 json log");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(lines[0]).expect("valid json line");
        assert!(
            parsed
                .get("ts")
                .and_then(serde_json::Value::as_str)
                .is_some()
        );
        assert_eq!(parsed["level"], "INFO");
        assert_eq!(parsed["request_id"], "req-1234");
        assert_eq!(parsed["method"], "GET");
        assert_eq!(parsed["path"], "/api/v1/healthz");
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["latency_ms"], 12);
        assert_eq!(parsed["message"], "http response");
    }
}
