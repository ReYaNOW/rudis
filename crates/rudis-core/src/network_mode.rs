//! Adaptive network mode controller (`Auto` / `Probe` / `Survival`) for low-bandwidth calls.
//!
//! Guarantees zero degradation on `Normal` (`WifiOrEthernet` / desktop default):
//! no active probes, no overhead, and no arbitration until `Cellular` soft-start or
//! sustained degradation triggers `Survival`.

use std::time::{Duration, Instant};

use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, NetworkTransportClass};

use crate::http_client::ProbeMeasurement;

/// Hard timeout for the initial Cellular call-start probe (`36 KiB` in `<= 1.2s` => `>= 240 kbps`).
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
/// Expected minimum payload size (`36 KiB`) for `GET /api/v1/network/probe` to be considered valid.
pub const PROBE_EXPECTED_BYTES: usize = 36_864;
/// Freshness window for reusing a recent probe outcome on Cellular rejoin.
pub const PROBE_FRESH_TTL: Duration = Duration::from_secs(30);
/// Minimum throughput (`kbps`) required for the initial Cellular probe to pass into `Normal`.
pub const PROBE_MIN_THROUGHPUT_KBPS: f64 = 240.0;
/// Maximum acceptable RTC RTT (`ms`) for the initial Cellular probe to pass into `Normal`.
pub const PROBE_MAX_RTT_MS: u32 = 250;
/// Maximum acceptable RTC packet loss (`%`) for the initial Cellular probe to pass into `Normal`.
pub const PROBE_MAX_LOSS_PCT: f32 = 3.0;

/// Sustained degradation hold window (`4–5s`) before switching `Normal -> Survival`.
pub const DEGRADATION_HOLD_DURATION: Duration = Duration::from_secs(4);
/// Incoming bitrate threshold (`kbps`) below which active video counts as degraded.
pub const DEGRADATION_MIN_BITRATE_KBPS: u32 = 200;
/// Minimum packet loss (`%`) combined with [`DEGRADATION_MIN_RTT_MS`] to count as degraded.
pub const DEGRADATION_MIN_LOSS_PCT: f32 = 5.0;
/// Minimum RTT (`ms`) combined with [`DEGRADATION_MIN_LOSS_PCT`] to count as degraded.
pub const DEGRADATION_MIN_RTT_MS: u32 = 250;
/// Consecutive WebSocket `PingTimeout` events required to switch `Normal -> Survival`.
pub const DEGRADATION_PING_TIMEOUT_STREAK: u32 = 2;

/// Minimum consecutive stable RTC duration (`>= 12s`) before attempting a recovery re-probe.
pub const RECOVERY_STABLE_DURATION: Duration = Duration::from_secs(12);
/// Maximum RTT (`ms`) considered stable for recovery re-probe.
pub const RECOVERY_MAX_RTT_MS: u32 = 200;
/// Maximum packet loss (`%`) considered stable for recovery re-probe.
pub const RECOVERY_MAX_LOSS_PCT: f32 = 1.5;
/// Hard timeout for recovery re-probe (`36 KiB` in `<= 0.96s` => `>= 300 kbps`).
pub const REPROBE_TIMEOUT: Duration = Duration::from_millis(960);
/// Minimum throughput (`kbps`) required for recovery re-probe to return to `Normal`.
pub const REPROBE_MIN_THROUGHPUT_KBPS: f64 = 300.0;
/// Escalating backoff intervals (seconds) after failed recovery re-probes (`45s -> 90s -> 180s`).
pub const REPROBE_BACKOFF_SECS: [u64; 3] = [45, 90, 180];

/// Internal phase of [`NetworkModeController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkModePhase {
    Normal,
    Probe,
    Survival,
}

/// Reason why the controller requested an active `GET /api/v1/network/probe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeReason {
    /// Initial Cellular call-start probe (`<= 1.2s`, `>= 240 kbps`).
    CellularCallStart,
    /// Recovery re-probe from `Survival` (`<= 0.96s`, `>= 300 kbps`) during a speech pause.
    RecoveryReprobe,
}

impl ProbeReason {
    /// Returns the hard HTTP timeout for this probe reason.
    #[must_use]
    pub const fn timeout(self) -> Duration {
        match self {
            Self::CellularCallStart => PROBE_TIMEOUT,
            Self::RecoveryReprobe => REPROBE_TIMEOUT,
        }
    }
}

