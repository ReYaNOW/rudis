//! WebRTC session quality extraction and speaker-delta helpers for `rudis-media-worker`.

use std::collections::{HashMap, HashSet};

use livekit::rtc_engine::SessionStats;
use livekit::webrtc::stats::{IceCandidatePairState, RtcStats};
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

/// Tracks previous cumulative `InboundRtp` packet counters to compute interval packet loss.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboundLossTracker {
    prev: Option<(u64, u64)>,
}

impl InboundLossTracker {
    /// Resets stored counters (e.g. on call teardown or reconnect).
    pub fn reset(&mut self) {
        self.prev = None;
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

/// Extracts `(rtt_ms, jitter_ms, loss_pct)` from LiveKit WebRTC [`SessionStats`].
///
/// Returns `None` when no real finite RTT measurement is present yet.
#[must_use]
pub fn extract_webrtc_quality(
    stats: &SessionStats,
    inbound_tracker: &mut InboundLossTracker,
) -> Option<(u32, u32, f32)> {
    let mut remote_rtt_sum = 0.0_f64;
    let mut remote_rtt_count = 0_u32;
    let mut nominated_pair_rtt_sum = 0.0_f64;
    let mut nominated_pair_rtt_count = 0_u32;
    let mut succeeded_pair_rtt_sum = 0.0_f64;
    let mut succeeded_pair_rtt_count = 0_u32;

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
                if rtt.is_finite() && rtt > 0.0 {
                    if cp.nominated {
                        nominated_pair_rtt_sum += rtt;
                        nominated_pair_rtt_count = nominated_pair_rtt_count.saturating_add(1);
                    } else if cp.state == Some(IceCandidatePairState::Succeeded) {
                        succeeded_pair_rtt_sum += rtt;
                        succeeded_pair_rtt_count = succeeded_pair_rtt_count.saturating_add(1);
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

    Some((rtt_ms, jitter_ms, loss_pct))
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

        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&stats, &mut tracker).expect("expected valid quality stats");
        assert_eq!(rtt_ms, 42);
        assert_eq!(jitter_ms, 15);
        assert!((loss_pct - 2.5).abs() < 1e-4, "loss_pct={loss_pct}");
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

        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&stats, &mut tracker).expect("expected averaged quality");
        assert_eq!(rtt_ms, 50);
        assert_eq!(jitter_ms, 10);
        assert!((loss_pct - 5.0).abs() < 1e-4, "loss_pct={loss_pct}");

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
        let (_, _, loss_pct) =
            extract_webrtc_quality(&clean_only, &mut tracker).expect("expected 0% remote loss");
        assert!((loss_pct - 0.0).abs() < 1e-4, "loss_pct={loss_pct}");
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
        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&make_stats(100_000, 0), &mut tracker)
                .expect("expected candidate pair fallback");
        assert_eq!(rtt_ms, 35);
        assert_eq!(jitter_ms, 8);
        assert!((loss_pct - 0.0).abs() < 1e-4, "loss_pct={loss_pct}");

        // Tick 2: sudden loss spike (80 received, 20 lost => 20% interval loss, not ~0.02%).
        let (_, _, loss_pct) = extract_webrtc_quality(&make_stats(100_080, 20), &mut tracker)
            .expect("expected interval spike");
        assert!((loss_pct - 20.0).abs() < 1e-4, "loss_pct={loss_pct}");

        // Tick 3: counter reset (e.g. stream recreated) must not produce garbage.
        let (_, _, loss_pct) =
            extract_webrtc_quality(&make_stats(50, 0), &mut tracker).expect("expected clean reset");
        assert!((loss_pct - 0.0).abs() < 1e-4, "loss_pct={loss_pct}");

        // Tick 4: next interval after reset computes normally (90 received, 10 lost => 10%).
        let (_, _, loss_pct) = extract_webrtc_quality(&make_stats(140, 10), &mut tracker)
            .expect("expected post-reset delta");
        assert!((loss_pct - 10.0).abs() < 1e-4, "loss_pct={loss_pct}");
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
        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&negative_loss_with_packets, &mut tracker)
                .expect("expected valid stats");
        assert_eq!(rtt_ms, 25);
        assert_eq!(jitter_ms, 5);
        assert!((loss_pct - 0.0).abs() < 1e-4, "loss_pct={loss_pct}");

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
        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&clamped, &mut tracker).expect("expected clamped stats");
        assert_eq!(rtt_ms, 60_000);
        assert_eq!(jitter_ms, 60_000);
        assert!((loss_pct - 100.0).abs() < 1e-4, "loss_pct={loss_pct}");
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
}
