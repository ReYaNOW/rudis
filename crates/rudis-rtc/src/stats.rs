//! WebRTC session quality extraction and speaker-delta helpers for `rudis-media-worker`.

use std::collections::{HashMap, HashSet};

use livekit::rtc_engine::SessionStats;
use livekit::webrtc::stats::{IceCandidatePairState, RtcStats};
use rudis_core::traits::CallPipelineTelemetry;
use uuid::Uuid;

const MAX_QUALITY_MS: f64 = 60_000.0;

/// Converts a floating-point duration in seconds into clamped milliseconds (`0..=60_000`).
#[must_use]
pub fn seconds_to_clamped_ms(secs: f64) -> u32 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * 1000.0).round().clamp(0.0, MAX_QUALITY_MS) as u32
}

/// Extracted WebRTC connection quality metrics for the active call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebRtcQualitySample {
    pub rtt_ms: u32,
    pub jitter_ms: u32,
    pub loss_pct: f32,
    pub available_incoming_bitrate_kbps: Option<u32>,
}

/// Tracks previous cumulative `InboundRtp` packet counters and `bytes_received` to compute
/// interval packet loss and fallback incoming bitrate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboundLossTracker {
    prev: Option<(u64, u64)>,
    prev_bytes: Option<(u64, i64)>,
}

impl InboundLossTracker {
    /// Resets stored counters (e.g. on call teardown or reconnect).
    pub fn reset(&mut self) {
        self.prev = None;
        self.prev_bytes = None;
    }

    /// Records cumulative `(bytes_received, timestamp_us)` and returns interval bitrate in `kbps`.
    #[must_use]
    pub fn update_incoming_bytes(&mut self, bytes_received: u64, timestamp_us: i64) -> Option<u32> {
        let prev = self.prev_bytes.replace((bytes_received, timestamp_us))?;
        if bytes_received < prev.0 || timestamp_us <= prev.1 {
            return None;
        }
        let delta_bytes = bytes_received.saturating_sub(prev.0);
        let delta_us = u64::try_from(timestamp_us.saturating_sub(prev.1)).ok()?;
        if delta_us == 0 || delta_bytes == 0 {
            return None;
        }
        let kbps = ((delta_bytes as f64) * 8_000.0 / (delta_us as f64))
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        Some(kbps)
    }

    /// Records the current cumulative `(packets_received, packets_lost)` snapshot and
    /// returns the interval loss percentage in `0.0..=100.0` when a positive delta exists.
    ///
    /// Returns `None` on the first snapshot, when counters reset/regressed, or when no
    /// new packets were observed in the interval.
    #[must_use]
    pub fn update(&mut self, packets_received: u64, packets_lost: u64) -> Option<f32> {
        let prev = self.prev.replace((packets_received, packets_lost))?;
        if packets_received < prev.0 || packets_lost < prev.1 {
            return None;
        }
        let delta_received = packets_received.saturating_sub(prev.0);
        let delta_lost = packets_lost.saturating_sub(prev.1);
        let delta_total = delta_received.saturating_add(delta_lost);
        if delta_total == 0 {
            return None;
        }
        Some(((delta_lost as f64 / delta_total as f64) * 100.0).clamp(0.0, 100.0) as f32)
    }
}

/// Extracts [`WebRtcQualitySample`] from LiveKit WebRTC [`SessionStats`].
///
/// Returns `None` when no real finite RTT measurement is present yet.
#[must_use]
pub fn extract_webrtc_quality(
    stats: &SessionStats,
    inbound_tracker: &mut InboundLossTracker,
) -> Option<WebRtcQualitySample> {
    let mut remote_rtt_sum = 0.0_f64;
    let mut remote_rtt_count = 0_u32;
    let mut nominated_pair_rtt_sum = 0.0_f64;
    let mut nominated_pair_rtt_count = 0_u32;
    let mut succeeded_pair_rtt_sum = 0.0_f64;
    let mut succeeded_pair_rtt_count = 0_u32;
    let mut nominated_incoming_bps: Option<f64> = None;
    let mut succeeded_incoming_bps: Option<f64> = None;
    let mut nominated_bytes_sample: Option<(u64, i64)> = None;
    let mut succeeded_bytes_sample: Option<(u64, i64)> = None;

    let mut max_jitter_sec = 0.0_f64;
    let mut has_jitter = false;

    let mut remote_loss_sum = 0.0_f64;
    let mut remote_loss_count = 0_u32;
    let mut has_inbound_rtp = false;
    let mut inbound_packets_received = 0_u64;
    let mut inbound_packets_lost = 0_u64;

    for stat in stats
        .publisher_stats
        .iter()
        .chain(stats.subscriber_stats.iter())
    {
        match stat {
            RtcStats::RemoteInboundRtp(s) => {
                let rtt = s.remote_inbound.round_trip_time;
                if rtt.is_finite() && rtt > 0.0 {
                    remote_rtt_sum += rtt;
                    remote_rtt_count = remote_rtt_count.saturating_add(1);
                }
                let frac = s.remote_inbound.fraction_lost;
                if frac.is_finite() && frac >= 0.0 {
                    remote_loss_sum += frac;
                    remote_loss_count = remote_loss_count.saturating_add(1);
                }
            }
            RtcStats::CandidatePair(s) => {
                let cp = &s.candidate_pair;
                let rtt = cp.current_round_trip_time;
                let avail_in = cp.available_incoming_bitrate;
                if cp.nominated {
                    if rtt.is_finite() && rtt > 0.0 {
                        nominated_pair_rtt_sum += rtt;
                        nominated_pair_rtt_count = nominated_pair_rtt_count.saturating_add(1);
                    }
                    if avail_in.is_finite() && avail_in > 0.0 {
                        nominated_incoming_bps = Some(
                            nominated_incoming_bps.map_or(avail_in, |prev| prev.max(avail_in)),
                        );
                    }
                    if s.rtc.timestamp > 0 {
                        nominated_bytes_sample = Some(match nominated_bytes_sample {
                            Some((prev_b, prev_ts)) => (
                                prev_b.saturating_add(cp.bytes_received),
                                prev_ts.max(s.rtc.timestamp),
                            ),
                            None => (cp.bytes_received, s.rtc.timestamp),
                        });
                    }
                } else if cp.state == Some(IceCandidatePairState::Succeeded) {
                    if rtt.is_finite() && rtt > 0.0 {
                        succeeded_pair_rtt_sum += rtt;
                        succeeded_pair_rtt_count = succeeded_pair_rtt_count.saturating_add(1);
                    }
                    if avail_in.is_finite() && avail_in > 0.0 {
                        succeeded_incoming_bps = Some(
                            succeeded_incoming_bps.map_or(avail_in, |prev| prev.max(avail_in)),
                        );
                    }
                    if s.rtc.timestamp > 0 {
                        succeeded_bytes_sample = Some(match succeeded_bytes_sample {
                            Some((prev_b, prev_ts)) => (
                                prev_b.saturating_add(cp.bytes_received),
                                prev_ts.max(s.rtc.timestamp),
                            ),
                            None => (cp.bytes_received, s.rtc.timestamp),
                        });
                    }
                }
            }
            RtcStats::InboundRtp(s) => {
                has_inbound_rtp = true;
                let jitter = s.received.jitter;
                if jitter.is_finite() && jitter > 0.0 {
                    max_jitter_sec = max_jitter_sec.max(jitter);
                    has_jitter = true;
                }
                inbound_packets_received =
                    inbound_packets_received.saturating_add(s.received.packets_received);
                if let Ok(lost) = u64::try_from(s.received.packets_lost) {
                    inbound_packets_lost = inbound_packets_lost.saturating_add(lost);
                }
            }
            _ => {}
        }
    }

    let inbound_delta_loss_pct = if has_inbound_rtp {
        inbound_tracker.update(inbound_packets_received, inbound_packets_lost)
    } else {
        None
    };

    let rtt_sec = if remote_rtt_count > 0 {
        Some(remote_rtt_sum / f64::from(remote_rtt_count))
    } else if nominated_pair_rtt_count > 0 {
        Some(nominated_pair_rtt_sum / f64::from(nominated_pair_rtt_count))
    } else if succeeded_pair_rtt_count > 0 {
        Some(succeeded_pair_rtt_sum / f64::from(succeeded_pair_rtt_count))
    } else {
        None
    }?;

    let rtt_ms = seconds_to_clamped_ms(rtt_sec);
    let jitter_ms = if has_jitter {
        seconds_to_clamped_ms(max_jitter_sec)
    } else {
        0
    };
    let loss_pct = if remote_loss_count > 0 {
        let avg_frac = remote_loss_sum / f64::from(remote_loss_count);
        (avg_frac * 100.0).clamp(0.0, 100.0) as f32
    } else {
        inbound_delta_loss_pct.unwrap_or(0.0)
    };

    let bytes_fallback_kbps = nominated_bytes_sample
        .or(succeeded_bytes_sample)
        .and_then(|(bytes, ts)| inbound_tracker.update_incoming_bytes(bytes, ts));

    let available_incoming_bitrate_kbps = nominated_incoming_bps
        .or(succeeded_incoming_bps)
        .map(|bps| (bps / 1000.0).round().clamp(0.0, f64::from(u32::MAX)) as u32)
        .or(bytes_fallback_kbps);

    Some(WebRtcQualitySample {
        rtt_ms,
        jitter_ms,
        loss_pct,
        available_incoming_bitrate_kbps,
    })
}

