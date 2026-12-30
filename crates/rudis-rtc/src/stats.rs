//! WebRTC session quality extraction and speaker-delta helpers for `rudis-media-worker`.

use std::collections::HashSet;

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

/// Extracts `(rtt_ms, jitter_ms, loss_pct)` from LiveKit WebRTC [`SessionStats`].
///
/// Returns `None` when no finite quality metrics or packet counters are present yet.
#[must_use]
pub fn extract_webrtc_quality(stats: &SessionStats) -> Option<(u32, u32, f32)> {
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
                if frac.is_finite() && frac > 0.0 {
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

    let rtt_sec = if remote_rtt_count > 0 {
        Some(remote_rtt_sum / f64::from(remote_rtt_count))
    } else if nominated_pair_rtt_count > 0 {
        Some(nominated_pair_rtt_sum / f64::from(nominated_pair_rtt_count))
    } else if succeeded_pair_rtt_count > 0 {
        Some(succeeded_pair_rtt_sum / f64::from(succeeded_pair_rtt_count))
    } else {
        None
    };

    let inbound_total = inbound_packets_received.saturating_add(inbound_packets_lost);
    if rtt_sec.is_none() && !has_jitter && remote_loss_count == 0 && inbound_total == 0 {
        return None;
    }

    let rtt_ms = rtt_sec.map_or(0, seconds_to_clamped_ms);
    let jitter_ms = if has_jitter {
        seconds_to_clamped_ms(max_jitter_sec)
    } else {
        0
    };
    let loss_pct = if remote_loss_count > 0 {
        let avg_frac = remote_loss_sum / f64::from(remote_loss_count);
        (avg_frac * 100.0).clamp(0.0, 100.0) as f32
    } else if inbound_total > 0 {
        ((inbound_packets_lost as f64 / inbound_total as f64) * 100.0).clamp(0.0, 100.0) as f32
    } else {
        0.0
    };

    Some((rtt_ms, jitter_ms, loss_pct))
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
        let stats = SessionStats {
            publisher_stats: Vec::new(),
            subscriber_stats: Vec::new(),
        };
        assert_eq!(extract_webrtc_quality(&stats), None);
    }

    #[test]
    fn extract_webrtc_quality_uses_remote_inbound_and_inbound_stats() {
        use livekit::webrtc::stats::{InboundRtpStats, RemoteInboundRtpStats, dictionaries};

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
            extract_webrtc_quality(&stats).expect("expected valid quality stats");
        assert_eq!(rtt_ms, 42);
        assert_eq!(jitter_ms, 15);
        assert!((loss_pct - 2.5).abs() < 1e-4, "loss_pct={loss_pct}");
    }

    #[test]
    fn extract_webrtc_quality_falls_back_to_candidate_pair_and_inbound_loss() {
        use livekit::webrtc::stats::{CandidatePairStats, InboundRtpStats, dictionaries};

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
                packets_received: 90,
                packets_lost: 10,
                jitter: 0.008,
            },
            ..Default::default()
        };
        let stats = SessionStats {
            publisher_stats: vec![
                RtcStats::CandidatePair(failed_pair),
                RtcStats::CandidatePair(nominated_pair),
            ],
            subscriber_stats: vec![RtcStats::InboundRtp(inbound)],
        };

        let (rtt_ms, jitter_ms, loss_pct) =
            extract_webrtc_quality(&stats).expect("expected candidate pair fallback");
        assert_eq!(rtt_ms, 35);
        assert_eq!(jitter_ms, 8);
        assert!((loss_pct - 10.0).abs() < 1e-4, "loss_pct={loss_pct}");
    }

    #[test]
    fn extract_webrtc_quality_ignores_non_finite_and_negative_packet_loss() {
        use livekit::webrtc::stats::{InboundRtpStats, RemoteInboundRtpStats, dictionaries};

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
        assert_eq!(extract_webrtc_quality(&invalid_only), None);

        let negative_loss_with_packets = SessionStats {
            publisher_stats: Vec::new(),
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
            extract_webrtc_quality(&negative_loss_with_packets).expect("expected valid stats");
        assert_eq!(rtt_ms, 0);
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
            extract_webrtc_quality(&clamped).expect("expected clamped stats");
        assert_eq!(rtt_ms, 60_000);
        assert_eq!(jitter_ms, 60_000);
        assert!((loss_pct - 100.0).abs() < 1e-4, "loss_pct={loss_pct}");
    }
}
