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
/// Sustained screen-share bitrate below this threshold (when > 0) counts toward degradation.
pub const SCREEN_LOW_BITRATE_THRESHOLD_KBPS: u32 = 150;
/// Consecutive low-bitrate telemetry ticks required to report screen-share degradation.
pub const SCREEN_LOW_BITRATE_TICKS_THRESHOLD: u8 = 3;
/// Single-tick delta of dropped video frames while sharing that reports screen-share degradation.
pub const SCREEN_VIDEO_DROP_DELTA_THRESHOLD: u64 = 30;

macro_rules! platform_screen_code {
    ($suffix:literal) => {{
        #[cfg(target_os = "windows")]
        {
            concat!("win_", $suffix)
        }
        #[cfg(target_os = "macos")]
        {
            concat!("mac_", $suffix)
        }
        #[cfg(target_os = "linux")]
        {
            concat!("lin_", $suffix)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            concat!("oth_", $suffix)
        }
    }};
}

/// Platform-prefixed telemetry code for a failed screen share start/update.
#[must_use]
pub const fn screen_share_failed_code() -> &'static str {
    platform_screen_code!("screen_share_failed")
}

/// Platform-prefixed telemetry code for a screen-share audio fallback.
#[must_use]
pub const fn screen_audio_fallback_code() -> &'static str {
    platform_screen_code!("screen_audio_fallback")
}

/// Platform-prefixed telemetry code for sustained low screen-share bitrate.
#[must_use]
pub const fn screen_degraded_bitrate_code() -> &'static str {
    platform_screen_code!("screen_degraded_bitrate")
}

/// Platform-prefixed telemetry code for a spike in dropped video frames while screen sharing.
#[must_use]
pub const fn screen_degraded_drops_code() -> &'static str {
    platform_screen_code!("screen_degraded_drops")
}

/// Classifies a `ScreenShareStopped` reason into a platform-prefixed ASCII telemetry code.
///
/// Returns `None` for normal/user-initiated stops (`None`, empty, `Stopped`, `CallEnded`,
/// `local_leave`, or cancelled portal dialogs).
#[must_use]
pub fn classify_screen_share_stop_reason(reason: Option<&str>) -> Option<&'static str> {
    let raw = reason?.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "stopped"
            | "user_stopped"
            | "callended"
            | "call_ended"
            | "call ended"
            | "local_leave"
            | "cancelled"
            | "canceled"
            | "portal_cancelled"
    ) || lower.contains("call_ended")
        || lower.contains("call ended")
        || lower.contains("user stopped")
        || lower.contains("local_leave")
    {
        return None;
    }
    if lower.contains("window")
        || lower.contains("closed")
        || lower.contains("source lost")
        || lower.contains("disappeared")
        || raw.contains("закрыт")
        || raw.contains("окно")
    {
        Some(platform_screen_code!("screen_window_closed"))
    } else if lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("access")
        || raw.contains("разреш")
    {
        Some(platform_screen_code!("screen_permission_denied"))
    } else if lower.contains("publish")
        || lower.contains("track")
        || lower.contains("livekit")
        || lower.contains("room")
        || raw.contains("подключ")
    {
        Some(platform_screen_code!("screen_publish_failed"))
    } else if lower.contains("encode")
        || lower.contains("codec")
        || lower.contains("nvenc")
        || lower.contains("vaapi")
    {
        Some(platform_screen_code!("screen_encode_failed"))
    } else if lower.contains("capture")
        || lower.contains("pipewire")
        || lower.contains("portal")
        || lower.contains("dxgi")
        || lower.contains("sck")
        || lower.contains("x11")
    {
        Some(platform_screen_code!("screen_capture_failed"))
    } else {
        Some(screen_share_failed_code())
    }
}

/// Control-plane tracker that detects sustained local screen-share degradation at most once
/// per screen-share session using existing telemetry ticks (no extra timers or hot-path work).
#[derive(Clone, Copy, Debug, Default)]
pub struct ScreenShareTelemetryTracker {
    low_bitrate_streak: u8,
    degraded_reported: bool,
}