/// Extracted outbound screen-share video encoder metrics for the call quality HUD.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenEncoderStats {
    pub codec: Option<String>,
    pub hw_encoder: Option<bool>,
    pub bitrate_kbps: Option<u32>,
}

/// Tracks previous cumulative `(bytes_sent, timestamp_us)` for an outbound screen-share track
/// to compute interval bitrate in `kbps`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenBitrateTracker {
    prev: Option<(u64, i64)>,
}

impl ScreenBitrateTracker {
    /// Reset stored counters (e.g. on screen-share start, update, stop, or teardown).
    pub fn reset(&mut self) {
        self.prev = None;
    }

    /// Record cumulative `(bytes_sent, timestamp_us)` and return interval bitrate in `kbps`.
    ///
    /// Returns `None` on the first sample, when counters regress/reset, or when timestamp does
    /// not advance.
    #[must_use]
    pub fn update(&mut self, bytes_sent: u64, timestamp_us: i64) -> Option<u32> {
        let prev = self.prev.replace((bytes_sent, timestamp_us))?;
        if bytes_sent < prev.0 || timestamp_us <= prev.1 {
            return None;
        }
        let delta_bytes = bytes_sent.saturating_sub(prev.0);
        let delta_us = u64::try_from(timestamp_us.saturating_sub(prev.1)).ok()?;
        if delta_us == 0 {
            return None;
        }
        let kbps = ((delta_bytes as f64) * 8_000.0 / (delta_us as f64))
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        Some(kbps)
    }
}

fn normalize_video_codec_mime(mime_type: &str) -> Option<String> {
    let trimmed = mime_type.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .strip_prefix("video/")
        .or_else(|| trimmed.strip_prefix("VIDEO/"))
        .or_else(|| {
            trimmed
                .split_once('/')
                .filter(|(kind, _)| kind.eq_ignore_ascii_case("video"))
                .map(|(_, codec)| codec)
        })
        .unwrap_or(trimmed)
        .trim();
    if bare.is_empty() {
        None
    } else {
        Some(bare.to_ascii_uppercase())
    }
}

