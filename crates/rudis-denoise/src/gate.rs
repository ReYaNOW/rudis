//! Local voice activity detection (VAD), Push-to-Talk (PTT), and Always-On transmission gate.

use std::time::Instant;

/// Hold time after voice drops below VAD threshold (ms).
pub const VAD_HOLD_MS: u64 = 250;
/// Hold time after Push-to-Talk key release (ms).
pub const PTT_HOLD_MS: u64 = 150;

const SILENCE_DB: f32 = -100.0;

/// Compute normalized RMS (`0.0..=1.0`) and dBFS (`-100.0..=0.0`) of an `i16` PCM buffer.
#[must_use]
pub fn compute_rms_and_db(samples: &[i16]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, SILENCE_DB);
    }
    let mut sum_sq = 0.0_f64;
    for &s in samples {
        let norm = f64::from(s) / 32_768.0;
        sum_sq += norm * norm;
    }
    let rms = (sum_sq / samples.len() as f64).sqrt().clamp(0.0, 1.0) as f32;
    let db = if rms <= 1e-5 {
        SILENCE_DB
    } else {
        (20.0 * rms.log10()).clamp(SILENCE_DB, 0.0)
    };
    (rms, db)
}

/// Gate operating mode (platform-independent, zero dependency on `rudis-core`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GateMode {
    AlwaysOn,
    VoiceActivity { threshold_db: f32 },
    PushToTalk { active: bool },
}

/// Output of a single [`VoiceGate`] evaluation step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceGateOutput {
    pub transmitting: bool,
    pub rms: f32,
    pub db: f32,
}

/// Local voice activity detection (VAD), Push-to-Talk (PTT), and Always-On transmission gate.
///
/// - AlwaysOn: always transmits.
/// - VoiceActivity: opens when RMS dBFS >= `threshold_db`, holds open for [`VAD_HOLD_MS`] (250 ms).
/// - PushToTalk: opens while `active == true`, holds open for [`PTT_HOLD_MS`] (150 ms) after release.
#[derive(Clone, Debug)]
pub struct VoiceGate {
    mode: GateMode,
    origin: Instant,
    last_active_ms: Option<u64>,
    was_transmitting: bool,
    force_cut_pending: bool,
}

impl VoiceGate {
    #[must_use]
    pub fn new(mode: GateMode) -> Self {
        Self {
            mode,
            origin: Instant::now(),
            last_active_ms: None,
            was_transmitting: false,
            force_cut_pending: false,
        }
    }

    pub fn set_mode(&mut self, mode: GateMode) {
        if !matches!(self.mode, GateMode::PushToTalk { .. })
            && matches!(mode, GateMode::PushToTalk { .. })
        {
            self.last_active_ms = None;
        }
        if matches!(
            mode,
            GateMode::AlwaysOn
                | GateMode::VoiceActivity { .. }
                | GateMode::PushToTalk { active: true }
        ) {
            self.force_cut_pending = false;
        }
        self.mode = mode;
    }

    #[must_use]
    pub fn mode(&self) -> GateMode {
        self.mode
    }

    #[must_use]
    pub fn last_active_ms(&self) -> Option<u64> {
        self.last_active_ms
    }