impl ScreenShareTelemetryTracker {
    /// Creates a fresh [`ScreenShareTelemetryTracker`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            low_bitrate_streak: 0,
            degraded_reported: false,
        }
    }

    /// Resets per-session degradation state (called on screen-share start/stop or call end).
    pub fn reset(&mut self) {
        self.low_bitrate_streak = 0;
        self.degraded_reported = false;
    }

    /// Observes `screen_bitrate_kbps` from `ConnectionQualityChanged` (2s tick).
    ///
    /// Returns a classified degradation code once per session when local screen sharing is
    /// active and `0 < screen_bitrate_kbps < SCREEN_LOW_BITRATE_THRESHOLD_KBPS` for
    /// [`SCREEN_LOW_BITRATE_TICKS_THRESHOLD`] consecutive ticks.
    pub fn observe_bitrate(
        &mut self,
        screen_active: bool,
        screen_bitrate_kbps: Option<u32>,
    ) -> Option<&'static str> {
        if !screen_active {
            self.low_bitrate_streak = 0;
            return None;
        }
        if self.degraded_reported {
            return None;
        }
        match screen_bitrate_kbps {
            Some(kbps) if kbps > 0 && kbps < SCREEN_LOW_BITRATE_THRESHOLD_KBPS => {
                self.low_bitrate_streak = self.low_bitrate_streak.saturating_add(1);
                if self.low_bitrate_streak >= SCREEN_LOW_BITRATE_TICKS_THRESHOLD {
                    self.degraded_reported = true;
                    return Some(screen_degraded_bitrate_code());
                }
            }
            Some(_) => {
                self.low_bitrate_streak = 0;
            }
            None => {}
        }
        None
    }

    /// Observes `video_dropped_frames` delta from `PipelineTelemetry` (2s tick).
    ///
    /// Returns a classified degradation code once per session when local screen sharing is
    /// active and the single-tick drop delta reaches [`SCREEN_VIDEO_DROP_DELTA_THRESHOLD`].
    pub fn observe_video_drops(
        &mut self,
        screen_active: bool,
        dropped_frames_delta: u64,
    ) -> Option<&'static str> {
        if !screen_active || self.degraded_reported {
            return None;
        }
        if dropped_frames_delta >= SCREEN_VIDEO_DROP_DELTA_THRESHOLD {
            self.degraded_reported = true;
            return Some(screen_degraded_drops_code());
        }
        None
    }
}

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

    #[test]
    fn screen_share_stop_classification_ignores_normal_stops_and_validates_codes() {
        for normal in [
            None,
            Some(""),
            Some("   "),
            Some("Stopped"),
            Some("stopped"),
            Some("CallEnded"),
            Some("call_ended"),
            Some("local_leave"),
            Some("cancelled"),
        ] {
            assert_eq!(
                classify_screen_share_stop_reason(normal),
                None,
                "normal stop {normal:?} must not emit error telemetry"
            );
        }

        let mut collector = TelemetryCollector::new(true);
        let abnormal_cases = [
            ("Target window was closed by user", "screen_window_closed"),
            (
                "Screen capture permission denied",
                "screen_permission_denied",
            ),
            (
                "Failed to publish screen track to LiveKit room",
                "screen_publish_failed",
            ),
            (
                "Hardware H264 encoder failed (NVENC)",
                "screen_encode_failed",
            ),
            (
                "PipeWire capture stream interrupted",
                "screen_capture_failed",
            ),
            ("Unexpected internal failure", "screen_share_failed"),
        ];
        for (reason, expected_suffix) in abnormal_cases {
            let code = classify_screen_share_stop_reason(Some(reason))
                .expect("abnormal reason must classify to telemetry code");
            assert!(
                code.ends_with(expected_suffix),
                "expected {code} to end with {expected_suffix}"
            );
            assert!(code.len() <= MAX_TELEMETRY_ERROR_CODE_LEN);
            assert!(code.is_ascii());
            collector.record_error(TelemetryEventKind::RtcError, code);
        }

        for extra_code in [
            screen_share_failed_code(),
            screen_audio_fallback_code(),
            screen_degraded_bitrate_code(),
            screen_degraded_drops_code(),
        ] {
            assert!(extra_code.len() <= MAX_TELEMETRY_ERROR_CODE_LEN);
            assert!(extra_code.is_ascii());
            collector.record_error(TelemetryEventKind::RtcError, extra_code);
        }

        let batch = collector
            .take_batch()
            .expect("expected collected screen share error codes");
        assert!(validate_telemetry_batch(&batch).is_ok());
    }

    #[test]
    fn screen_share_degradation_tracker_deduplicates_per_session_and_resets() {
        let mut tracker = ScreenShareTelemetryTracker::new();

        // Inactive screen share never triggers degradation.
        for _ in 0..5 {
            assert_eq!(tracker.observe_bitrate(false, Some(80)), None);
        }
        assert_eq!(tracker.observe_video_drops(false, 100), None);

        // Two low ticks followed by healthy tick resets streak.
        assert_eq!(tracker.observe_bitrate(true, Some(100)), None);
        assert_eq!(tracker.observe_bitrate(true, Some(120)), None);
        assert_eq!(tracker.observe_bitrate(true, Some(1500)), None);

        // Zero bitrate does not count as sustained low bitrate.
        assert_eq!(tracker.observe_bitrate(true, Some(0)), None);

        // Three consecutive ticks < 150 kbps trigger exactly once per session.
        assert_eq!(tracker.observe_bitrate(true, Some(149)), None);
        assert_eq!(tracker.observe_bitrate(true, Some(90)), None);
        assert_eq!(
            tracker.observe_bitrate(true, Some(75)),
            Some(screen_degraded_bitrate_code())
        );
        // Deduplicated within the same session (both bitrate and drops).
        assert_eq!(tracker.observe_bitrate(true, Some(50)), None);
        assert_eq!(tracker.observe_video_drops(true, 100), None);

        // Resetting for a new screen-share session allows a fresh report.
        tracker.reset();
        assert_eq!(
            tracker.observe_video_drops(true, SCREEN_VIDEO_DROP_DELTA_THRESHOLD - 1),
            None
        );
        assert_eq!(
            tracker.observe_video_drops(true, SCREEN_VIDEO_DROP_DELTA_THRESHOLD),
            Some(screen_degraded_drops_code())
        );
        assert_eq!(tracker.observe_video_drops(true, 200), None);
    }
}
