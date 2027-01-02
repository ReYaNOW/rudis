//! Lightweight client-side telemetry collector with bounded ring buffer and throttling.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use rudis_proto::{
    MAX_TELEMETRY_BATCH_EVENTS, MAX_TELEMETRY_DETAIL_LEN, MAX_TELEMETRY_ERROR_CODE_LEN,
    MAX_TELEMETRY_META_LEN, MAX_TELEMETRY_METRICS_JSON_BYTES, MAX_TELEMETRY_METRICS_JSON_KEYS,
    MAX_TELEMETRY_MS, TelemetryEventInput, TelemetryEventKind, validate_telemetry_event,
};
use uuid::Uuid;

use crate::diagnostics::{
    detect_os_version, sanitize_diagnostic_text, telemetry_queue_storage_path,
};
use crate::traits::{CallPipelineTelemetry, StateStorage};

/// Maximum number of telemetry events persisted on disk and buffered in memory.
pub const MAX_PERSISTED_TELEMETRY_EVENTS: usize = 200;
/// Maximum number of telemetry events drained into a single HTTP batch request.
pub const MAX_TELEMETRY_BATCH_SIZE: usize = MAX_TELEMETRY_BATCH_EVENTS;
/// Maximum number of telemetry events buffered in memory before oldest events are dropped.
pub const MAX_BUFFERED_EVENTS: usize = MAX_PERSISTED_TELEMETRY_EVENTS;
/// Retention window for persisted telemetry events before they expire and are discarded.
pub const TELEMETRY_EVENT_TTL_DAYS: i64 = 7;
/// Default base delay for exponential retry backoff after failed batch flushes.
pub const DEFAULT_TELEMETRY_RETRY_BASE_DELAY: Duration = Duration::from_secs(15);
/// Multipliers applied to `retry_base_delay` (`15s, 30s, 60s, 120s, 300s` at default 15s base).
const TELEMETRY_RETRY_MULTIPLIERS: [u32; 5] = [1, 2, 4, 8, 20];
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
        #[cfg(target_os = "android")]
        {
            concat!("and_", $suffix)
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "android"
        )))]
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

