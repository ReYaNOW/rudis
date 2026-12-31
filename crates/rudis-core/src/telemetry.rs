//! Lightweight client-side telemetry collector with bounded ring buffer and throttling.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use chrono::Utc;
use rudis_proto::{
    MAX_TELEMETRY_BATCH_EVENTS, MAX_TELEMETRY_ERROR_CODE_LEN, MAX_TELEMETRY_META_LEN,
    MAX_TELEMETRY_MS, TelemetryBatchRequest, TelemetryEventInput, TelemetryEventKind,
};
use uuid::Uuid;

use crate::traits::CallPipelineTelemetry;

/// Maximum number of telemetry events buffered in memory before oldest events are dropped.
pub const MAX_BUFFERED_EVENTS: usize = MAX_TELEMETRY_BATCH_EVENTS;
/// Minimum interval between consecutive `CallSample` events.
pub const CALL_SAMPLE_MIN_INTERVAL: Duration = Duration::from_secs(15);
/// Periodic background flush interval for buffered telemetry events.
pub const TELEMETRY_FLUSH_INTERVAL: Duration = Duration::from_secs(45);
/// Periodic interval for `tracing::info!` call pipeline latency summaries during an active call.
pub const PIPELINE_LOG_SUMMARY_INTERVAL: Duration = Duration::from_secs(10);

/// Positive deltas between consecutive [`CallPipelineTelemetry`] snapshots for xrun/drop/error counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineCounterDeltas {
    pub capture_overflow_events: u64,
    pub capture_dropped_samples: u64,
    pub mixer_overflow_events: u64,
    pub mixer_dropped_samples: u64,
    pub playout_overflow_events: u64,
    pub playout_dropped_samples: u64,
    pub playout_underrun_events: u64,
    pub audio_backend_errors: u64,
    pub video_dropped_frames: u64,
}

impl PipelineCounterDeltas {
    /// Returns `true` when at least one error/drop/xrun counter increased since the last snapshot.
    #[must_use]
    pub const fn has_any(&self) -> bool {
        self.capture_overflow_events > 0
            || self.capture_dropped_samples > 0
            || self.mixer_overflow_events > 0
            || self.mixer_dropped_samples > 0
            || self.playout_overflow_events > 0
            || self.playout_dropped_samples > 0
            || self.playout_underrun_events > 0
            || self.audio_backend_errors > 0
            || self.video_dropped_frames > 0
    }
}

/// Tracks previous [`CallPipelineTelemetry`] counters and summary log throttling for an active call.
#[derive(Clone, Debug, Default)]
pub struct PipelineTelemetryTracker {
    prev: Option<CallPipelineTelemetry>,
    last_summary_logged_at: Option<Instant>,
}

impl PipelineTelemetryTracker {
    /// Creates an empty [`PipelineTelemetryTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears tracked counters and summary throttling state (called when leaving a call).
    pub fn reset(&mut self) {
        self.prev = None;
        self.last_summary_logged_at = None;
    }

    /// Observes a [`CallPipelineTelemetry`] snapshot, emitting immediate `tracing::warn!` on counter
    /// increases and throttled `tracing::info!` latency summaries every ~10 seconds during a call.
    pub fn observe(
        &mut self,
        call_id: Option<Uuid>,
        stats: &CallPipelineTelemetry,
    ) -> (PipelineCounterDeltas, bool) {
        self.observe_at(call_id, stats, Instant::now())
    }