fn classify_hw_encoder(power_efficient: bool, encoder_impl: &str) -> Option<bool> {
    if power_efficient {
        return Some(true);
    }
    let trimmed = encoder_impl.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let looks_hw = [
        "nvenc",
        "vaapi",
        "videotoolbox",
        "mediacodec",
        "amf",
        "qsv",
        "mediafoundation",
        "hardware",
        "externalencoder",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    Some(looks_hw)
}

/// Extracts active screen-share codec, hardware-encoder flag, and interval bitrate (`kbps`)
/// from track-level `Vec<RtcStats>` returned by `LocalVideoTrack::get_stats()`.
#[must_use]
pub fn extract_screen_stats(
    stats: &[RtcStats],
    tracker: &mut ScreenBitrateTracker,
) -> ScreenEncoderStats {
    let mut codecs: HashMap<&str, &str> = HashMap::new();
    let mut best_outbound: Option<&livekit::webrtc::stats::OutboundRtpStats> = None;

    for stat in stats {
        match stat {
            RtcStats::Codec(c) if !c.rtc.id.is_empty() && !c.codec.mime_type.is_empty() => {
                codecs.insert(c.rtc.id.as_str(), c.codec.mime_type.as_str());
            }
            RtcStats::OutboundRtp(o) => {
                let is_video =
                    o.stream.kind.eq_ignore_ascii_case("video") || o.stream.kind.is_empty();
                if !is_video {
                    continue;
                }
                let replace = match best_outbound {
                    None => true,
                    Some(prev) => {
                        (o.outbound.active && !prev.outbound.active)
                            || (o.outbound.active == prev.outbound.active
                                && o.sent.bytes_sent >= prev.sent.bytes_sent)
                    }
                };
                if replace {
                    best_outbound = Some(o);
                }
            }
            _ => {}
        }
    }

    let Some(outbound) = best_outbound else {
        return ScreenEncoderStats::default();
    };

    let codec = codecs
        .get(outbound.stream.codec_id.as_str())
        .and_then(|mime| normalize_video_codec_mime(mime));
    let hw_encoder = classify_hw_encoder(
        outbound.outbound.power_efficient_encoder,
        &outbound.outbound.encoder_implementation,
    );
    let bitrate_kbps = tracker.update(outbound.sent.bytes_sent, outbound.rtc.timestamp);

    ScreenEncoderStats {
        codec,
        hw_encoder,
        bitrate_kbps,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CumulativeRatioSample {
    sum: f64,
    count: u64,
}

#[derive(Clone, Debug, Default)]
struct KeyedDeltaRatioTracker {
    prev_by_key: HashMap<String, CumulativeRatioSample>,
}

impl KeyedDeltaRatioTracker {
    fn reset(&mut self) {
        self.prev_by_key.clear();
    }

    /// Updates all observed `(key, sum_seconds, count)` pairs for a stats tick and computes the
    /// sample-weighted interval average `1000.0 * Δsum / Δcount` in milliseconds.
    ///
    /// Returns `None` on the first snapshot, on counter resets/regressions, on non-finite or
    /// non-positive cumulative sums (absent default `0.0` WebRTC fields), or when `Δcount == 0`.
    fn update_tick_ms(&mut self, observations: &[(String, f64, u64)]) -> Option<f32> {
        let mut seen_keys = HashSet::with_capacity(observations.len());
        let mut total_delta_sum = 0.0_f64;
        let mut total_delta_count = 0_u64;

        for (key, sum, count) in observations {
            if !sum.is_finite() || *sum <= 0.0 || *count == 0 {
                continue;
            }
            seen_keys.insert(key.as_str());
            if let Some(prev) = self.prev_by_key.insert(
                key.clone(),
                CumulativeRatioSample {
                    sum: *sum,
                    count: *count,
                },
            ) && *sum >= prev.sum
                && *count > prev.count
            {
                let d_sum = *sum - prev.sum;
                let d_count = count.saturating_sub(prev.count);
                if d_sum.is_finite() && d_sum >= 0.0 && d_count > 0 {
                    total_delta_sum += d_sum;
                    total_delta_count = total_delta_count.saturating_add(d_count);
                }
            }
        }

        self.prev_by_key
            .retain(|k, _| seen_keys.contains(k.as_str()));

        if total_delta_count == 0 || !total_delta_sum.is_finite() || total_delta_sum < 0.0 {
            return None;
        }
        let ms = (total_delta_sum / total_delta_count as f64) * 1000.0;
        if !ms.is_finite() || ms < 0.0 {
            return None;
        }
        Some(ms.clamp(0.0, MAX_QUALITY_MS) as f32)
    }
}

fn stat_key(pc_tag: &str, rtc_id: &str, fallback_prefix: &str, ssrc: u32) -> String {
    if !rtc_id.is_empty() {
        format!("{pc_tag}:{rtc_id}")
    } else {
        format!("{pc_tag}:{fallback_prefix}:{ssrc}")
    }
}

/// Stateful per-stage WebRTC telemetry extractor computing interval deltas (`1000 * Δsum / Δcount`)
/// for audio and video pipeline stages without substituting `0.0` for missing metrics.
#[derive(Clone, Debug, Default)]
pub struct PipelineStatsTracker {
    audio_jitter_buffer: KeyedDeltaRatioTracker,
    audio_decode: KeyedDeltaRatioTracker,
    audio_playout: KeyedDeltaRatioTracker,
    audio_capture: KeyedDeltaRatioTracker,
    video_encode: KeyedDeltaRatioTracker,
    video_jitter_buffer: KeyedDeltaRatioTracker,
    video_decode: KeyedDeltaRatioTracker,
    remote_rtt: KeyedDeltaRatioTracker,
    audio_inbound_loss: InboundLossTracker,
    prev_video_frames_dropped: HashMap<String, u32>,
    cumulative_webrtc_video_dropped: u64,
}

impl PipelineStatsTracker {
    /// Creates an empty [`PipelineStatsTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets all stored interval baselines (e.g. on call teardown or reconnect).
    pub fn reset(&mut self) {
        self.audio_jitter_buffer.reset();
        self.audio_decode.reset();
        self.audio_playout.reset();
        self.audio_capture.reset();
        self.video_encode.reset();
        self.video_jitter_buffer.reset();
        self.video_decode.reset();
        self.remote_rtt.reset();
        self.audio_inbound_loss.reset();
        self.prev_video_frames_dropped.clear();
        self.cumulative_webrtc_video_dropped = 0;
    }

    /// Returns the monotonic cumulative WebRTC video dropped-frame count observed so far.
    #[must_use]
    pub fn cumulative_webrtc_video_dropped(&self) -> u64 {
        self.cumulative_webrtc_video_dropped
    }

    /// Extracts WebRTC-sourced pipeline latency and drop telemetry from [`SessionStats`].
    ///
    /// Missing or first-tick delta metrics are left as `None` (never `Some(0.0)`).
    #[must_use]
    pub fn extract(&mut self, stats: &SessionStats) -> CallPipelineTelemetry {
        let mut selected_pair_ids: HashSet<(&str, &str)> = HashSet::new();
        for (pc_tag, stat) in stats
            .publisher_stats
            .iter()
            .map(|s| ("pub", s))
            .chain(stats.subscriber_stats.iter().map(|s| ("sub", s)))
        {
            if let RtcStats::Transport(t) = stat
                && !t.transport.selected_candidate_pair_id.is_empty()
            {
                selected_pair_ids.insert((pc_tag, t.transport.selected_candidate_pair_id.as_str()));
            }
        }

        let mut audio_jb_obs = Vec::new();
        let mut audio_decode_obs = Vec::new();
        let mut audio_playout_obs = Vec::new();
        let mut audio_capture_obs = Vec::new();
        let mut video_encode_obs = Vec::new();
        let mut video_jb_obs = Vec::new();
        let mut video_decode_obs = Vec::new();
        let mut remote_rtt_obs = Vec::new();

        let mut remote_rtt_inst_sum = 0.0_f64;
        let mut remote_rtt_inst_count = 0_u32;
        let mut selected_pair_rtt_sum = 0.0_f64;
        let mut selected_pair_rtt_count = 0_u32;
        let mut nominated_pair_rtt_sum = 0.0_f64;
        let mut nominated_pair_rtt_count = 0_u32;
        let mut succeeded_pair_rtt_sum = 0.0_f64;
        let mut succeeded_pair_rtt_count = 0_u32;

        let mut audio_max_jitter_sec = 0.0_f64;
        let mut has_audio_jitter = false;
        let mut audio_remote_loss_sum = 0.0_f64;
        let mut audio_remote_loss_count = 0_u32;
        let mut has_audio_inbound = false;
        let mut audio_packets_received = 0_u64;
        let mut audio_packets_lost = 0_u64;

        let mut seen_video_inbound_keys: HashSet<String> = HashSet::new();

        for (pc_tag, stat) in stats
            .publisher_stats
            .iter()
            .map(|s| ("pub", s))
            .chain(stats.subscriber_stats.iter().map(|s| ("sub", s)))
        {
            match stat {
                RtcStats::InboundRtp(s) => {
                    let key = stat_key(pc_tag, &s.rtc.id, "in", s.stream.ssrc);
                    if s.stream.kind.eq_ignore_ascii_case("audio") {
                        has_audio_inbound = true;
                        let jitter = s.received.jitter;
                        if jitter.is_finite() && jitter > 0.0 {
                            audio_max_jitter_sec = audio_max_jitter_sec.max(jitter);
                            has_audio_jitter = true;
                        }
                        audio_packets_received =
                            audio_packets_received.saturating_add(s.received.packets_received);
                        if let Ok(lost) = u64::try_from(s.received.packets_lost) {
                            audio_packets_lost = audio_packets_lost.saturating_add(lost);
                        }
                        audio_jb_obs.push((
                            key.clone(),
                            s.inbound.jitter_buffer_delay,
                            s.inbound.jitter_buffer_emitted_count,
                        ));
                        let proc_count = if s.inbound.frames_decoded > 0 {
                            u64::from(s.inbound.frames_decoded)
                        } else if s.inbound.jitter_buffer_emitted_count > 0 {
                            s.inbound.jitter_buffer_emitted_count
                        } else {
                            s.inbound.total_samples_received
                        };
                        audio_decode_obs.push((key, s.inbound.total_processing_delay, proc_count));
                    } else if s.stream.kind.eq_ignore_ascii_case("video") {
                        video_jb_obs.push((
                            key.clone(),
                            s.inbound.jitter_buffer_delay,
                            s.inbound.jitter_buffer_emitted_count,
                        ));
                        video_decode_obs.push((
                            key.clone(),
                            s.inbound.total_decode_time,
                            u64::from(s.inbound.frames_decoded),
                        ));
                        let cur_dropped = s.inbound.frames_dropped;
                        if let Some(prev_dropped) = self
                            .prev_video_frames_dropped
                            .insert(key.clone(), cur_dropped)
                        {
                            if cur_dropped > prev_dropped {
                                self.cumulative_webrtc_video_dropped = self
                                    .cumulative_webrtc_video_dropped
                                    .saturating_add(u64::from(cur_dropped - prev_dropped));
                            }
                        } else if cur_dropped > 0 {
                            self.cumulative_webrtc_video_dropped = self
                                .cumulative_webrtc_video_dropped
                                .saturating_add(u64::from(cur_dropped));
                        }
                        seen_video_inbound_keys.insert(key);
                    }
                }
                RtcStats::OutboundRtp(s) if s.stream.kind.eq_ignore_ascii_case("video") => {
                    let key = stat_key(pc_tag, &s.rtc.id, "out", s.stream.ssrc);
                    video_encode_obs.push((
                        key,
                        s.outbound.total_encode_time,
                        u64::from(s.outbound.frames_encoded),
                    ));
                }
                RtcStats::MediaPlayout(s)
                    if s.audio_playout.kind.is_empty()
                        || s.audio_playout.kind.eq_ignore_ascii_case("audio") =>
                {
                    let key = stat_key(pc_tag, &s.rtc.id, "playout", 0);
                    audio_playout_obs.push((
                        key,
                        s.audio_playout.total_playout_delay,
                        s.audio_playout.total_samples_count,
                    ));
                }
                RtcStats::MediaSource(s) if s.source.kind.eq_ignore_ascii_case("audio") => {
                    let key = stat_key(pc_tag, &s.rtc.id, "source", 0);
                    audio_capture_obs.push((
                        key,
                        s.audio.total_capture_delay,
                        s.audio.total_samples_captured,
                    ));
                }
                RtcStats::RemoteInboundRtp(s) => {
                    let key = stat_key(pc_tag, &s.rtc.id, "remote_in", s.stream.ssrc);
                    remote_rtt_obs.push((
                        key,
                        s.remote_inbound.total_round_trip_time,
                        s.remote_inbound.round_trip_time_measurements,
                    ));
                    let rtt = s.remote_inbound.round_trip_time;
                    if rtt.is_finite() && rtt > 0.0 {
                        remote_rtt_inst_sum += rtt;
                        remote_rtt_inst_count = remote_rtt_inst_count.saturating_add(1);
                    }
                    if s.stream.kind.eq_ignore_ascii_case("audio") {
                        let frac = s.remote_inbound.fraction_lost;
                        if frac.is_finite() && frac >= 0.0 {
                            audio_remote_loss_sum += frac;
                            audio_remote_loss_count = audio_remote_loss_count.saturating_add(1);
                        }
                    }
                }
                RtcStats::CandidatePair(s) => {
                    let cp = &s.candidate_pair;
                    let rtt = cp.current_round_trip_time;
                    if rtt.is_finite() && rtt > 0.0 {
                        if !s.rtc.id.is_empty()
                            && selected_pair_ids.contains(&(pc_tag, s.rtc.id.as_str()))
                        {
                            selected_pair_rtt_sum += rtt;
                            selected_pair_rtt_count = selected_pair_rtt_count.saturating_add(1);
                        } else if cp.nominated {
                            nominated_pair_rtt_sum += rtt;
                            nominated_pair_rtt_count = nominated_pair_rtt_count.saturating_add(1);
                        } else if cp.state == Some(IceCandidatePairState::Succeeded) {
                            succeeded_pair_rtt_sum += rtt;
                            succeeded_pair_rtt_count = succeeded_pair_rtt_count.saturating_add(1);
                        }
                    }
                }
                _ => {}
            }
        }

        self.prev_video_frames_dropped
            .retain(|k, _| seen_video_inbound_keys.contains(k));

        let audio_inbound_delta_loss = if has_audio_inbound {
            self.audio_inbound_loss
                .update(audio_packets_received, audio_packets_lost)
        } else {
            None
        };

        let remote_rtt_delta_ms = self.remote_rtt.update_tick_ms(&remote_rtt_obs);
        let network_rtt_ms = if let Some(ms) = remote_rtt_delta_ms {
            Some(ms.round().clamp(0.0, MAX_QUALITY_MS as f32) as u32)
        } else if remote_rtt_inst_count > 0 {
            Some(seconds_to_clamped_ms(
                remote_rtt_inst_sum / f64::from(remote_rtt_inst_count),
            ))
        } else if selected_pair_rtt_count > 0 {
            Some(seconds_to_clamped_ms(
                selected_pair_rtt_sum / f64::from(selected_pair_rtt_count),
            ))
        } else if nominated_pair_rtt_count > 0 {
            Some(seconds_to_clamped_ms(
                nominated_pair_rtt_sum / f64::from(nominated_pair_rtt_count),
            ))
        } else if succeeded_pair_rtt_count > 0 {
            Some(seconds_to_clamped_ms(
                succeeded_pair_rtt_sum / f64::from(succeeded_pair_rtt_count),
            ))
        } else {
            None
        };

        let audio_loss_pct = if audio_remote_loss_count > 0 {
            let avg = audio_remote_loss_sum / f64::from(audio_remote_loss_count);
            Some((avg * 100.0).clamp(0.0, 100.0) as f32)
        } else {
            audio_inbound_delta_loss
        };

        CallPipelineTelemetry {
            audio_capture_ms: self.audio_capture.update_tick_ms(&audio_capture_obs),
            audio_jitter_ms: has_audio_jitter.then(|| seconds_to_clamped_ms(audio_max_jitter_sec)),
            audio_jitter_buffer_ms: self.audio_jitter_buffer.update_tick_ms(&audio_jb_obs),
            audio_playout_delay_ms: self.audio_playout.update_tick_ms(&audio_playout_obs),
            audio_decode_ms: self.audio_decode.update_tick_ms(&audio_decode_obs),
            audio_loss_pct,
            network_rtt_ms,
            video_encode_ms: self.video_encode.update_tick_ms(&video_encode_obs),
            video_jitter_buffer_ms: self.video_jitter_buffer.update_tick_ms(&video_jb_obs),
            video_decode_ms: self.video_decode.update_tick_ms(&video_decode_obs),
            video_dropped_frames: self.cumulative_webrtc_video_dropped,
            ..CallPipelineTelemetry::default()
        }
    }
}

/// Delta of active speakers computed across consecutive LiveKit speaker updates.
pub struct SpeakerDelta {
    pub started: Vec<Uuid>,
    pub stopped: Vec<Uuid>,
}

/// Updates `active` speaker set and returns newly started and stopped speaker IDs.
pub fn update_active_speakers(
    active: &mut HashSet<Uuid>,
    next_speakers: HashSet<Uuid>,
) -> SpeakerDelta {
    let started = next_speakers.difference(active).copied().collect();
    let stopped = active.difference(&next_speakers).copied().collect();
    *active = next_speakers;
    SpeakerDelta { started, stopped }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_speakers_delta_emits_started_and_stopped() {
        let u1 = Uuid::from_u128(1);
        let u2 = Uuid::from_u128(2);
        let u3 = Uuid::from_u128(3);
        let mut active = HashSet::new();

        let d1 = update_active_speakers(&mut active, HashSet::from([u1, u2]));
        assert_eq!(
            d1.started.into_iter().collect::<HashSet<_>>(),
            HashSet::from([u1, u2])
        );
        assert!(d1.stopped.is_empty());

        let d2 = update_active_speakers(&mut active, HashSet::from([u2, u3]));
        assert_eq!(d2.started, vec![u3]);
        assert_eq!(d2.stopped, vec![u1]);

        let d3 = update_active_speakers(&mut active, HashSet::new());
        assert!(d3.started.is_empty());
        assert_eq!(
            d3.stopped.into_iter().collect::<HashSet<_>>(),
            HashSet::from([u2, u3])
        );
        assert!(active.is_empty());
    }

    #[test]
    fn extract_webrtc_quality_returns_none_for_empty_stats() {
        let mut tracker = InboundLossTracker::default();
        let stats = SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: Vec::new(),
        };
        assert_eq!(extract_webrtc_quality(&stats, &mut tracker), None);
    }

    #[test]
    fn extract_webrtc_quality_returns_none_without_real_rtt() {
        use livekit::webrtc::stats::{InboundRtpStats, dictionaries};

        let mut tracker = InboundLossTracker::default();
        let stats = SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 500,
                    packets_lost: 5,
                    jitter: 0.012,
                },
                ..Default::default()
            })],
        };
        assert_eq!(extract_webrtc_quality(&stats, &mut tracker), None);
    }

    #[test]
    fn extract_webrtc_quality_uses_remote_inbound_and_inbound_stats() {
        use livekit::webrtc::stats::{InboundRtpStats, RemoteInboundRtpStats, dictionaries};

        let mut tracker = InboundLossTracker::default();
        let remote = RemoteInboundRtpStats {
            remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                round_trip_time: 0.042,
                fraction_lost: 0.025,
                ..Default::default()
            },
            ..Default::default()
        };
        let inbound = InboundRtpStats {
            received: dictionaries::ReceivedRtpStreamStats {
                packets_received: 950,
                packets_lost: 50,
                jitter: 0.015,
            },
            ..Default::default()
        };
        let stats = SessionStats {
            publisher_stats: vec![RtcStats::RemoteInboundRtp(remote)],
            subscriber_stats: vec![RtcStats::InboundRtp(inbound)],
        };

        let sample =
            extract_webrtc_quality(&stats, &mut tracker).expect("expected valid quality stats");
        assert_eq!(sample.rtt_ms, 42);
        assert_eq!(sample.jitter_ms, 15);
        assert!(
            (sample.loss_pct - 2.5).abs() < 1e-4,
            "loss_pct={}",
            sample.loss_pct
        );
    }

    #[test]
    fn extract_webrtc_quality_keeps_zero_fraction_lost_with_nonzero_stream() {
        use livekit::webrtc::stats::{InboundRtpStats, RemoteInboundRtpStats, dictionaries};

        let mut tracker = InboundLossTracker::default();
        let clean_stream = RemoteInboundRtpStats {
            remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                round_trip_time: 0.040,
                fraction_lost: 0.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let lossy_stream = RemoteInboundRtpStats {
            remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                round_trip_time: 0.060,
                fraction_lost: 0.10,
                ..Default::default()
            },
            ..Default::default()
        };
        let stats = SessionStats {
            publisher_stats: vec![
                RtcStats::RemoteInboundRtp(clean_stream.clone()),
                RtcStats::RemoteInboundRtp(lossy_stream),
            ],
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 100,
                    packets_lost: 50,
                    jitter: 0.010,
                },
                ..Default::default()
            })],
        };

        let sample =
            extract_webrtc_quality(&stats, &mut tracker).expect("expected averaged quality");
        assert_eq!(sample.rtt_ms, 50);
        assert_eq!(sample.jitter_ms, 10);
        assert!(
            (sample.loss_pct - 5.0).abs() < 1e-4,
            "loss_pct={}",
            sample.loss_pct
        );

        // Single clean RemoteInboundRtp (fraction_lost == 0.0) must report 0.0% rather than
        // falling back to InboundRtp counters.
        let clean_only = SessionStats {
            publisher_stats: vec![RtcStats::RemoteInboundRtp(clean_stream)],
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 150,
                    packets_lost: 100,
                    jitter: 0.005,
                },
                ..Default::default()
            })],
        };
        let clean_sample =
            extract_webrtc_quality(&clean_only, &mut tracker).expect("expected 0% remote loss");
        assert!(
            (clean_sample.loss_pct - 0.0).abs() < 1e-4,
            "loss_pct={}",
            clean_sample.loss_pct
        );
    }

    #[test]
    fn extract_webrtc_quality_falls_back_to_candidate_pair_and_inbound_interval_delta() {
        use livekit::webrtc::stats::{CandidatePairStats, InboundRtpStats, dictionaries};

        let mut tracker = InboundLossTracker::default();
        let make_stats = |packets_received: u64, packets_lost: i64| {
            let failed_pair = CandidatePairStats {
                candidate_pair: dictionaries::CandidatePairStats {
                    nominated: false,
                    state: Some(IceCandidatePairState::Failed),
                    current_round_trip_time: 0.500,
                    ..Default::default()
                },
                ..Default::default()
            };
            let nominated_pair = CandidatePairStats {
                candidate_pair: dictionaries::CandidatePairStats {
                    nominated: true,
                    state: Some(IceCandidatePairState::Succeeded),
                    current_round_trip_time: 0.035,
                    ..Default::default()
                },
                ..Default::default()
            };
            let inbound = InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received,
                    packets_lost,
                    jitter: 0.008,
                },
                ..Default::default()
            };
            SessionStats {
                publisher_stats: vec![
                    RtcStats::CandidatePair(failed_pair),
                    RtcStats::CandidatePair(nominated_pair),
                ],
                subscriber_stats: vec![RtcStats::InboundRtp(inbound)],
            }
        };

        // Tick 1: baseline snapshot after a long clean call — no interval delta yet.
        let s1 = extract_webrtc_quality(&make_stats(100_000, 0), &mut tracker)
            .expect("expected candidate pair fallback");
        assert_eq!(s1.rtt_ms, 35);
        assert_eq!(s1.jitter_ms, 8);
        assert!((s1.loss_pct - 0.0).abs() < 1e-4, "loss_pct={}", s1.loss_pct);

        // Tick 2: sudden loss spike (80 received, 20 lost => 20% interval loss, not ~0.02%).
        let s2 = extract_webrtc_quality(&make_stats(100_080, 20), &mut tracker)
            .expect("expected interval spike");
        assert!(
            (s2.loss_pct - 20.0).abs() < 1e-4,
            "loss_pct={}",
            s2.loss_pct
        );

        // Tick 3: counter reset (e.g. stream recreated) must not produce garbage.
        let s3 =
            extract_webrtc_quality(&make_stats(50, 0), &mut tracker).expect("expected clean reset");
        assert!((s3.loss_pct - 0.0).abs() < 1e-4, "loss_pct={}", s3.loss_pct);

        // Tick 4: next interval after reset computes normally (90 received, 10 lost => 10%).
        let s4 = extract_webrtc_quality(&make_stats(140, 10), &mut tracker)
            .expect("expected post-reset delta");
        assert!(
            (s4.loss_pct - 10.0).abs() < 1e-4,
            "loss_pct={}",
            s4.loss_pct
        );
    }

    #[test]
    fn extract_webrtc_quality_ignores_non_finite_and_negative_packet_loss() {
        use livekit::webrtc::stats::{
            CandidatePairStats, InboundRtpStats, RemoteInboundRtpStats, dictionaries,
        };

        let mut tracker = InboundLossTracker::default();
        let invalid_only = SessionStats {
            publisher_stats: vec![RtcStats::RemoteInboundRtp(RemoteInboundRtpStats {
                remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                    round_trip_time: f64::NAN,
                    fraction_lost: f64::INFINITY,
                    ..Default::default()
                },
                ..Default::default()
            })],
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 0,
                    packets_lost: -12,
                    jitter: f64::NEG_INFINITY,
                },
                ..Default::default()
            })],
        };
        assert_eq!(extract_webrtc_quality(&invalid_only, &mut tracker), None);

        let negative_loss_with_packets = SessionStats {
            publisher_stats: vec![RtcStats::CandidatePair(CandidatePairStats {
                candidate_pair: dictionaries::CandidatePairStats {
                    nominated: true,
                    state: Some(IceCandidatePairState::Succeeded),
                    current_round_trip_time: 0.025,
                    ..Default::default()
                },
                ..Default::default()
            })],
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 100,
                    packets_lost: -5,
                    jitter: 0.005,
                },
                ..Default::default()
            })],
        };
        let neg_sample = extract_webrtc_quality(&negative_loss_with_packets, &mut tracker)
            .expect("expected valid stats");
        assert_eq!(neg_sample.rtt_ms, 25);
        assert_eq!(neg_sample.jitter_ms, 5);
        assert!(
            (neg_sample.loss_pct - 0.0).abs() < 1e-4,
            "loss_pct={}",
            neg_sample.loss_pct
        );

        let clamped = SessionStats {
            publisher_stats: vec![RtcStats::RemoteInboundRtp(RemoteInboundRtpStats {
                remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                    round_trip_time: 120.0,
                    fraction_lost: 2.5,
                    ..Default::default()
                },
                ..Default::default()
            })],
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                received: dictionaries::ReceivedRtpStreamStats {
                    packets_received: 10,
                    packets_lost: 0,
                    jitter: 90.0,
                },
                ..Default::default()
            })],
        };
        let clamped_sample =
            extract_webrtc_quality(&clamped, &mut tracker).expect("expected clamped stats");
        assert_eq!(clamped_sample.rtt_ms, 60_000);
        assert_eq!(clamped_sample.jitter_ms, 60_000);
        assert!(
            (clamped_sample.loss_pct - 100.0).abs() < 1e-4,
            "loss_pct={}",
            clamped_sample.loss_pct
        );
    }

    #[test]
    fn stats_extracts_available_incoming_bitrate_from_candidate_pair() {
        use livekit::webrtc::stats::{CandidatePairStats, dictionaries};

        let mut tracker = InboundLossTracker::default();
        let nominated = CandidatePairStats {
            rtc: dictionaries::RtcStats {
                timestamp: 1_000_000,
                ..Default::default()
            },
            candidate_pair: dictionaries::CandidatePairStats {
                nominated: true,
                state: Some(IceCandidatePairState::Succeeded),
                current_round_trip_time: 0.050,
                available_incoming_bitrate: 128_000.0,
                bytes_received: 10_000,
                ..Default::default()
            },
        };
        let succeeded_other = CandidatePairStats {
            rtc: dictionaries::RtcStats {
                timestamp: 1_000_000,
                ..Default::default()
            },
            candidate_pair: dictionaries::CandidatePairStats {
                nominated: false,
                state: Some(IceCandidatePairState::Succeeded),
                current_round_trip_time: 0.080,
                available_incoming_bitrate: 512_000.0,
                ..Default::default()
            },
        };
        let stats = SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: vec![
                RtcStats::CandidatePair(succeeded_other),
                RtcStats::CandidatePair(nominated),
            ],
        };
        let sample = extract_webrtc_quality(&stats, &mut tracker).expect("valid quality sample");
        assert_eq!(sample.available_incoming_bitrate_kbps, Some(128));

        // When available_incoming_bitrate is absent (0.0), falls back to bytes_received delta.
        let make_bytes_only = |bytes_received: u64, timestamp: i64| SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: vec![RtcStats::CandidatePair(CandidatePairStats {
                rtc: dictionaries::RtcStats {
                    timestamp,
                    ..Default::default()
                },
                candidate_pair: dictionaries::CandidatePairStats {
                    nominated: true,
                    state: Some(IceCandidatePairState::Succeeded),
                    current_round_trip_time: 0.045,
                    available_incoming_bitrate: 0.0,
                    bytes_received,
                    ..Default::default()
                },
            })],
        };
        let mut tracker2 = InboundLossTracker::default();
        let s1 = extract_webrtc_quality(&make_bytes_only(10_000, 1_000_000), &mut tracker2)
            .expect("baseline sample");
        assert_eq!(s1.available_incoming_bitrate_kbps, None);
        // +15_000 bytes over 1.0s => 120 kbps
        let s2 = extract_webrtc_quality(&make_bytes_only(25_000, 2_000_000), &mut tracker2)
            .expect("delta sample");
        assert_eq!(s2.available_incoming_bitrate_kbps, Some(120));
    }

    #[test]
    fn stats_extracts_active_screen_codec_hw_and_bitrate() {
        use livekit::webrtc::stats::{CodecStats, OutboundRtpStats, dictionaries};

        let mut tracker = ScreenBitrateTracker::default();
        let make_frame = |bytes_sent: u64,
                          timestamp_us: i64,
                          mime: &str,
                          power_efficient: bool,
                          encoder_impl: &str| {
            vec![
                RtcStats::Codec(CodecStats {
                    rtc: dictionaries::RtcStats {
                        id: "codec-1".to_string(),
                        timestamp: timestamp_us,
                    },
                    codec: dictionaries::CodecStats {
                        mime_type: mime.to_string(),
                        ..Default::default()
                    },
                }),
                RtcStats::OutboundRtp(OutboundRtpStats {
                    rtc: dictionaries::RtcStats {
                        id: "outbound-1".to_string(),
                        timestamp: timestamp_us,
                    },
                    stream: dictionaries::RtpStreamStats {
                        kind: "video".to_string(),
                        codec_id: "codec-1".to_string(),
                        ..Default::default()
                    },
                    sent: dictionaries::SentRtpStreamStats {
                        packets_sent: 100,
                        bytes_sent,
                    },
                    outbound: dictionaries::OutboundRtpStreamStats {
                        active: true,
                        power_efficient_encoder: power_efficient,
                        encoder_implementation: encoder_impl.to_string(),
                        ..Default::default()
                    },
                }),
            ]
        };

        // First snapshot: codec + HW detected, no bitrate delta yet.
        let s1 = extract_screen_stats(
            &make_frame(100_000, 1_000_000, "video/H264", true, "NVENC"),
            &mut tracker,
        );
        assert_eq!(s1.codec.as_deref(), Some("H264"));
        assert_eq!(s1.hw_encoder, Some(true));
        assert_eq!(s1.bitrate_kbps, None);

        // 2 seconds later, +1_000_000 bytes => 4000 kbps.
        let s2 = extract_screen_stats(
            &make_frame(1_100_000, 3_000_000, "video/H264", true, "NVENC"),
            &mut tracker,
        );
        assert_eq!(s2.codec.as_deref(), Some("H264"));
        assert_eq!(s2.hw_encoder, Some(true));
        assert_eq!(s2.bitrate_kbps, Some(4000));

        // Software VP8 fallback: power_efficient=false, libvpx => hw_encoder = Some(false).
        // Counter reset (bytes_sent < prev) must return None for bitrate instead of garbage.
        let s3 = extract_screen_stats(
            &make_frame(50_000, 5_000_000, "video/VP8", false, "libvpx"),
            &mut tracker,
        );
        assert_eq!(s3.codec.as_deref(), Some("VP8"));
        assert_eq!(s3.hw_encoder, Some(false));
        assert_eq!(s3.bitrate_kbps, None);

        // Next interval computes cleanly after counter reset (+250_000 bytes over 1s => 2000 kbps).
        let s4 = extract_screen_stats(
            &make_frame(300_000, 6_000_000, "video/VP8", false, "libvpx"),
            &mut tracker,
        );
        assert_eq!(s4.bitrate_kbps, Some(2000));

        // Explicit reset clears previous baseline.
        tracker.reset();
        let s5 = extract_screen_stats(
            &make_frame(550_000, 7_000_000, "video/VP8", false, "libvpx"),
            &mut tracker,
        );
        assert_eq!(s5.bitrate_kbps, None);
    }

    #[test]
    fn pipeline_stats_tracker_computes_deltas_handles_regressions_and_separates_audio_video() {
        use livekit::webrtc::stats::{
            CandidatePairStats, InboundRtpStats, MediaPlayoutStats, MediaSourceStats,
            OutboundRtpStats, RemoteInboundRtpStats, TransportStats, dictionaries,
        };

        let mut tracker = PipelineStatsTracker::new();

        let make_tick = |jb_delay_a: f64,
                         jb_cnt_a: u64,
                         proc_delay_a: f64,
                         play_delay: f64,
                         play_cnt: u64,
                         cap_delay: f64,
                         cap_cnt: u64,
                         v_enc_time: f64,
                         v_enc_frames: u32,
                         v_jb_delay: f64,
                         v_jb_cnt: u64,
                         v_dec_time: f64,
                         v_dec_frames: u32,
                         v_dropped: u32| {
            SessionStats {
                publisher_stats: vec![
                    RtcStats::MediaSource(MediaSourceStats {
                        rtc: dictionaries::RtcStats {
                            id: "src-audio".to_string(),
                            timestamp: 1,
                        },
                        source: dictionaries::MediaSourceStats {
                            kind: "audio".to_string(),
                            ..Default::default()
                        },
                        audio: dictionaries::AudioSourceStats {
                            total_capture_delay: cap_delay,
                            total_samples_captured: cap_cnt,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    RtcStats::OutboundRtp(OutboundRtpStats {
                        rtc: dictionaries::RtcStats {
                            id: "out-video".to_string(),
                            timestamp: 1,
                        },
                        stream: dictionaries::RtpStreamStats {
                            kind: "video".to_string(),
                            ..Default::default()
                        },
                        outbound: dictionaries::OutboundRtpStreamStats {
                            total_encode_time: v_enc_time,
                            frames_encoded: v_enc_frames,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    RtcStats::Transport(TransportStats {
                        transport: dictionaries::TransportStats {
                            selected_candidate_pair_id: "pair-selected".to_string(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    RtcStats::CandidatePair(CandidatePairStats {
                        rtc: dictionaries::RtcStats {
                            id: "pair-selected".to_string(),
                            timestamp: 1,
                        },
                        candidate_pair: dictionaries::CandidatePairStats {
                            current_round_trip_time: 0.032,
                            nominated: false,
                            ..Default::default()
                        },
                    }),
                    RtcStats::CandidatePair(CandidatePairStats {
                        rtc: dictionaries::RtcStats {
                            id: "pair-other".to_string(),
                            timestamp: 1,
                        },
                        candidate_pair: dictionaries::CandidatePairStats {
                            current_round_trip_time: 0.200,
                            nominated: true,
                            ..Default::default()
                        },
                    }),
                ],
                subscriber_stats: vec![
                    RtcStats::InboundRtp(InboundRtpStats {
                        rtc: dictionaries::RtcStats {
                            id: "in-audio".to_string(),
                            timestamp: 1,
                        },
                        stream: dictionaries::RtpStreamStats {
                            kind: "audio".to_string(),
                            ..Default::default()
                        },
                        received: dictionaries::ReceivedRtpStreamStats {
                            packets_received: 100,
                            packets_lost: 0,
                            jitter: 0.007,
                        },
                        inbound: dictionaries::InboundRtpStreamStats {
                            jitter_buffer_delay: jb_delay_a,
                            jitter_buffer_emitted_count: jb_cnt_a,
                            total_processing_delay: proc_delay_a,
                            ..Default::default()
                        },
                    }),
                    RtcStats::InboundRtp(InboundRtpStats {
                        rtc: dictionaries::RtcStats {
                            id: "in-video".to_string(),
                            timestamp: 1,
                        },
                        stream: dictionaries::RtpStreamStats {
                            kind: "video".to_string(),
                            ..Default::default()
                        },
                        inbound: dictionaries::InboundRtpStreamStats {
                            jitter_buffer_delay: v_jb_delay,
                            jitter_buffer_emitted_count: v_jb_cnt,
                            total_decode_time: v_dec_time,
                            frames_decoded: v_dec_frames,
                            frames_dropped: v_dropped,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    RtcStats::MediaPlayout(MediaPlayoutStats {
                        rtc: dictionaries::RtcStats {
                            id: "playout-audio".to_string(),
                            timestamp: 1,
                        },
                        audio_playout: dictionaries::AudioPlayoutStats {
                            kind: "audio".to_string(),
                            total_playout_delay: play_delay,
                            total_samples_count: play_cnt,
                            ..Default::default()
                        },
                    }),
                ],
            }
        };

        // Tick 1: baseline snapshot -> all delta latencies MUST be None (never fake 0.0).
        let t1 = tracker.extract(&make_tick(
            1.0, 100, 0.2, 2.0, 100, 0.5, 100, 0.1, 10, 0.4, 10, 0.05, 10, 2,
        ));
        assert_eq!(t1.audio_jitter_buffer_ms, None);
        assert_eq!(t1.audio_decode_ms, None);
        assert_eq!(t1.audio_playout_delay_ms, None);
        assert_eq!(t1.audio_capture_ms, None);
        assert_eq!(t1.video_encode_ms, None);
        assert_eq!(t1.video_jitter_buffer_ms, None);
        assert_eq!(t1.video_decode_ms, None);
        // Selected candidate pair RTT (32 ms) must beat unselected nominated pair (200 ms).
        assert_eq!(t1.network_rtt_ms, Some(32));
        assert_eq!(t1.audio_jitter_ms, Some(7));
        assert_eq!(t1.video_dropped_frames, 2);

        // Tick 2: exact interval deltas in ms.
        let t2 = tracker.extract(&make_tick(
            3.5, 200, // Δ = 2.5 / 100 = 25.0 ms
            0.7, // Δ = 0.5 / 100 = 5.0 ms
            5.0, 200, // Δ = 3.0 / 100 = 30.0 ms
            1.7, 200, // Δ = 1.2 / 100 = 12.0 ms
            0.25, 20, // Δ = 0.15 / 10 = 15.0 ms
            0.85, 20, // Δ = 0.45 / 10 = 45.0 ms
            0.13, 20, // Δ = 0.08 / 10 = 8.0 ms
            5,  // +3 dropped frames -> cumulative 5
        ));
        assert!((t2.audio_jitter_buffer_ms.expect("audio jb") - 25.0).abs() < 1e-3);
        assert!((t2.audio_decode_ms.expect("audio decode") - 5.0).abs() < 1e-3);
        assert!((t2.audio_playout_delay_ms.expect("playout") - 30.0).abs() < 1e-3);
        assert!((t2.audio_capture_ms.expect("capture") - 12.0).abs() < 1e-3);
        assert!((t2.video_encode_ms.expect("video encode") - 15.0).abs() < 1e-3);
        assert!((t2.video_jitter_buffer_ms.expect("video jb") - 45.0).abs() < 1e-3);
        assert!((t2.video_decode_ms.expect("video decode") - 8.0).abs() < 1e-3);
        assert_eq!(t2.video_dropped_frames, 5);

        // Tick 3: counter regression -> all regressed delta metrics return None, dropped stays monotonic.
        let t3 = tracker.extract(&make_tick(
            0.5, 50, 0.1, 0.5, 50, 0.2, 50, 0.02, 2, 0.04, 2, 0.01, 2, 1,
        ));
        assert_eq!(t3.audio_jitter_buffer_ms, None);
        assert_eq!(t3.audio_decode_ms, None);
        assert_eq!(t3.audio_playout_delay_ms, None);
        assert_eq!(t3.audio_capture_ms, None);
        assert_eq!(t3.video_encode_ms, None);
        assert_eq!(t3.video_jitter_buffer_ms, None);
        assert_eq!(t3.video_decode_ms, None);
        assert_eq!(t3.video_dropped_frames, 5);

        // RemoteInboundRtp audio loss does not leak video-only stats and overrides candidate pair RTT.
        let remote_stats = SessionStats {
            publisher_stats: vec![RtcStats::RemoteInboundRtp(RemoteInboundRtpStats {
                rtc: dictionaries::RtcStats {
                    id: "rem-audio".to_string(),
                    timestamp: 2,
                },
                stream: dictionaries::RtpStreamStats {
                    kind: "audio".to_string(),
                    ..Default::default()
                },
                remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                    round_trip_time: 0.018,
                    fraction_lost: 0.03,
                    ..Default::default()
                },
                ..Default::default()
            })],
            subscriber_stats: Vec::new(),
        };
        let t4 = tracker.extract(&remote_stats);
        assert_eq!(t4.network_rtt_ms, Some(18));
        assert!((t4.audio_loss_pct.expect("audio loss") - 3.0).abs() < 1e-3);
        assert_eq!(t4.video_encode_ms, None);
        assert_eq!(t4.video_decode_ms, None);
    }

    #[test]
    fn pipeline_stats_tracker_preserves_cumulative_webrtc_video_dropped() {
        use crate::audio::AudioIoMetrics;
        use livekit::webrtc::stats::{InboundRtpStats, dictionaries};
        use std::sync::atomic::Ordering;

        let mut tracker = PipelineStatsTracker::new();
        assert_eq!(tracker.cumulative_webrtc_video_dropped(), 0);

        let make_video_stats = |dropped: u32| SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: vec![RtcStats::InboundRtp(InboundRtpStats {
                rtc: dictionaries::RtcStats {
                    id: "in-video".to_string(),
                    timestamp: 1,
                },
                stream: dictionaries::RtpStreamStats {
                    kind: "video".to_string(),
                    ..Default::default()
                },
                inbound: dictionaries::InboundRtpStreamStats {
                    frames_dropped: dropped,
                    ..Default::default()
                },
                ..Default::default()
            })],
        };

        let _ = tracker.extract(&make_video_stats(3));
        assert_eq!(tracker.cumulative_webrtc_video_dropped(), 3);
        let _ = tracker.extract(&make_video_stats(7));
        assert_eq!(tracker.cumulative_webrtc_video_dropped(), 7);

        // Simulate `room.get_stats()` timeout (`stats.is_none()`): seeding from
        // `cumulative_webrtc_video_dropped()` keeps total monotonic alongside local drops.
        let local_metrics = AudioIoMetrics::new();
        local_metrics
            .video_dropped_frames
            .store(2, Ordering::Relaxed);
        let mut fallback_telemetry = CallPipelineTelemetry {
            video_dropped_frames: tracker.cumulative_webrtc_video_dropped(),
            ..CallPipelineTelemetry::default()
        };
        local_metrics.apply_to_telemetry(&mut fallback_telemetry);
        assert_eq!(fallback_telemetry.video_dropped_frames, 9);

        tracker.reset();
        assert_eq!(tracker.cumulative_webrtc_video_dropped(), 0);
    }

    #[test]
    fn pipeline_stats_tracker_separates_publisher_and_subscriber_stat_keys() {
        use livekit::webrtc::stats::{
            CandidatePairStats, MediaPlayoutStats, TransportStats, dictionaries,
        };

        let mut tracker = PipelineStatsTracker::new();

        let make_stats =
            |pub_delay: f64, pub_cnt: u64, sub_delay: f64, sub_cnt: u64| SessionStats {
                publisher_stats: vec![
                    RtcStats::MediaPlayout(MediaPlayoutStats {
                        rtc: dictionaries::RtcStats {
                            id: "AP".to_string(),
                            timestamp: 1,
                        },
                        audio_playout: dictionaries::AudioPlayoutStats {
                            kind: "audio".to_string(),
                            total_playout_delay: pub_delay,
                            total_samples_count: pub_cnt,
                            ..Default::default()
                        },
                    }),
                    RtcStats::Transport(TransportStats {
                        transport: dictionaries::TransportStats {
                            selected_candidate_pair_id: "CP0".to_string(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    RtcStats::CandidatePair(CandidatePairStats {
                        rtc: dictionaries::RtcStats {
                            id: "CP0".to_string(),
                            timestamp: 1,
                        },
                        candidate_pair: dictionaries::CandidatePairStats {
                            current_round_trip_time: 0.020,
                            nominated: false,
                            ..Default::default()
                        },
                    }),
                ],
                subscriber_stats: vec![
                    RtcStats::MediaPlayout(MediaPlayoutStats {
                        rtc: dictionaries::RtcStats {
                            id: "AP".to_string(),
                            timestamp: 1,
                        },
                        audio_playout: dictionaries::AudioPlayoutStats {
                            kind: "audio".to_string(),
                            total_playout_delay: sub_delay,
                            total_samples_count: sub_cnt,
                            ..Default::default()
                        },
                    }),
                    RtcStats::CandidatePair(CandidatePairStats {
                        rtc: dictionaries::RtcStats {
                            id: "CP0".to_string(),
                            timestamp: 1,
                        },
                        candidate_pair: dictionaries::CandidatePairStats {
                            current_round_trip_time: 0.200,
                            nominated: false,
                            ..Default::default()
                        },
                    }),
                ],
            };

        // Tick 1: baseline; only publisher's selected CP0 (20 ms) should be used, not subscriber's
        // unselected CP0 (200 ms).
        let t1 = tracker.extract(&make_stats(1.0, 100, 5.0, 100));
        assert_eq!(t1.audio_playout_delay_ms, None);
        assert_eq!(t1.network_rtt_ms, Some(20));

        // Tick 2: pub Δ = 1.0/100 (10 ms), sub Δ = 4.0/100 (40 ms) => weighted avg 25.0 ms.
        let t2 = tracker.extract(&make_stats(2.0, 200, 9.0, 200));
        assert!((t2.audio_playout_delay_ms.expect("playout delta") - 25.0).abs() < 1e-3);
        assert_eq!(t2.network_rtt_ms, Some(20));
    }

    #[test]
    fn pipeline_stats_tracker_clears_baseline_on_zero_counter_reset() {
        use livekit::webrtc::stats::{MediaPlayoutStats, dictionaries};

        let mut tracker = PipelineStatsTracker::new();
        let make_playout = |delay: f64, cnt: u64| SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: vec![RtcStats::MediaPlayout(MediaPlayoutStats {
                rtc: dictionaries::RtcStats {
                    id: "AP".to_string(),
                    timestamp: 1,
                },
                audio_playout: dictionaries::AudioPlayoutStats {
                    kind: "audio".to_string(),
                    total_playout_delay: delay,
                    total_samples_count: cnt,
                    ..Default::default()
                },
            })],
        };

        // Tick 1: baseline (1.0, 100).
        assert_eq!(
            tracker
                .extract(&make_playout(1.0, 100))
                .audio_playout_delay_ms,
            None
        );
        // Tick 2: valid delta (2.0 / 100 = 20.0 ms).
        let t2 = tracker
            .extract(&make_playout(3.0, 200))
            .audio_playout_delay_ms
            .expect("valid tick 2 delta");
        assert!((t2 - 20.0).abs() < 1e-3);

        // Tick 3: counter resets to (0.0, 0) -> must evict stale (3.0, 200) baseline.
        assert_eq!(
            tracker
                .extract(&make_playout(0.0, 0))
                .audio_playout_delay_ms,
            None
        );

        // Tick 4: resumes at (4.0, 250) (> old 3.0, 200) -> must re-baseline (None), NOT diff
        // against the evicted pre-reset baseline.
        assert_eq!(
            tracker
                .extract(&make_playout(4.0, 250))
                .audio_playout_delay_ms,
            None
        );

        // Tick 5: next valid delta from fresh baseline (1.5 / 50 = 30.0 ms).
        let t5 = tracker
            .extract(&make_playout(5.5, 300))
            .audio_playout_delay_ms
            .expect("valid post-reset delta");
        assert!((t5 - 30.0).abs() < 1e-3);
    }
}