/// Bounded, disk-persisted telemetry collector for `CoreRuntime`.
#[derive(Clone, Debug)]
pub struct TelemetryCollector {
    enabled: bool,
    events: VecDeque<TelemetryEventInput>,
    in_flight: Option<(u64, Vec<TelemetryEventInput>)>,
    generation: u64,
    last_call_sample_at: Option<Instant>,
    client_version: Option<String>,
    platform: Option<String>,
    session_id: String,
    os_version: String,
    retry_attempts: u32,
    retry_base_delay: Duration,
    next_retry_at: Option<Instant>,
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
            events: VecDeque::with_capacity(MAX_PERSISTED_TELEMETRY_EVENTS),
            in_flight: None,
            generation: 0,
            last_call_sample_at: None,
            client_version: sanitize_meta(env!("CARGO_PKG_VERSION")),
            platform: sanitize_meta(std::env::consts::OS),
            session_id: Uuid::new_v4().to_string(),
            os_version: detect_os_version(),
            retry_attempts: 0,
            retry_base_delay: DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
            next_retry_at: None,
        }
    }

    /// Returns whether telemetry collection is currently enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns whether a telemetry batch upload is currently in flight.
    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Returns `true` when `generation` matches the currently in-flight batch.
    #[must_use]
    pub fn is_in_flight_generation(&self, generation: u64) -> bool {
        matches!(self.in_flight.as_ref(), Some((active_gen, _)) if *active_gen == generation)
    }

    /// Returns the monotonic batch/session generation counter.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the number of consecutive failed telemetry flush attempts.
    #[must_use]
    pub const fn retry_attempts(&self) -> u32 {
        self.retry_attempts
    }

    /// Returns the configured base delay for exponential retry backoff.
    #[must_use]
    pub const fn retry_base_delay(&self) -> Duration {
        self.retry_base_delay
    }

    /// Overrides the base delay used for exponential retry backoff (useful in tests).
    pub fn set_retry_base_delay(&mut self, delay: Duration) {
        self.retry_base_delay = delay;
    }

    /// Returns the active monotonic backoff deadline before which batches will not be dispatched.
    #[must_use]
    pub const fn next_retry_at(&self) -> Option<Instant> {
        self.next_retry_at
    }

    /// Returns the unique client session identifier attached to outgoing events.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns the detected OS version string attached to outgoing events.
    #[must_use]
    pub fn os_version(&self) -> &str {
        &self.os_version
    }

    /// Enables or disables telemetry collection; disabling clears buffered/in-flight events
    /// and bumps the generation so late HTTP responses are ignored.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.clear();
        }
    }

    /// Clears all buffered and in-flight events, bumps the generation, and resets throttling
    /// and retry backoff state.
    pub fn clear(&mut self) {
        self.events.clear();
        self.in_flight = None;
        self.generation = self.generation.wrapping_add(1);
        self.last_call_sample_at = None;
        self.retry_attempts = 0;
        self.next_retry_at = None;
    }

    /// Resets in-memory telemetry state on logout, session revocation, or server/account change,
    /// bumping the generation so late responses from the prior session are ignored.
    pub fn reset_for_session_change(&mut self) {
        self.clear();
    }

    /// Returns the number of currently buffered (not in-flight) events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` when there are no buffered (not in-flight) events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Loads persisted unsent telemetry events scoped to `(server_url, user_id)`, discarding
    /// events older than [`TELEMETRY_EVENT_TTL_DAYS`] or failing protocol validation.
    pub fn load_persisted_for(
        &mut self,
        storage: &dyn StateStorage,
        server_url: &str,
        user_id: Uuid,
    ) {
        if !self.enabled {
            return;
        }
        let path = telemetry_queue_storage_path(server_url, user_id);
        let Ok(Some(bytes)) = storage.read_file(&path) else {
            return;
        };
        let Ok(loaded) = serde_json::from_slice::<Vec<TelemetryEventInput>>(&bytes) else {
            let _ = storage.delete_file(&path);
            return;
        };
        let cutoff = Utc::now() - ChronoDuration::days(TELEMETRY_EVENT_TTL_DAYS);
        let valid: Vec<TelemetryEventInput> = loaded
            .into_iter()
            .filter(|ev| ev.occurred_at >= cutoff && validate_telemetry_event(ev).is_ok())
            .collect();
        if valid.is_empty() {
            let _ = storage.delete_file(&path);
            return;
        }
        let room = MAX_PERSISTED_TELEMETRY_EVENTS.saturating_sub(self.events.len());
        let skip = valid.len().saturating_sub(room);
        for ev in valid.into_iter().skip(skip).rev() {
            self.events.push_front(ev);
        }
    }

    /// Persists non-expired in-flight and queued events scoped to `(server_url, user_id)` in
    /// chronological order (capped at [`MAX_PERSISTED_TELEMETRY_EVENTS`]), or deletes the scoped
    /// queue file when empty or disabled.
    pub fn save_persisted_for(&self, storage: &dyn StateStorage, server_url: &str, user_id: Uuid) {
        let path = telemetry_queue_storage_path(server_url, user_id);
        let in_flight_len = self
            .in_flight
            .as_ref()
            .map_or(0, |(_, events)| events.len());
        if !self.enabled || (in_flight_len == 0 && self.events.is_empty()) {
            let _ = storage.delete_file(&path);
            return;
        }
        let cutoff = Utc::now() - ChronoDuration::days(TELEMETRY_EVENT_TTL_DAYS);
        let mut to_save: Vec<TelemetryEventInput> =
            Vec::with_capacity(in_flight_len + self.events.len());
        if let Some((_, in_flight_events)) = self.in_flight.as_ref() {
            to_save.extend(
                in_flight_events
                    .iter()
                    .filter(|ev| ev.occurred_at >= cutoff)
                    .cloned(),
            );
        }
        to_save.extend(
            self.events
                .iter()
                .filter(|ev| ev.occurred_at >= cutoff)
                .cloned(),
        );
        if to_save.is_empty() {
            let _ = storage.delete_file(&path);
            return;
        }
        let start = to_save.len().saturating_sub(MAX_PERSISTED_TELEMETRY_EVENTS);
        if let Ok(bytes) = serde_json::to_vec(&to_save[start..]) {
            let _ = storage.write_file(&path, &bytes);
        }
    }

    /// Records a throttled `CallSample` event (at most once per [`CALL_SAMPLE_MIN_INTERVAL`]).
    ///
    /// Returns `true` if the sample was recorded, or `false` if disabled or throttled.
    pub fn record_call_sample(&mut self, rtt_ms: u32, jitter_ms: u32, loss_pct: f32) -> bool {
        self.record_call_sample_with_context_at(
            rtt_ms,
            jitter_ms,
            loss_pct,
            None,
            None,
            Instant::now(),
        )
    }

    /// Records a throttled `CallSample` using an explicit monotonic timestamp (for testing).
    pub fn record_call_sample_at(
        &mut self,
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        now: Instant,
    ) -> bool {
        self.record_call_sample_with_context_at(rtt_ms, jitter_ms, loss_pct, None, None, now)
    }

    /// Records a throttled `CallSample` enriched with `call_id` and structured metrics.
    pub fn record_call_sample_with_context(
        &mut self,
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        call_id: Option<Uuid>,
        metrics_json: Option<serde_json::Value>,
    ) -> bool {
        self.record_call_sample_with_context_at(
            rtt_ms,
            jitter_ms,
            loss_pct,
            call_id,
            metrics_json,
            Instant::now(),
        )
    }

    /// Records a throttled `CallSample` with context using an explicit monotonic timestamp.
    pub fn record_call_sample_with_context_at(
        &mut self,
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        call_id: Option<Uuid>,
        metrics_json: Option<serde_json::Value>,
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
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: None,
            metrics_json: sanitize_metrics_json(metrics_json),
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
        self.record_call_ended_with_context(rtt_ms, jitter_ms, loss_pct, None, None);
    }

    /// Records a `CallEnded` event enriched with `call_id` and structured metrics.
    pub fn record_call_ended_with_context(
        &mut self,
        rtt_ms: Option<u32>,
        jitter_ms: Option<u32>,
        loss_pct: Option<f32>,
        call_id: Option<Uuid>,
        metrics_json: Option<serde_json::Value>,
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
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: None,
            metrics_json: sanitize_metrics_json(metrics_json),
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
            call_id: None,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: None,
            metrics_json: None,
        });
    }

    /// Records a client error event (`WsError`, `RtcError`, `UploadError`, `AuthError`,
    /// `UpdateError`) with a sanitized error code.
    pub fn record_error(&mut self, kind: TelemetryEventKind, error_code: &str) {
        self.record_error_with_context(kind, error_code, None, None, None);
    }

    /// Records a client error event enriched with `call_id`, sanitized `detail`, and `metrics_json`.
    pub fn record_error_with_context(
        &mut self,
        kind: TelemetryEventKind,
        error_code: &str,
        call_id: Option<Uuid>,
        detail: Option<&str>,
        metrics_json: Option<serde_json::Value>,
    ) {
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
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: detail.and_then(sanitize_detail),
            metrics_json: sanitize_metrics_json(metrics_json),
        });
    }

    /// Records a `ScreenShareEvent` with optional error code, detail, and metrics.
    pub fn record_screen_share_event(
        &mut self,
        call_id: Option<Uuid>,
        error_code: Option<&str>,
        detail: Option<&str>,
        metrics_json: Option<serde_json::Value>,
    ) {
        if !self.enabled {
            return;
        }
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::ScreenShareEvent,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: None,
            error_code: error_code.map(sanitize_error_code),
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: detail.and_then(sanitize_detail),
            metrics_json: sanitize_metrics_json(metrics_json),
        });
    }

    /// Records an `AudioGlitch` diagnostic event.
    pub fn record_audio_glitch(
        &mut self,
        call_id: Option<Uuid>,
        error_code: Option<&str>,
        detail: Option<&str>,
        metrics_json: Option<serde_json::Value>,
    ) {
        if !self.enabled {
            return;
        }
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::AudioGlitch,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: None,
            error_code: error_code.map(sanitize_error_code),
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: detail.and_then(sanitize_detail),
            metrics_json: sanitize_metrics_json(metrics_json),
        });
    }

    /// Records an `AppLifecycle` event (e.g. device switch, startup/shutdown milestones).
    pub fn record_app_lifecycle(
        &mut self,
        call_id: Option<Uuid>,
        detail: Option<&str>,
        metrics_json: Option<serde_json::Value>,
    ) {
        if !self.enabled {
            return;
        }
        self.push_event(TelemetryEventInput {
            kind: TelemetryEventKind::AppLifecycle,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: None,
            error_code: None,
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
            call_id,
            session_id: Some(self.session_id.clone()),
            os_version: Some(self.os_version.clone()),
            detail: detail.and_then(sanitize_detail),
            metrics_json: sanitize_metrics_json(metrics_json),
        });
    }

    /// Drains up to [`MAX_TELEMETRY_BATCH_SIZE`] buffered events, increments `generation`,
    /// retains an in-flight copy until [`Self::on_batch_sent`] or [`Self::requeue_failed_batch`],
    /// and respects any active retry backoff deadline.
    #[must_use]
    pub fn take_batch(&mut self) -> Option<(u64, Vec<TelemetryEventInput>)> {
        self.take_batch_at(Instant::now())
    }

    /// Same as [`Self::take_batch`] using an explicit monotonic timestamp (for testing).
    #[must_use]
    pub fn take_batch_at(&mut self, now: Instant) -> Option<(u64, Vec<TelemetryEventInput>)> {
        if !self.enabled || self.in_flight.is_some() || self.events.is_empty() {
            return None;
        }
        if let Some(retry_at) = self.next_retry_at
            && now < retry_at
        {
            return None;
        }
        self.next_retry_at = None;
        self.generation = self.generation.wrapping_add(1);
        let batch_generation = self.generation;
        let take_count = self.events.len().min(MAX_TELEMETRY_BATCH_SIZE);
        let events: Vec<TelemetryEventInput> = self.events.drain(..take_count).collect();
        self.in_flight = Some((batch_generation, events.clone()));
        Some((batch_generation, events))
    }

    /// Marks the currently in-flight batch as successfully delivered if `generation` matches,
    /// returning `true` when applied or `false` when ignored due to generation mismatch.
    pub fn on_batch_sent(&mut self, generation: u64) -> bool {
        if !self.is_in_flight_generation(generation) {
            return false;
        }
        self.in_flight = None;
        self.retry_attempts = 0;
        self.next_retry_at = None;
        true
    }

    /// Handles a failed in-flight batch if `generation` matches:
    /// - If `retryable` is `false` (permanent 400/413/422), drops the in-flight batch with a
    ///   warning, resets retry state, and returns `None`.
    /// - If `retryable` is `true`, requeues the in-flight events at the head of the buffer
    ///   (capped at [`MAX_PERSISTED_TELEMETRY_EVENTS`] without evicting newer events),
    ///   increments retry attempts, sets `next_retry_at`, and returns `Some(backoff)`.
    #[must_use]
    pub fn requeue_failed_batch(&mut self, generation: u64, retryable: bool) -> Option<Duration> {
        self.requeue_failed_batch_at(generation, retryable, Instant::now())
    }

    /// Same as [`Self::requeue_failed_batch`] using an explicit monotonic timestamp (for testing).
    #[must_use]
    pub fn requeue_failed_batch_at(
        &mut self,
        generation: u64,
        retryable: bool,
        now: Instant,
    ) -> Option<Duration> {
        if !self.is_in_flight_generation(generation) {
            return None;
        }
        let (_, failed) = self.in_flight.take()?;
        if !retryable {
            tracing::warn!(
                count = failed.len(),
                generation,
                "dropping permanently rejected telemetry batch"
            );
            self.retry_attempts = 0;
            self.next_retry_at = None;
            return None;
        }
        self.retry_attempts = self.retry_attempts.saturating_add(1);
        if self.enabled && !failed.is_empty() {
            let room = MAX_PERSISTED_TELEMETRY_EVENTS.saturating_sub(self.events.len());
            if room > 0 {
                let skip = failed.len().saturating_sub(room);
                for ev in failed.into_iter().skip(skip).rev() {
                    self.events.push_front(ev);
                }
            }
        }
        let idx = usize::try_from(self.retry_attempts.saturating_sub(1))
            .unwrap_or(TELEMETRY_RETRY_MULTIPLIERS.len() - 1)
            .min(TELEMETRY_RETRY_MULTIPLIERS.len() - 1);
        let backoff = self
            .retry_base_delay
            .saturating_mul(TELEMETRY_RETRY_MULTIPLIERS[idx]);
        self.next_retry_at = Some(now + backoff);
        Some(backoff)
    }

    fn push_event(&mut self, event: TelemetryEventInput) {
        while self.events.len() >= MAX_PERSISTED_TELEMETRY_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

fn sanitize_detail(raw: &str) -> Option<String> {
    let cleaned = sanitize_diagnostic_text(raw);
    let single_line: String = cleaned
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = single_line.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(MAX_TELEMETRY_DETAIL_LEN).collect())
    }
}