    /// Evaluate the gate at a monotonic millisecond timestamp (deterministic for tests).
    pub fn evaluate_at_ms(&mut self, samples: &[i16], now_ms: u64) -> VoiceGateOutput {
        let (rms, db) = compute_rms_and_db(samples);
        let transmitting = match self.mode {
            GateMode::AlwaysOn => {
                self.last_active_ms = Some(now_ms);
                true
            }
            GateMode::VoiceActivity { threshold_db } => {
                if db >= threshold_db {
                    self.last_active_ms = Some(now_ms);
                    true
                } else {
                    self.last_active_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) < VAD_HOLD_MS)
                }
            }
            GateMode::PushToTalk { active } => {
                if active {
                    self.last_active_ms = Some(now_ms);
                    true
                } else {
                    self.last_active_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) < PTT_HOLD_MS)
                }
            }
        };
        if transmitting {
            self.force_cut_pending = false;
        }
        self.was_transmitting = transmitting;
        VoiceGateOutput {
            transmitting,
            rms,
            db,
        }
    }

    /// Evaluate the gate using wall-clock [`Instant`].
    pub fn evaluate(&mut self, samples: &[i16], now: Instant) -> VoiceGateOutput {
        let elapsed_ms = now
            .saturating_duration_since(self.origin)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.evaluate_at_ms(samples, elapsed_ms)
    }

    pub fn reset(&mut self) {
        self.last_active_ms = None;
        self.was_transmitting = false;
        self.force_cut_pending = false;
    }

    /// Immediately release Push-to-Talk transmission, bypassing [`PTT_HOLD_MS`].
    ///
    /// Strictly a no-op when the gate is not in [`GateMode::PushToTalk`].
    pub fn force_release(&mut self) {
        if let GateMode::PushToTalk { active } = &mut self.mode {
            *active = false;
            self.last_active_ms = None;
            self.was_transmitting = false;
            self.force_cut_pending = true;
        }
    }

    /// Consumes and returns whether an emergency [`Self::force_release`] requires immediate
    /// zero-leakage gate cutoff (bypassing smooth fade-out).
    #[must_use]
    pub fn take_force_cut(&mut self) -> bool {
        std::mem::take(&mut self.force_cut_pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES_10MS;

    #[test]
    fn test_voice_gate_vad_hold_and_ptt() {
        let loud = vec![10_000_i16; FRAME_SAMPLES_10MS];
        let silence = vec![0_i16; FRAME_SAMPLES_10MS];

        // 1. VoiceActivity: opens above threshold, holds for VAD_HOLD_MS, closes after.
        let mut vad = VoiceGate::new(GateMode::VoiceActivity {
            threshold_db: -40.0,
        });
        assert!(!vad.evaluate_at_ms(&silence, 0).transmitting);
        let open = vad.evaluate_at_ms(&loud, 100);
        assert!(open.transmitting);
        assert!(open.rms > 0.2 && open.db > -20.0);
        assert!(
            vad.evaluate_at_ms(&silence, 100 + VAD_HOLD_MS - 1)
                .transmitting
        );
        assert!(!vad.evaluate_at_ms(&silence, 100 + VAD_HOLD_MS).transmitting);

        // force_release is a no-op in VoiceActivity mode.
        assert!(vad.evaluate_at_ms(&loud, 500).transmitting);
        vad.force_release();
        assert!(vad.evaluate_at_ms(&silence, 510).transmitting);
        assert!(!vad.take_force_cut());

        // 2. PushToTalk: opens while active, holds for PTT_HOLD_MS after release, force_release cuts immediately.
        let mut ptt = VoiceGate::new(GateMode::PushToTalk { active: false });
        assert!(!ptt.evaluate_at_ms(&loud, 0).transmitting);
        ptt.set_mode(GateMode::PushToTalk { active: true });
        assert!(ptt.evaluate_at_ms(&silence, 100).transmitting);
        ptt.set_mode(GateMode::PushToTalk { active: false });
        assert!(
            ptt.evaluate_at_ms(&silence, 100 + PTT_HOLD_MS - 1)
                .transmitting
        );
        assert!(!ptt.evaluate_at_ms(&silence, 100 + PTT_HOLD_MS).transmitting);

        ptt.set_mode(GateMode::PushToTalk { active: true });
        assert!(ptt.evaluate_at_ms(&silence, 400).transmitting);
        ptt.force_release();
        assert_eq!(ptt.mode(), GateMode::PushToTalk { active: false });
        assert!(!ptt.evaluate_at_ms(&silence, 410).transmitting);
        assert!(ptt.take_force_cut());
        assert!(!ptt.take_force_cut());

        // 3. AlwaysOn: always transmits even on silence.
        let mut always = VoiceGate::new(GateMode::AlwaysOn);
        assert!(always.evaluate_at_ms(&silence, 0).transmitting);
    }
}