    /// Observes a [`CallPipelineTelemetry`] snapshot at an explicit monotonic timestamp (for testing).
    pub fn observe_at(
        &mut self,
        call_id: Option<Uuid>,
        stats: &CallPipelineTelemetry,
        now: Instant,
    ) -> (PipelineCounterDeltas, bool) {
        let prev = self.prev.as_ref();
        let deltas = PipelineCounterDeltas {
            capture_overflow_events: stats
                .capture_overflow_events
                .saturating_sub(prev.map_or(0, |p| p.capture_overflow_events)),
            capture_dropped_samples: stats
                .capture_dropped_samples
                .saturating_sub(prev.map_or(0, |p| p.capture_dropped_samples)),
            mixer_overflow_events: stats
                .mixer_overflow_events
                .saturating_sub(prev.map_or(0, |p| p.mixer_overflow_events)),
            mixer_dropped_samples: stats
                .mixer_dropped_samples
                .saturating_sub(prev.map_or(0, |p| p.mixer_dropped_samples)),
            playout_overflow_events: stats
                .playout_overflow_events
                .saturating_sub(prev.map_or(0, |p| p.playout_overflow_events)),
            playout_dropped_samples: stats
                .playout_dropped_samples
                .saturating_sub(prev.map_or(0, |p| p.playout_dropped_samples)),
            playout_underrun_events: stats
                .playout_underrun_events
                .saturating_sub(prev.map_or(0, |p| p.playout_underrun_events)),
            audio_backend_errors: stats
                .audio_backend_errors
                .saturating_sub(prev.map_or(0, |p| p.audio_backend_errors)),
            video_dropped_frames: stats
                .video_dropped_frames
                .saturating_sub(prev.map_or(0, |p| p.video_dropped_frames)),
        };

        if deltas.has_any() {
            tracing::warn!(
                call_id = ?call_id,
                capture_overflow_delta = deltas.capture_overflow_events,
                capture_dropped_delta = deltas.capture_dropped_samples,
                mixer_overflow_delta = deltas.mixer_overflow_events,
                mixer_dropped_delta = deltas.mixer_dropped_samples,
                playout_overflow_delta = deltas.playout_overflow_events,
                playout_dropped_delta = deltas.playout_dropped_samples,
                playout_underrun_delta = deltas.playout_underrun_events,
                audio_backend_errors_delta = deltas.audio_backend_errors,
                video_dropped_frames_delta = deltas.video_dropped_frames,
                actual_callback_ms = ?stats.actual_callback_ms,
                "call pipeline xrun/drop/error counters increased"
            );
        }

        let summary_logged = call_id.is_some()
            && self.last_summary_logged_at.is_none_or(|prev_at| {
                now.saturating_duration_since(prev_at) >= PIPELINE_LOG_SUMMARY_INTERVAL
            });
        if summary_logged {
            self.last_summary_logged_at = Some(now);
            tracing::info!(
                call_id = ?call_id,
                audio_capture_ms = ?stats.audio_capture_ms,
                audio_capture_queue_ms = ?stats.audio_capture_queue_ms,
                audio_encode_ms = ?stats.audio_encode_ms,
                network_rtt_ms = ?stats.network_rtt_ms,
                audio_jitter_ms = ?stats.audio_jitter_ms,
                audio_jitter_buffer_ms = ?stats.audio_jitter_buffer_ms,
                audio_playout_delay_ms = ?stats.audio_playout_delay_ms,
                audio_playout_queue_ms = ?stats.audio_playout_queue_ms,
                audio_decode_ms = ?stats.audio_decode_ms,
                audio_loss_pct = ?stats.audio_loss_pct,
                actual_callback_ms = ?stats.actual_callback_ms,
                video_capture_ms = ?stats.video_capture_ms,
                video_encode_ms = ?stats.video_encode_ms,
                video_jitter_buffer_ms = ?stats.video_jitter_buffer_ms,
                video_decode_ms = ?stats.video_decode_ms,
                video_render_ms = ?stats.video_render_ms,
                video_dropped_frames = stats.video_dropped_frames,
                "call pipeline latency summary"
            );
        }

        self.prev = Some(stats.clone());
        (deltas, summary_logged)
    }
}

/// Bounded in-memory telemetry collector for `CoreRuntime`.
#[derive(Clone, Debug)]
pub struct TelemetryCollector {
    enabled: bool,
    events: VecDeque<TelemetryEventInput>,
    last_call_sample_at: Option<Instant>,
    client_version: Option<String>,
    platform: Option<String>,
}

impl Default for TelemetryCollector {
    fn default() -> Self {
        Self::new(true)
    }
}