/// Output of a state-machine transition on [`NetworkModeController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkModeTransition {
    pub previous_mode: EffectiveNetworkMode,
    pub effective_mode: EffectiveNetworkMode,
    pub probe_pending: bool,
    pub start_probe: Option<ProbeReason>,
    pub cancel_probe: bool,
    pub profile_changed: bool,
}

#[derive(Clone, Copy, Debug)]
struct LastProbeRecord {
    at: Instant,
    passed: bool,
}

/// Deterministic state machine managing `Auto` / `Normal` / `LowBandwidth` network modes.
#[derive(Debug)]
pub struct NetworkModeController {
    preference: NetworkModePreference,
    transport: NetworkTransportClass,
    phase: NetworkModePhase,
    last_probe: Option<LastProbeRecord>,
    degradation_since: Option<Instant>,
    stable_since: Option<Instant>,
    reprobe_in_flight: bool,
    reprobe_backoff_step: usize,
    next_reprobe_earliest: Option<Instant>,
    ping_timeout_streak: u32,
    last_rtc_rtt_ms: Option<u32>,
    last_rtc_loss_pct: Option<f32>,
}

impl NetworkModeController {
    /// Creates a new controller initialized from persisted preference and current transport.
    #[must_use]
    pub fn new(preference: NetworkModePreference, transport: NetworkTransportClass) -> Self {
        let phase = match preference {
            NetworkModePreference::LowBandwidth => NetworkModePhase::Survival,
            NetworkModePreference::Auto | NetworkModePreference::Normal => NetworkModePhase::Normal,
        };
        Self {
            preference,
            transport,
            phase,
            last_probe: None,
            degradation_since: None,
            stable_since: None,
            reprobe_in_flight: false,
            reprobe_backoff_step: 0,
            next_reprobe_earliest: None,
            ping_timeout_streak: 0,
            last_rtc_rtt_ms: None,
            last_rtc_loss_pct: None,
        }
    }

    #[must_use]
    pub const fn preference(&self) -> NetworkModePreference {
        self.preference
    }

    #[must_use]
    pub const fn transport(&self) -> NetworkTransportClass {
        self.transport
    }

    #[must_use]
    pub const fn phase(&self) -> NetworkModePhase {
        self.phase
    }

    #[must_use]
    pub const fn effective_mode(&self) -> EffectiveNetworkMode {
        match self.phase {
            NetworkModePhase::Normal => EffectiveNetworkMode::Normal,
            NetworkModePhase::Probe | NetworkModePhase::Survival => EffectiveNetworkMode::Survival,
        }
    }

    #[must_use]
    pub const fn probe_pending(&self) -> bool {
        matches!(self.phase, NetworkModePhase::Probe)
    }

    /// Updates user preference (`Auto` / `Normal` / `LowBandwidth`).
    pub fn set_preference(
        &mut self,
        preference: NetworkModePreference,
        in_call: bool,
        now: Instant,
    ) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        let was_probing = prev_probe || self.reprobe_in_flight;

        self.preference = preference;
        self.degradation_since = None;
        self.stable_since = None;
        self.reprobe_in_flight = false;
        self.reprobe_backoff_step = 0;
        self.next_reprobe_earliest = None;
        self.ping_timeout_streak = 0;