fn sanitize_metrics_json(value: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let serde_json::Value::Object(map) = value? else {
        return None;
    };
    let mut clean = serde_json::Map::new();
    for (key, val) in map {
        if clean.len() >= MAX_TELEMETRY_METRICS_JSON_KEYS {
            break;
        }
        let clean_key = key.replace('\0', "");
        if clean_key.is_empty() {
            continue;
        }
        let clean_val = match val {
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                val
            }
            serde_json::Value::String(s) => serde_json::Value::String(sanitize_diagnostic_text(&s)),
            serde_json::Value::Array(items) => {
                let mut arr = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        serde_json::Value::Null
                        | serde_json::Value::Bool(_)
                        | serde_json::Value::Number(_) => arr.push(item),
                        serde_json::Value::String(s) => {
                            arr.push(serde_json::Value::String(sanitize_diagnostic_text(&s)));
                        }
                        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {}
                    }
                }
                serde_json::Value::Array(arr)
            }
            serde_json::Value::Object(nested) => {
                let mut nested_clean = serde_json::Map::new();
                for (nk, nv) in nested {
                    let nk_clean = nk.replace('\0', "");
                    if nk_clean.is_empty() {
                        continue;
                    }
                    match nv {
                        serde_json::Value::Null
                        | serde_json::Value::Bool(_)
                        | serde_json::Value::Number(_) => {
                            nested_clean.insert(nk_clean, nv);
                        }
                        serde_json::Value::String(s) => {
                            nested_clean.insert(
                                nk_clean,
                                serde_json::Value::String(sanitize_diagnostic_text(&s)),
                            );
                        }
                        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {}
                    }
                }
                serde_json::Value::Object(nested_clean)
            }
        };
        clean.insert(clean_key, clean_val);
    }
    if clean.is_empty() {
        return None;
    }
    let obj = serde_json::Value::Object(clean);
    let size = serde_json::to_vec(&obj).ok()?.len();
    (size <= MAX_TELEMETRY_METRICS_JSON_BYTES).then_some(obj)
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
    use rudis_proto::{TelemetryBatchRequest, validate_telemetry_batch};

    use super::*;

    fn batch_req(events: Vec<TelemetryEventInput>) -> TelemetryBatchRequest {
        TelemetryBatchRequest { events }
    }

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
    fn buffer_limit_evicts_oldest_events_at_200_and_batches_by_100() {
        let mut collector = TelemetryCollector::new(true);
        for i in 0..225_u32 {
            collector.record_message_e2e(i);
        }
        assert_eq!(collector.len(), MAX_PERSISTED_TELEMETRY_EVENTS);

        let (gen1, events1) = collector.take_batch().expect("expected first batch");
        assert_eq!(events1.len(), MAX_TELEMETRY_BATCH_SIZE);
        assert!(collector.is_in_flight());
        assert!(collector.take_batch().is_none());
        assert_eq!(events1.first().and_then(|e| e.message_e2e_ms), Some(25));
        assert_eq!(events1.last().and_then(|e| e.message_e2e_ms), Some(124));
        assert!(validate_telemetry_batch(&batch_req(events1)).is_ok());

        assert!(collector.on_batch_sent(gen1));
        assert!(!collector.is_in_flight());

        let (gen2, events2) = collector.take_batch().expect("expected second batch");
        assert_ne!(gen1, gen2);
        assert_eq!(events2.len(), MAX_TELEMETRY_BATCH_SIZE);
        assert_eq!(events2.first().and_then(|e| e.message_e2e_ms), Some(125));
        assert_eq!(events2.last().and_then(|e| e.message_e2e_ms), Some(224));
        assert!(validate_telemetry_batch(&batch_req(events2)).is_ok());
        assert!(collector.on_batch_sent(gen2));
        assert!(collector.is_empty());
    }

    #[test]
    fn persisted_queue_roundtrip_filters_expired_events_and_clears_when_empty() {
        use crate::traits::InMemoryStorage;

        let storage = InMemoryStorage::default();
        let server_url = "https://rudis.example.com";
        let user_id = Uuid::new_v4();
        let scoped_path = telemetry_queue_storage_path(server_url, user_id);

        let mut collector = TelemetryCollector::new(true);
        collector.record_message_e2e(10);
        collector.record_message_e2e(20);
        // Inject one expired event (>7d old) directly into persisted JSON.
        collector.save_persisted_for(&storage, server_url, user_id);
        let raw = storage
            .read_file(&scoped_path)
            .expect("read saved queue")
            .expect("queue file must exist");
        let mut persisted: Vec<TelemetryEventInput> =
            serde_json::from_slice(&raw).expect("decode saved queue");
        assert_eq!(persisted.len(), 2);
        let mut expired = persisted[0].clone();
        expired.occurred_at = Utc::now() - ChronoDuration::days(TELEMETRY_EVENT_TTL_DAYS + 1);
        expired.message_e2e_ms = Some(999);
        persisted.insert(0, expired);
        storage
            .write_file(
                &scoped_path,
                &serde_json::to_vec(&persisted).expect("re-encode"),
            )
            .expect("rewrite queue");

        let mut restored = TelemetryCollector::new(true);
        restored.load_persisted_for(&storage, server_url, user_id);
        assert_eq!(restored.len(), 2);
        let (batch_gen, events) = restored.take_batch().expect("restored batch");
        assert_eq!(events[0].message_e2e_ms, Some(10));
        assert_eq!(events[1].message_e2e_ms, Some(20));
        assert!(validate_telemetry_batch(&batch_req(events)).is_ok());

        assert!(restored.on_batch_sent(batch_gen));
        restored.save_persisted_for(&storage, server_url, user_id);
        assert!(
            storage
                .read_file(&scoped_path)
                .expect("read cleared queue")
                .is_none()
        );
    }

    #[test]
    fn requeue_failed_batch_preserves_order_cap_and_exponential_backoff() {
        let mut collector = TelemetryCollector::new(true);
        let mut now = Instant::now();
        for i in 0..10_u32 {
            collector.record_message_e2e(i);
        }
        let (mut active_gen, _) = collector.take_batch_at(now).expect("initial batch");
        assert!(collector.is_in_flight());

        // New event arrives while first batch is in flight.
        collector.record_message_e2e(10);

        let expected_delays = [15, 30, 60, 120, 300, 300];
        for (attempt, secs) in expected_delays.into_iter().enumerate() {
            let delay = collector
                .requeue_failed_batch_at(active_gen, true, now)
                .expect("retryable backoff");
            assert_eq!(delay, Duration::from_secs(secs));
            assert_eq!(collector.retry_attempts(), (attempt + 1) as u32);
            assert!(!collector.is_in_flight());

            // Backoff deadline is enforced strictly before `now + delay`.
            assert!(
                collector
                    .take_batch_at(now + delay - Duration::from_millis(1))
                    .is_none()
            );
            now += delay;

            let (next_gen, next_events) = collector.take_batch_at(now).expect("requeued batch");
            assert_eq!(next_events.len(), 11);
            assert_eq!(next_events.first().and_then(|e| e.message_e2e_ms), Some(0));
            assert_eq!(next_events.last().and_then(|e| e.message_e2e_ms), Some(10));
            active_gen = next_gen;
        }

        // Verify cap 200: newer events are never evicted by older requeued events.
        let mut capped = TelemetryCollector::new(true);
        capped.set_retry_base_delay(Duration::ZERO);
        for i in 0..50_u32 {
            capped.record_message_e2e(i);
        }
        let (old_gen, _) = capped.take_batch().expect("old batch");
        for i in 100..280_u32 {
            capped.record_message_e2e(i);
        }
        assert_eq!(capped.len(), 180);
        let _ = capped.requeue_failed_batch(old_gen, true);
        assert_eq!(capped.len(), MAX_PERSISTED_TELEMETRY_EVENTS);
        let (first_gen, first_100) = capped.take_batch().expect("capped first 100");
        // Only the 20 newest from old_batch (30..50) fit ahead of the 180 newer events.
        assert_eq!(first_100.first().and_then(|e| e.message_e2e_ms), Some(30));
        assert_eq!(first_100.get(20).and_then(|e| e.message_e2e_ms), Some(100));
        assert!(capped.on_batch_sent(first_gen));
        assert_eq!(capped.retry_attempts(), 0);
    }

    #[test]
    fn generation_mismatch_in_flight_persistence_poison_pill_and_scoping() {
        use crate::traits::InMemoryStorage;

        let storage = InMemoryStorage::default();
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let server_a = "https://a.rudis.test";
        let server_b = "https://b.rudis.test";

        // 1. In-flight batch is preserved on shutdown/logout persistence and scoped by (server, user).
        let mut col = TelemetryCollector::new(true);
        col.record_message_e2e(1);
        col.record_message_e2e(2);
        let (gen1, _) = col.take_batch().expect("batch 1");
        col.record_message_e2e(3);
        col.save_persisted_for(&storage, server_a, user_a);

        // User B / Server B must NOT see User A's persisted queue.
        let mut other_user = TelemetryCollector::new(true);
        other_user.load_persisted_for(&storage, server_a, user_b);
        assert!(other_user.is_empty());
        let mut other_server = TelemetryCollector::new(true);
        other_server.load_persisted_for(&storage, server_b, user_a);
        assert!(other_server.is_empty());

        // User A on Server A restores both in-flight (1, 2) and queued (3) in order.
        let mut restored_a = TelemetryCollector::new(true);
        restored_a.load_persisted_for(&storage, server_a, user_a);
        assert_eq!(restored_a.len(), 3);
        let (_, restored_events) = restored_a.take_batch().expect("restored events");
        let vals: Vec<Option<u32>> = restored_events.iter().map(|e| e.message_e2e_ms).collect();
        assert_eq!(vals, vec![Some(1), Some(2), Some(3)]);

        // 2. Generation mismatch ignores late responses after disable/session reset.
        col.reset_for_session_change();
        col.record_message_e2e(99);
        let (gen2, _) = col.take_batch().expect("batch 2");
        assert_ne!(gen1, gen2);
        assert!(!col.on_batch_sent(gen1));
        assert!(col.is_in_flight());
        assert_eq!(col.requeue_failed_batch(gen1, true), None);
        assert!(col.is_in_flight());
        assert!(col.on_batch_sent(gen2));
        assert!(!col.is_in_flight());

        // 3. Permanent 400/413/422 failure drops poison-pill batch and clears backoff.
        col.record_message_e2e(50);
        let (poison_gen, _) = col.take_batch().expect("poison batch");
        col.record_message_e2e(51);
        assert_eq!(col.requeue_failed_batch(poison_gen, false), None);
        assert!(!col.is_in_flight());
        assert_eq!(col.retry_attempts(), 0);
        assert!(col.next_retry_at().is_none());
        let (_, remaining) = col.take_batch().expect("remaining valid event");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message_e2e_ms, Some(51));
    }

    #[test]
    fn enriched_events_include_context_and_pass_protocol_validation() {
        let mut collector = TelemetryCollector::new(true);
        let call_id = Uuid::new_v4();
        assert!(collector.record_call_sample_with_context(
            24,
            3,
            0.2,
            Some(call_id),
            Some(serde_json::json!({
                "transport": "udp",
                "screen_codec": "h264",
                "screen_hw_encoder": true,
                "screen_bitrate_kbps": 1800,
            })),
        ));
        collector.record_screen_share_event(
            Some(call_id),
            None,
            Some("started ticket=secret_val"),
            Some(serde_json::json!({ "width": 1920, "height": 1080 })),
        );
        collector.record_audio_glitch(
            Some(call_id),
            Some("audio_xrun"),
            Some("playout underrun"),
            Some(serde_json::json!({ "playout_underruns": 3 })),
        );
        collector.record_app_lifecycle(
            Some(call_id),
            Some("audio_output_switched"),
            Some(serde_json::json!({ "backend": "pipewire" })),
        );

        let (_, events) = collector.take_batch().expect("enriched batch");
        assert_eq!(events.len(), 4);
        assert!(validate_telemetry_batch(&batch_req(events.clone())).is_ok());
        assert_eq!(events[0].call_id, Some(call_id));
        assert!(events[0].session_id.is_some());
        assert!(events[0].os_version.is_some());
        assert!(
            events[1]
                .detail
                .as_deref()
                .is_some_and(|d| !d.contains("secret_val") && d.contains("[REDACTED]"))
        );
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

        let (_, events) = collector.take_batch().expect("expected two samples");
        assert_eq!(events[0].rtt_ms, Some(30));
        assert_eq!(events[0].jitter_ms, Some(4));
        assert_eq!(events[1].rtt_ms, Some(45));
        assert_eq!(events[1].jitter_ms, Some(7));
        assert!(validate_telemetry_batch(&batch_req(events)).is_ok());
    }

    #[test]
    fn error_code_is_sanitized_and_truncated_to_64_ascii_chars() {
        let mut collector = TelemetryCollector::new(true);
        let long_dirty = format!("err\n\r\t\x07_кириллица_{}", "x".repeat(100));
        collector.record_error(TelemetryEventKind::RtcError, &long_dirty);
        collector.record_error(TelemetryEventKind::UploadError, "\n\t\x00   ");

        let (_, events) = collector.take_batch().expect("expected two error events");
        assert_eq!(events.len(), 2);

        let first_code = events[0]
            .error_code
            .as_deref()
            .expect("expected sanitized error code");
        assert_eq!(first_code.len(), MAX_TELEMETRY_ERROR_CODE_LEN);
        assert!(first_code.is_ascii());
        assert!(!first_code.chars().any(char::is_control));
        assert!(first_code.starts_with("err__xxxx"));

        assert_eq!(events[1].error_code.as_deref(), Some("unknown"));
        assert!(events[0].client_version.is_some());
        assert_eq!(events[0].platform.as_deref(), Some(std::env::consts::OS));
        assert!(validate_telemetry_batch(&batch_req(events)).is_ok());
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
        ] {
            assert!(extra_code.len() <= MAX_TELEMETRY_ERROR_CODE_LEN);
            assert!(extra_code.is_ascii());
            collector.record_error(TelemetryEventKind::RtcError, extra_code);
        }

        let (_, events) = collector
            .take_batch()
            .expect("expected collected screen share error codes");
        assert!(validate_telemetry_batch(&batch_req(events)).is_ok());
    }

    #[test]
    fn screen_share_degradation_tracker_deduplicates_per_session_and_resets() {
        let mut tracker = ScreenShareTelemetryTracker::new();

        // Inactive screen share never triggers degradation.
        for _ in 0..5 {
            assert_eq!(tracker.observe_bitrate(false, Some(80)), None);
        }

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
        // Deduplicated within the same session.
        assert_eq!(tracker.observe_bitrate(true, Some(50)), None);

        // Resetting for a new screen-share session allows a fresh report.
        tracker.reset();
        assert_eq!(tracker.observe_bitrate(true, Some(100)), None);
        assert_eq!(tracker.observe_bitrate(true, Some(100)), None);
        assert_eq!(
            tracker.observe_bitrate(true, Some(100)),
            Some(screen_degraded_bitrate_code())
        );
        assert_eq!(tracker.observe_bitrate(true, Some(50)), None);
    }
}