impl TelemetryCollector {
    /// Creates a new [`TelemetryCollector`] with the given initial `enabled` flag.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            events: VecDeque::with_capacity(MAX_BUFFERED_EVENTS),
            last_call_sample_at: None,
            client_version: sanitize_meta(env!("CARGO_PKG_VERSION")),
            platform: sanitize_meta(std::env::consts::OS),
        }
    }

    /// Returns whether telemetry collection is currently enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables telemetry collection; disabling clears any buffered events.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.clear();
        }
    }

    /// Clears all buffered events and resets call sample throttling state.
    pub fn clear(&mut self) {
        self.events.clear();
        self.last_call_sample_at = None;
    }

    /// Returns the number of currently buffered events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` when there are no buffered events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Records a throttled `CallSample` event (at most once per [`CALL_SAMPLE_MIN_INTERVAL`]).
    ///
    /// Returns `true` if the sample was recorded, or `false` if disabled or throttled.
    pub fn record_call_sample(&mut self, rtt_ms: u32, jitter_ms: u32, loss_pct: f32) -> bool {
        self.record_call_sample_at(rtt_ms, jitter_ms, loss_pct, Instant::now())
    }

    /// Records a throttled `CallSample` using an explicit monotonic timestamp (for testing).
    pub fn record_call_sample_at(
        &mut self,
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        now: Instant,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(prev) = self.last_call_sample_at
            && now.saturating_duration_since(prev) < CALL_SAMPLE_MIN_INTERVAL
        {
            return false;
        }
        self.last_call_sample_at = Some(now);
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::CallSample,
            occurred_at: Utc::now(),
            rtt_ms: Some(clamp_ms(rtt_ms)),
            jitter_ms: Some(clamp_ms(jitter_ms)),
            packet_loss_pct: Some(sanitize_loss_pct(loss_pct)),
            message_e2e_ms: None,
            error_code: None,
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
        });
        true
    }

    /// Records a `CallEnded` event with the final call quality metrics.
    pub fn record_call_ended(
        &mut self,
        rtt_ms: Option<u32>,
        jitter_ms: Option<u32>,
        loss_pct: Option<f32>,
    ) {
        self.last_call_sample_at = None;
        if !self.enabled {
            return;
        }
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::CallEnded,
            occurred_at: Utc::now(),
            rtt_ms: rtt_ms.map(clamp_ms),
            jitter_ms: jitter_ms.map(clamp_ms),
            packet_loss_pct: loss_pct.map(sanitize_loss_pct),
            message_e2e_ms: None,
            error_code: None,
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
        });
    }

    /// Records a `MessageE2e` send latency sample in milliseconds.
    pub fn record_message_e2e(&mut self, duration_ms: u32) {
        if !self.enabled {
            return;
        }
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::MessageE2e,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: Some(clamp_ms(duration_ms)),
            error_code: None,
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
        });
    }

    /// Records a client error event (`WsError`, `RtcError`, `UploadError`) with sanitized code.
    pub fn record_error(&mut self, kind: TelemetryEventKind, error_code: &str) {
        if !self.enabled {
            return;
        }
        let sanitized = sanitize_error_code(error_code);
        self.push_event(TelemetryEventInput {
            kind,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: None,
            error_code: Some(sanitized),
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
        });
    }

    /// Drains up to [`MAX_BUFFERED_EVENTS`] buffered events into a [`TelemetryBatchRequest`].
    #[must_use]
    pub fn take_batch(&mut self) -> Option<TelemetryBatchRequest> {
        if !self.enabled || self.events.is_empty() {
            return None;
        }
        let take_count = self.events.len().min(MAX_BUFFERED_EVENTS);
        let events: Vec<TelemetryEventInput> = self.events.drain(..take_count).collect();
        Some(TelemetryBatchRequest { events })
    }

    fn push_event(&mut self, event: TelemetryEventInput) {
        while self.events.len() >= MAX_BUFFERED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

fn clamp_ms(ms: u32) -> u32 {
    ms.min(MAX_TELEMETRY_MS)
}

fn sanitize_loss_pct(loss_pct: f32) -> f32 {
    if loss_pct.is_finite() {
        loss_pct.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn sanitize_meta(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(MAX_TELEMETRY_META_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Maps a raw WebSocket error message to a closed ASCII telemetry code without PII.
#[must_use]
pub fn normalize_ws_error_code(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("ws-ticket") || lower.contains("ws_ticket") {
        "ws_ticket_failed"
    } else if lower.contains("ws connect") || lower.contains("connect failed") {
        "ws_connect_failed"
    } else if lower.contains("hello send") {
        "ws_hello_send_failed"
    } else if lower.contains("hello_ack") {
        "ws_hello_ack_error"
    } else if lower.contains("malformed") || lower.contains("decode") || lower.contains("json") {
        "ws_decode_error"
    } else if lower.contains("binary") {
        "ws_unexpected_binary"
    } else if lower.contains("ws read") {
        "ws_read_error"
    } else if lower.contains("resync") || lower.contains("/messages") || lower.contains("/chats") {
        "ws_resync_failed"
    } else if lower.contains("reconnecting") {
        "ws_reconnecting"
    } else if lower.contains("closed") || lower.contains("eof") {
        "ws_closed"
    } else {
        "ws_protocol_error"
    }
}

/// Maps a raw RTC/media error message to a closed ASCII telemetry code without PII.
#[must_use]
pub fn normalize_rtc_error_code(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("worker_disconnected") {
        "rtc_worker_disconnected"
    } else if lower.contains("worker_exited") || lower.contains("worker exited") {
        "rtc_worker_exited"
    } else if lower.contains("reconnect") {
        "rtc_reconnect_failed"
    } else if lower.contains("connect") || lower.contains("livekit") || lower.contains("room") {
        "rtc_connect_failed"
    } else if lower.contains("ipc") || lower.contains("stdin") || lower.contains("oversized") {
        "rtc_ipc_error"
    } else if lower.contains("camera") || lower.contains("video") {
        "rtc_video_error"
    } else if lower.contains("audio")
        || lower.contains("mic")
        || lower.contains("device")
        || lower.contains("cpal")
    {
        "rtc_audio_error"
    } else if lower.contains("disconnect") {
        "rtc_disconnected"
    } else {
        "rtc_media_error"
    }
}

/// Sanitizes an error code to at most 64 ASCII-safe, non-control characters.
#[must_use]
pub fn sanitize_error_code(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(MAX_TELEMETRY_ERROR_CODE_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use rudis_proto::validate_telemetry_batch;

    use super::*;

    #[test]
    fn disabled_collector_drops_new_events_and_clears_buffer() {
        let mut collector = TelemetryCollector::new(true);
        collector.record_message_e2e(42);
        assert_eq!(collector.len(), 1);

        collector.set_enabled(false);
        assert!(collector.is_empty());
        assert!(!collector.record_call_sample(20, 5, 0.1));
        collector.record_call_ended(Some(20), Some(5), Some(0.1));
        collector.record_message_e2e(15);
        collector.record_error(TelemetryEventKind::WsError, "ws_closed");
        assert!(collector.is_empty());
        assert!(collector.take_batch().is_none());
    }

    #[test]
    fn buffer_limit_evicts_oldest_events_at_100() {
        let mut collector = TelemetryCollector::new(true);
        for i in 0..125_u32 {
            collector.record_message_e2e(i);
        }
        assert_eq!(collector.len(), MAX_BUFFERED_EVENTS);

        let batch = collector.take_batch().expect("expected non-empty batch");
        assert_eq!(batch.events.len(), MAX_BUFFERED_EVENTS);
        assert_eq!(
            batch.events.first().and_then(|e| e.message_e2e_ms),
            Some(25)
        );
        assert_eq!(
            batch.events.last().and_then(|e| e.message_e2e_ms),
            Some(124)
        );
        assert!(validate_telemetry_batch(&batch).is_ok());
        assert!(collector.is_empty());
    }

    #[test]
    fn call_sample_is_throttled_by_15_seconds() {
        let mut collector = TelemetryCollector::new(true);
        let t0 = Instant::now();

        assert!(collector.record_call_sample_at(30, 4, 0.5, t0));
        assert!(!collector.record_call_sample_at(35, 5, 0.6, t0 + Duration::from_secs(5)));
        assert!(!collector.record_call_sample_at(40, 6, 0.7, t0 + Duration::from_secs(14)));
        assert!(collector.record_call_sample_at(45, 7, 0.8, t0 + Duration::from_secs(15)));
        assert_eq!(collector.len(), 2);

        let batch = collector.take_batch().expect("expected two samples");
        assert_eq!(batch.events[0].rtt_ms, Some(30));
        assert_eq!(batch.events[0].jitter_ms, Some(4));
        assert_eq!(batch.events[1].rtt_ms, Some(45));
        assert_eq!(batch.events[1].jitter_ms, Some(7));
        assert!(validate_telemetry_batch(&batch).is_ok());
    }

    #[test]
    fn error_code_is_sanitized_and_truncated_to_64_ascii_chars() {
        let mut collector = TelemetryCollector::new(true);
        let long_dirty = format!("err\n\r\t\x07_кириллица_{}", "x".repeat(100));
        collector.record_error(TelemetryEventKind::RtcError, &long_dirty);
        collector.record_error(TelemetryEventKind::UploadError, "\n\t\x00   ");

        let batch = collector.take_batch().expect("expected two error events");
        assert_eq!(batch.events.len(), 2);

        let first_code = batch.events[0]
            .error_code
            .as_deref()
            .expect("expected sanitized error code");
        assert_eq!(first_code.len(), MAX_TELEMETRY_ERROR_CODE_LEN);
        assert!(first_code.is_ascii());
        assert!(!first_code.chars().any(char::is_control));
        assert!(first_code.starts_with("err__xxxx"));

        assert_eq!(batch.events[1].error_code.as_deref(), Some("unknown"));
        assert!(batch.events[0].client_version.is_some());
        assert_eq!(
            batch.events[0].platform.as_deref(),
            Some(std::env::consts::OS)
        );
        assert!(validate_telemetry_batch(&batch).is_ok());
    }

    #[test]
    fn clear_empties_buffer_and_resets_call_sample_throttle() {
        let mut collector = TelemetryCollector::new(true);
        let t0 = Instant::now();
        assert!(collector.record_call_sample_at(30, 4, 0.5, t0));
        collector.record_message_e2e(25);
        assert_eq!(collector.len(), 2);

        collector.clear();
        assert!(collector.is_empty());
        assert!(collector.take_batch().is_none());
        // Throttle timestamp is cleared, so immediate sample at the same Instant succeeds.
        assert!(collector.record_call_sample_at(40, 5, 1.0, t0));
        assert_eq!(collector.len(), 1);
    }

    #[test]
    fn error_code_normalizers_return_closed_ascii_codes_without_pii() {
        let ws_resync = normalize_ws_error_code(
            "GET /chats/550e8400-e29b-41d4-a716-446655440000/messages failed during resync: timeout",
        );
        assert_eq!(ws_resync, "ws_resync_failed");
        assert!(!ws_resync.contains("550e8400"));

        assert_eq!(
            normalize_ws_error_code("ws connect failed: tcp error to /home/alice"),
            "ws_connect_failed"
        );
        assert_eq!(
            normalize_ws_error_code("malformed ws frame: expected value at line 1"),
            "ws_decode_error"
        );
        assert_eq!(
            normalize_ws_error_code("unexpected server message for user bob"),
            "ws_protocol_error"
        );

        let rtc_err = normalize_rtc_error_code(
            "failed to open camera /dev/video0 for user alice (550e8400-e29b-41d4-a716-446655440000)",
        );
        assert_eq!(rtc_err, "rtc_video_error");
        assert!(!rtc_err.contains("/dev/video0"));
        assert!(!rtc_err.contains("alice"));

        assert_eq!(
            normalize_rtc_error_code("reconnect after token refresh failed: livekit timeout"),
            "rtc_reconnect_failed"
        );
        assert_eq!(
            normalize_rtc_error_code("worker_exited"),
            "rtc_worker_exited"
        );
        assert_eq!(
            normalize_rtc_error_code("unexpected internal failure"),
            "rtc_media_error"
        );
    }

    #[test]
    fn pipeline_telemetry_tracker_detects_counter_deltas_and_throttles_summaries() {
        let mut tracker = PipelineTelemetryTracker::new();
        let call_id = Uuid::new_v4();
        let t0 = Instant::now();

        let s1 = CallPipelineTelemetry {
            audio_capture_ms: Some(10.0),
            playout_underrun_events: 2,
            video_dropped_frames: 1,
            ..CallPipelineTelemetry::default()
        };
        let (d1, logged1) = tracker.observe_at(Some(call_id), &s1, t0);
        assert!(d1.has_any());
        assert_eq!(d1.playout_underrun_events, 2);
        assert_eq!(d1.video_dropped_frames, 1);
        assert!(logged1);

        // Same counters within 10s -> no delta, no summary log
        let (d2, logged2) = tracker.observe_at(Some(call_id), &s1, t0 + Duration::from_secs(5));
        assert!(!d2.has_any());
        assert!(!logged2);

        // Counter increase at +10s -> exact delta, summary logs again
        let s3 = CallPipelineTelemetry {
            audio_capture_ms: Some(11.0),
            playout_underrun_events: 5,
            audio_backend_errors: 1,
            video_dropped_frames: 1,
            ..CallPipelineTelemetry::default()
        };
        let (d3, logged3) = tracker.observe_at(Some(call_id), &s3, t0 + Duration::from_secs(10));
        assert!(d3.has_any());
        assert_eq!(d3.playout_underrun_events, 3);
        assert_eq!(d3.audio_backend_errors, 1);
        assert_eq!(d3.video_dropped_frames, 0);
        assert!(logged3);

        tracker.reset();
        let (d4, logged4) = tracker.observe_at(None, &CallPipelineTelemetry::default(), t0);
        assert!(!d4.has_any());
        assert!(!logged4);
    }
}