        let mut start_probe = None;
        match preference {
            NetworkModePreference::Normal => {
                self.phase = NetworkModePhase::Normal;
            }
            NetworkModePreference::LowBandwidth => {
                self.phase = NetworkModePhase::Survival;
            }
            NetworkModePreference::Auto => {
                if !in_call || self.transport != NetworkTransportClass::Cellular {
                    self.phase = NetworkModePhase::Normal;
                } else {
                    start_probe = self.evaluate_cellular_entry(now);
                }
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe,
            cancel_probe: was_probing && start_probe.is_none(),
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Handles OS transport changes (e.g. `Cellular -> WifiOrEthernet`, `Offline -> Cellular`).
    pub fn on_network_changed(
        &mut self,
        transport: NetworkTransportClass,
        in_call: bool,
        now: Instant,
    ) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        let prev_transport = self.transport;
        let was_probing = prev_probe || self.reprobe_in_flight;

        self.transport = transport;
        self.reprobe_in_flight = false;
        self.ping_timeout_streak = 0;

        let mut start_probe = None;
        if self.preference == NetworkModePreference::Auto {
            match transport {
                NetworkTransportClass::WifiOrEthernet => {
                    // Transitioning to Wi-Fi/Ethernet resets Survival/Probe to Normal immediately.
                    self.phase = NetworkModePhase::Normal;
                    self.degradation_since = None;
                    self.stable_since = None;
                    self.reprobe_backoff_step = 0;
                    self.next_reprobe_earliest = None;
                }
                NetworkTransportClass::Cellular => {
                    if in_call && prev_transport != NetworkTransportClass::Cellular {
                        self.degradation_since = None;
                        self.stable_since = None;
                        start_probe = self.evaluate_cellular_entry(now);
                    } else if !in_call && self.phase == NetworkModePhase::Probe {
                        self.phase = NetworkModePhase::Normal;
                    }
                }
                NetworkTransportClass::Offline => {
                    // Cancel any in-flight probe; do not falsely promote to Normal while offline.
                    if self.phase == NetworkModePhase::Probe {
                        self.phase = NetworkModePhase::Survival;
                    }
                    self.degradation_since = None;
                    self.stable_since = None;
                }
                NetworkTransportClass::Unknown => {
                    if self.phase == NetworkModePhase::Probe {
                        self.phase = NetworkModePhase::Normal;
                    }
                }
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        let keep_existing_probe = prev_probe && next_probe && start_probe.is_none();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe,
            cancel_probe: was_probing && !keep_existing_probe,
            profile_changed: prev_mode != next_mode
                || prev_probe != next_probe
                || prev_transport != transport,
        }
    }

    /// Evaluates initial call-join mode right before `JoinParams` is constructed.
    pub fn on_call_starting(&mut self, now: Instant) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        let was_probing = prev_probe || self.reprobe_in_flight;

        self.degradation_since = None;
        self.stable_since = None;
        self.reprobe_in_flight = false;
        self.reprobe_backoff_step = 0;
        self.next_reprobe_earliest = None;
        self.last_rtc_rtt_ms = None;
        self.last_rtc_loss_pct = None;

        let mut start_probe = None;
        match self.preference {
            NetworkModePreference::Normal => {
                self.phase = NetworkModePhase::Normal;
            }
            NetworkModePreference::LowBandwidth => {
                self.phase = NetworkModePhase::Survival;
            }
            NetworkModePreference::Auto => {
                if self.transport == NetworkTransportClass::Cellular {
                    start_probe = self.evaluate_cellular_entry(now);
                } else {
                    self.phase = NetworkModePhase::Normal;
                }
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe,
            cancel_probe: was_probing && start_probe.is_none(),
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Resets per-call probe/degradation state when leaving or ending a call.
    pub fn on_call_ended(&mut self, _now: Instant) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        let was_probing = prev_probe || self.reprobe_in_flight;

        self.degradation_since = None;
        self.stable_since = None;
        self.reprobe_in_flight = false;
        self.reprobe_backoff_step = 0;
        self.next_reprobe_earliest = None;
        self.last_rtc_rtt_ms = None;
        self.last_rtc_loss_pct = None;

        if self.phase == NetworkModePhase::Probe {
            self.phase = match self.preference {
                NetworkModePreference::LowBandwidth => NetworkModePhase::Survival,
                NetworkModePreference::Auto | NetworkModePreference::Normal => {
                    NetworkModePhase::Normal
                }
            };
        } else if self.preference == NetworkModePreference::Auto
            && self.phase == NetworkModePhase::Survival
            && matches!(
                self.transport,
                NetworkTransportClass::WifiOrEthernet | NetworkTransportClass::Unknown
            )
        {
            self.phase = NetworkModePhase::Normal;
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe: None,
            cancel_probe: was_probing,
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Records a WebSocket `PingTimeout` event. `>= 2` consecutive timeouts trigger `Survival`.
    pub fn on_ws_ping_timeout(&mut self, _now: Instant) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        self.ping_timeout_streak = self.ping_timeout_streak.saturating_add(1);

        if self.preference == NetworkModePreference::Auto
            && self.phase == NetworkModePhase::Normal
            && self.ping_timeout_streak >= DEGRADATION_PING_TIMEOUT_STREAK
        {
            self.phase = NetworkModePhase::Survival;
            self.degradation_since = None;
            self.stable_since = None;
            self.reprobe_backoff_step = 0;
            self.next_reprobe_earliest = None;
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe: None,
            cancel_probe: false,
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Resets the consecutive WebSocket `PingTimeout` streak upon healthy WS traffic
    /// and recovers from idle `Survival` in `Auto` mode.
    pub fn on_ws_healthy(&mut self, in_call: bool, now: Instant) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        self.ping_timeout_streak = 0;

        let mut start_probe = None;
        let mut cancel_probe = false;
        if self.preference == NetworkModePreference::Auto
            && !in_call
            && self.phase == NetworkModePhase::Survival
        {
            match self.transport {
                NetworkTransportClass::WifiOrEthernet | NetworkTransportClass::Unknown => {
                    cancel_probe = self.reprobe_in_flight;
                    self.phase = NetworkModePhase::Normal;
                    self.degradation_since = None;
                    self.stable_since = None;
                    self.reprobe_in_flight = false;
                    self.reprobe_backoff_step = 0;
                    self.next_reprobe_earliest = None;
                }
                NetworkTransportClass::Cellular => {
                    let backoff_ready = self
                        .next_reprobe_earliest
                        .is_none_or(|earliest| now >= earliest);
                    if !self.reprobe_in_flight && backoff_ready {
                        self.reprobe_in_flight = true;
                        start_probe = Some(ProbeReason::RecoveryReprobe);
                    }
                }
                NetworkTransportClass::Offline => {}
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe,
            cancel_probe,
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Feeds periodic RTC connection quality stats into the dynamic degradation/recovery FSM.
    pub fn on_rtc_quality(
        &mut self,
        rtt_ms: u32,
        loss_pct: f32,
        available_incoming_bitrate_kbps: Option<u32>,
        has_active_video: bool,
        speech_active: bool,
        now: Instant,
    ) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();
        let sanitized_loss = if loss_pct.is_finite() {
            loss_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        self.last_rtc_rtt_ms = Some(rtt_ms);
        self.last_rtc_loss_pct = Some(sanitized_loss);

        let mut start_probe = None;
        if self.preference == NetworkModePreference::Auto
            && self.transport != NetworkTransportClass::Offline
        {
            match self.phase {
                NetworkModePhase::Normal => {
                    let bitrate_degraded = has_active_video
                        && available_incoming_bitrate_kbps
                            .is_some_and(|kbps| kbps < DEGRADATION_MIN_BITRATE_KBPS);
                    let loss_rtt_degraded = sanitized_loss >= DEGRADATION_MIN_LOSS_PCT
                        && rtt_ms >= DEGRADATION_MIN_RTT_MS;
                    if bitrate_degraded || loss_rtt_degraded {
                        let since = *self.degradation_since.get_or_insert(now);
                        if now.saturating_duration_since(since) >= DEGRADATION_HOLD_DURATION {
                            self.phase = NetworkModePhase::Survival;
                            self.degradation_since = None;
                            self.stable_since = None;
                            self.reprobe_backoff_step = 0;
                            self.next_reprobe_earliest = None;
                        }
                    } else {
                        self.degradation_since = None;
                    }
                }
                NetworkModePhase::Survival => {
                    let stable =
                        rtt_ms < RECOVERY_MAX_RTT_MS && sanitized_loss < RECOVERY_MAX_LOSS_PCT;
                    if stable {
                        let since = *self.stable_since.get_or_insert(now);
                        let held_long_enough =
                            now.saturating_duration_since(since) >= RECOVERY_STABLE_DURATION;
                        let backoff_ready = self
                            .next_reprobe_earliest
                            .is_none_or(|earliest| now >= earliest);
                        if held_long_enough
                            && !speech_active
                            && !self.reprobe_in_flight
                            && backoff_ready
                        {
                            self.reprobe_in_flight = true;
                            start_probe = Some(ProbeReason::RecoveryReprobe);
                        }
                    } else {
                        self.stable_since = None;
                    }
                }
                NetworkModePhase::Probe => {}
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe,
            cancel_probe: false,
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    /// Re-checks whether a pending recovery re-probe can launch now that speech has paused.
    pub fn on_speech_pause(&mut self, now: Instant) -> Option<ProbeReason> {
        if self.preference != NetworkModePreference::Auto
            || self.phase != NetworkModePhase::Survival
            || self.transport == NetworkTransportClass::Offline
            || self.reprobe_in_flight
        {
            return None;
        }
        let since = self.stable_since?;
        let held_long_enough = now.saturating_duration_since(since) >= RECOVERY_STABLE_DURATION;
        let backoff_ready = self
            .next_reprobe_earliest
            .is_none_or(|earliest| now >= earliest);
        if held_long_enough && backoff_ready {
            self.reprobe_in_flight = true;
            Some(ProbeReason::RecoveryReprobe)
        } else {
            None
        }
    }

    /// Applies the outcome of an active `GET /api/v1/network/probe` measurement.
    pub fn on_probe_result(
        &mut self,
        reason: ProbeReason,
        measurement: Result<ProbeMeasurement, ()>,
        now: Instant,
    ) -> NetworkModeTransition {
        let prev_mode = self.effective_mode();
        let prev_probe = self.probe_pending();

        if self.preference != NetworkModePreference::Auto {
            self.reprobe_in_flight = false;
            return NetworkModeTransition {
                previous_mode: prev_mode,
                effective_mode: prev_mode,
                probe_pending: prev_probe,
                start_probe: None,
                cancel_probe: false,
                profile_changed: false,
            };
        }

        match reason {
            ProbeReason::CellularCallStart => {
                if self.phase != NetworkModePhase::Probe {
                    return NetworkModeTransition {
                        previous_mode: prev_mode,
                        effective_mode: prev_mode,
                        probe_pending: prev_probe,
                        start_probe: None,
                        cancel_probe: false,
                        profile_changed: false,
                    };
                }
                let rtc_ok = self
                    .last_rtc_rtt_ms
                    .is_none_or(|rtt| rtt < PROBE_MAX_RTT_MS)
                    && self
                        .last_rtc_loss_pct
                        .is_none_or(|loss| loss < PROBE_MAX_LOSS_PCT);
                let passed = match measurement {
                    Ok(m) => {
                        m.bytes_received >= PROBE_EXPECTED_BYTES
                            && m.elapsed <= PROBE_TIMEOUT
                            && m.throughput_kbps >= PROBE_MIN_THROUGHPUT_KBPS
                            && rtc_ok
                    }
                    Err(()) => false,
                };
                self.last_probe = Some(LastProbeRecord { at: now, passed });
                if passed {
                    self.phase = NetworkModePhase::Normal;
                    self.degradation_since = None;
                    self.stable_since = None;
                } else {
                    self.phase = NetworkModePhase::Survival;
                    self.stable_since = None;
                    self.reprobe_backoff_step = 0;
                    self.next_reprobe_earliest = None;
                }
            }
            ProbeReason::RecoveryReprobe => {
                if !self.reprobe_in_flight || self.phase != NetworkModePhase::Survival {
                    self.reprobe_in_flight = false;
                    return NetworkModeTransition {
                        previous_mode: prev_mode,
                        effective_mode: prev_mode,
                        probe_pending: prev_probe,
                        start_probe: None,
                        cancel_probe: false,
                        profile_changed: false,
                    };
                }
                self.reprobe_in_flight = false;
                let passed = match measurement {
                    Ok(m) => {
                        m.bytes_received >= PROBE_EXPECTED_BYTES
                            && m.elapsed <= REPROBE_TIMEOUT
                            && m.throughput_kbps >= REPROBE_MIN_THROUGHPUT_KBPS
                    }
                    Err(()) => false,
                };
                self.last_probe = Some(LastProbeRecord { at: now, passed });
                if passed {
                    self.phase = NetworkModePhase::Normal;
                    self.degradation_since = None;
                    self.stable_since = None;
                    self.reprobe_backoff_step = 0;
                    self.next_reprobe_earliest = None;
                } else {
                    let idx = self
                        .reprobe_backoff_step
                        .min(REPROBE_BACKOFF_SECS.len().saturating_sub(1));
                    let backoff_secs = REPROBE_BACKOFF_SECS[idx];
                    self.next_reprobe_earliest = Some(now + Duration::from_secs(backoff_secs));
                    self.reprobe_backoff_step = (self.reprobe_backoff_step + 1)
                        .min(REPROBE_BACKOFF_SECS.len().saturating_sub(1));
                }
            }
        }

        let next_mode = self.effective_mode();
        let next_probe = self.probe_pending();
        NetworkModeTransition {
            previous_mode: prev_mode,
            effective_mode: next_mode,
            probe_pending: next_probe,
            start_probe: None,
            cancel_probe: false,
            profile_changed: prev_mode != next_mode || prev_probe != next_probe,
        }
    }

    fn evaluate_cellular_entry(&mut self, now: Instant) -> Option<ProbeReason> {
        if let Some(last) = self.last_probe
            && now.saturating_duration_since(last.at) < PROBE_FRESH_TTL
        {
            self.phase = if last.passed {
                NetworkModePhase::Normal
            } else {
                NetworkModePhase::Survival
            };
            return None;
        }
        self.phase = NetworkModePhase::Probe;
        Some(ProbeReason::CellularCallStart)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger_in_call_degradation(ctrl: &mut NetworkModeController, start: Instant) {
        let _ = ctrl.on_rtc_quality(
            DEGRADATION_MIN_RTT_MS + 50,
            DEGRADATION_MIN_LOSS_PCT + 2.0,
            Some(100),
            true,
            false,
            start,
        );
        let tr = ctrl.on_rtc_quality(
            DEGRADATION_MIN_RTT_MS + 50,
            DEGRADATION_MIN_LOSS_PCT + 2.0,
            Some(100),
            true,
            false,
            start + DEGRADATION_HOLD_DURATION,
        );
        assert_eq!(tr.effective_mode, EffectiveNetworkMode::Survival);
        assert_eq!(ctrl.phase(), NetworkModePhase::Survival);
    }

    #[test]
    fn on_call_ended_recovers_survival_to_normal_on_wifi_and_unknown() {
        let now = Instant::now();

        for transport in [
            NetworkTransportClass::WifiOrEthernet,
            NetworkTransportClass::Unknown,
        ] {
            let mut ctrl = NetworkModeController::new(NetworkModePreference::Auto, transport);
            let _ = ctrl.on_call_starting(now);
            trigger_in_call_degradation(&mut ctrl, now);

            let tr = ctrl.on_call_ended(now + Duration::from_secs(10));
            assert_eq!(tr.previous_mode, EffectiveNetworkMode::Survival);
            assert_eq!(tr.effective_mode, EffectiveNetworkMode::Normal);
            assert_eq!(ctrl.phase(), NetworkModePhase::Normal);
            assert!(tr.profile_changed);
            assert_eq!(tr.start_probe, None);
        }

        // Cellular stays in Survival on call end (must re-probe rather than blindly promote).
        let mut cell = NetworkModeController::new(
            NetworkModePreference::Auto,
            NetworkTransportClass::Cellular,
        );
        let _ = cell.on_call_starting(now);
        let _ = cell.on_probe_result(ProbeReason::CellularCallStart, Err(()), now);
        assert_eq!(cell.phase(), NetworkModePhase::Survival);
        let tr_cell = cell.on_call_ended(now + Duration::from_secs(5));
        assert_eq!(tr_cell.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_cell.profile_changed);

        // Explicit LowBandwidth preference stays in Survival on Wi-Fi.
        let mut manual = NetworkModeController::new(
            NetworkModePreference::LowBandwidth,
            NetworkTransportClass::WifiOrEthernet,
        );
        let tr_manual = manual.on_call_ended(now);
        assert_eq!(tr_manual.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_manual.profile_changed);
    }

    #[test]
    fn on_ws_healthy_recovers_after_ping_timeouts_on_wifi_and_unknown() {
        let now = Instant::now();

        for transport in [
            NetworkTransportClass::WifiOrEthernet,
            NetworkTransportClass::Unknown,
        ] {
            let mut ctrl = NetworkModeController::new(NetworkModePreference::Auto, transport);
            let tr1 = ctrl.on_ws_ping_timeout(now);
            assert_eq!(tr1.effective_mode, EffectiveNetworkMode::Normal);
            let tr2 = ctrl.on_ws_ping_timeout(now + Duration::from_secs(1));
            assert_eq!(tr2.effective_mode, EffectiveNetworkMode::Survival);
            assert!(tr2.profile_changed);

            // While in a call, healthy WS resets the streak only (RTC quality governs recovery).
            let tr_in_call = ctrl.on_ws_healthy(true, now + Duration::from_secs(2));
            assert_eq!(tr_in_call.effective_mode, EffectiveNetworkMode::Survival);
            assert!(!tr_in_call.profile_changed);
            assert_eq!(tr_in_call.start_probe, None);

            // Outside a call, healthy WS on Wi-Fi/Unknown immediately returns to Normal.
            let tr_idle = ctrl.on_ws_healthy(false, now + Duration::from_secs(3));
            assert_eq!(tr_idle.previous_mode, EffectiveNetworkMode::Survival);
            assert_eq!(tr_idle.effective_mode, EffectiveNetworkMode::Normal);
            assert_eq!(ctrl.phase(), NetworkModePhase::Normal);
            assert!(tr_idle.profile_changed);
            assert_eq!(tr_idle.start_probe, None);

            // Ping timeout streak was reset: a single timeout stays Normal.
            let tr_next = ctrl.on_ws_ping_timeout(now + Duration::from_secs(4));
            assert_eq!(tr_next.effective_mode, EffectiveNetworkMode::Normal);
        }
    }

    #[test]
    fn on_ws_healthy_on_cellular_triggers_recovery_reprobe_with_cooldown() {
        let now = Instant::now();
        let mut ctrl = NetworkModeController::new(
            NetworkModePreference::Auto,
            NetworkTransportClass::Cellular,
        );

        let _ = ctrl.on_ws_ping_timeout(now);
        let tr2 = ctrl.on_ws_ping_timeout(now + Duration::from_secs(1));
        assert_eq!(tr2.effective_mode, EffectiveNetworkMode::Survival);

        // First healthy WS outside a call starts a RecoveryReprobe without jumping to Normal.
        let t0 = now + Duration::from_secs(2);
        let tr_probe = ctrl.on_ws_healthy(false, t0);
        assert_eq!(tr_probe.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_probe.profile_changed);
        assert_eq!(tr_probe.start_probe, Some(ProbeReason::RecoveryReprobe));

        // Subsequent healthy WS while probe is in flight does not spawn a duplicate probe.
        let tr_dup = ctrl.on_ws_healthy(false, t0 + Duration::from_secs(1));
        assert_eq!(tr_dup.start_probe, None);

        // Failed probe (slow cellular link) keeps Survival and activates backoff cooldown.
        let t1 = t0 + Duration::from_secs(2);
        let tr_fail = ctrl.on_probe_result(ProbeReason::RecoveryReprobe, Err(()), t1);
        assert_eq!(tr_fail.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_fail.profile_changed);

        // During cooldown window, healthy WS does not re-probe.
        let tr_cool =
            ctrl.on_ws_healthy(false, t1 + Duration::from_secs(REPROBE_BACKOFF_SECS[0] - 1));
        assert_eq!(tr_cool.start_probe, None);

        // Once cooldown elapses, healthy WS triggers a fresh RecoveryReprobe.
        let t2 = t1 + Duration::from_secs(REPROBE_BACKOFF_SECS[0]);
        let tr_retry = ctrl.on_ws_healthy(false, t2);
        assert_eq!(tr_retry.start_probe, Some(ProbeReason::RecoveryReprobe));

        // Passing re-probe promotes back to Normal.
        let tr_pass = ctrl.on_probe_result(
            ProbeReason::RecoveryReprobe,
            Ok(ProbeMeasurement {
                bytes_received: PROBE_EXPECTED_BYTES,
                elapsed: Duration::from_millis(500),
                throughput_kbps: REPROBE_MIN_THROUGHPUT_KBPS + 100.0,
            }),
            t2 + Duration::from_millis(500),
        );
        assert_eq!(tr_pass.previous_mode, EffectiveNetworkMode::Survival);
        assert_eq!(tr_pass.effective_mode, EffectiveNetworkMode::Normal);
        assert_eq!(ctrl.phase(), NetworkModePhase::Normal);
        assert!(tr_pass.profile_changed);
    }

    #[test]
    fn on_ws_healthy_does_not_promote_offline_or_manual_low_bandwidth() {
        let now = Instant::now();

        let mut offline =
            NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Offline);
        let _ = offline.on_ws_ping_timeout(now);
        let _ = offline.on_ws_ping_timeout(now + Duration::from_secs(1));
        let tr_off = offline.on_ws_healthy(false, now + Duration::from_secs(2));
        assert_eq!(tr_off.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_off.profile_changed);
        assert_eq!(tr_off.start_probe, None);

        let mut manual = NetworkModeController::new(
            NetworkModePreference::LowBandwidth,
            NetworkTransportClass::WifiOrEthernet,
        );
        let tr_man = manual.on_ws_healthy(false, now);
        assert_eq!(tr_man.effective_mode, EffectiveNetworkMode::Survival);
        assert!(!tr_man.profile_changed);
        assert_eq!(tr_man.start_probe, None);
    }
}
