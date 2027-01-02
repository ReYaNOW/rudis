//! Real-time audio DSP primitives: zero-latency peak limiter, smooth VAD/PTT/mute gate
//! envelope, and smooth soft-clipper.

use crate::TARGET_SAMPLE_RATE;

/// Default peak limiter ceiling (`-0.45 dBFS`).
pub const PEAK_LIMITER_CEILING: f32 = 0.95;
/// Default peak limiter hold time in milliseconds (960 samples at 48 kHz).
pub const PEAK_LIMITER_HOLD_MS: f32 = 20.0;
/// Default peak limiter release time in milliseconds (3840 samples at 48 kHz).
pub const PEAK_LIMITER_RELEASE_MS: f32 = 80.0;

/// Smooth gate envelope attack duration in milliseconds (288 samples at 48 kHz).
pub const GATE_ATTACK_MS: f32 = 6.0;
/// Smooth gate envelope VAD/PTT release duration in milliseconds (1680 samples at 48 kHz).
pub const GATE_VAD_RELEASE_MS: f32 = 35.0;
/// Smooth gate envelope mute release duration in milliseconds (480 samples at 48 kHz).
pub const GATE_MUTE_RELEASE_MS: f32 = 10.0;

const SOFT_CLIP_KNEE: f32 = 0.85;

#[inline]
fn sanitize_f32(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Smooth soft-clipper for normalized float audio samples.
///
/// Linear below `SOFT_CLIP_KNEE` (0.85) and smoothly saturates toward `±1.0` above the knee,
/// preventing harsh digital clipping when per-peer gain exceeds `1.0` or multiple peers mix.
#[must_use]
pub fn soft_clip(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= SOFT_CLIP_KNEE {
        return sample;
    }
    let headroom = 1.0 - SOFT_CLIP_KNEE;
    let excess = (abs - SOFT_CLIP_KNEE) / headroom;
    let shaped = SOFT_CLIP_KNEE + headroom * excess.tanh();
    sample.signum() * shaped.min(1.0)
}

/// Zero-latency peak limiter with hold and smooth exponential release.
///
/// Transparent (`gain == 1.0`) for signals at or below `ceiling` (`0.95`).
#[derive(Clone, Debug)]
pub struct PeakLimiter {
    ceiling: f32,
    hold_samples: usize,
    release_coeff: f32,
    gain: f32,
    hold_remaining: usize,
}

impl Default for PeakLimiter {
    fn default() -> Self {
        Self::new(TARGET_SAMPLE_RATE)
    }
}

impl PeakLimiter {
    /// Creates a peak limiter configured for `sample_rate` Hz (0 Hz falls back to 48 kHz).
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        let sr = if sample_rate == 0 {
            f32::from(TARGET_SAMPLE_RATE as u16)
        } else {
            sample_rate as f32
        };
        let hold_samples = ((sr * PEAK_LIMITER_HOLD_MS) / 1000.0).round().max(1.0) as usize;
        let release_samples = ((sr * PEAK_LIMITER_RELEASE_MS) / 1000.0).max(1.0);
        // Reach ~99.9% recovery toward 1.0 over `PEAK_LIMITER_RELEASE_MS` (ln(1000) ≈ 6.9078).
        let release_coeff = (-6.907_755_f32 / release_samples).exp();
        Self {
            ceiling: PEAK_LIMITER_CEILING,
            hold_samples,
            release_coeff,
            gain: 1.0,
            hold_remaining: 0,
        }
    }

    /// Resets gain reduction and hold timer to unity.
    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.hold_remaining = 0;
    }

    /// Current linear gain multiplier in `(0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// Processes a single sample with zero lookahead latency.
    #[inline]
    pub fn process_sample(&mut self, raw: f32) -> f32 {
        let x = sanitize_f32(raw);
        let abs_x = x.abs();
        if abs_x * self.gain > self.ceiling {
            self.gain = (self.ceiling / abs_x).min(self.gain);
            self.hold_remaining = self.hold_samples;
        } else if self.gain < 1.0 {
            if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.gain = 1.0 - (1.0 - self.gain) * self.release_coeff;
                if 1.0 - self.gain < 1e-4 {
                    self.gain = 1.0;
                }
            }
        }
        x * self.gain
    }

    /// Processes a slice of samples in-place.
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            *sample = self.process_sample(*sample);
        }
    }
}

/// Target state for [`SmoothGateEnvelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateEnvelopeTarget {
    /// Ramp open to `1.0` over 6 ms.
    Open,
    /// Ramp closed to exact `0.0` over 35 ms (VAD / PTT release).
    VadClose,
    /// Ramp closed to exact `0.0` over 10 ms (explicit mute).
    MuteClose,
}

/// Per-sample smooth gain envelope for click-free VAD/PTT/mute transitions.
///
/// Starts at `0.0` and snaps to exact `0.0` after closing so Opus DTX detects silence cleanly.
#[derive(Clone, Debug)]
pub struct SmoothGateEnvelope {
    attack_step: f64,
    vad_release_step: f64,
    mute_release_step: f64,
    gain: f64,
    target: GateEnvelopeTarget,
}

impl Default for SmoothGateEnvelope {
    fn default() -> Self {
        Self::new(TARGET_SAMPLE_RATE)
    }
}

impl SmoothGateEnvelope {
    /// Creates a new envelope starting at `0.0` for `sample_rate` Hz (0 Hz falls back to 48 kHz).
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        let sr = if sample_rate == 0 {
            f64::from(TARGET_SAMPLE_RATE)
        } else {
            f64::from(sample_rate)
        };
        let attack_samples = ((sr * f64::from(GATE_ATTACK_MS)) / 1000.0).round().max(1.0);
        let vad_release_samples = ((sr * f64::from(GATE_VAD_RELEASE_MS)) / 1000.0)
            .round()
            .max(1.0);
        let mute_release_samples = ((sr * f64::from(GATE_MUTE_RELEASE_MS)) / 1000.0)
            .round()
            .max(1.0);
        Self {
            attack_step: 1.0 / attack_samples,
            vad_release_step: 1.0 / vad_release_samples,
            mute_release_step: 1.0 / mute_release_samples,
            gain: 0.0,
            target: GateEnvelopeTarget::VadClose,
        }
    }

    /// Resets envelope gain to exact `0.0` and target to closed.
    pub fn reset(&mut self) {
        self.gain = 0.0;
        self.target = GateEnvelopeTarget::VadClose;
    }

    /// Sets the desired target state (`Open`, `VadClose`, or `MuteClose`).
    #[inline]
    pub fn set_target(&mut self, target: GateEnvelopeTarget) {
        self.target = target;
    }

    /// Current envelope target.
    #[inline]
    #[must_use]
    pub fn target(&self) -> GateEnvelopeTarget {
        self.target
    }

    /// Current envelope gain in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.gain as f32
    }

    /// Returns `true` when the envelope has snapped to strict `0.0`.
    #[inline]
    #[must_use]
    pub fn is_silent(&self) -> bool {
        self.gain == 0.0
    }

    /// Advances the envelope by one sample and returns the resulting gain.
    #[inline]
    pub fn next_gain(&mut self) -> f32 {
        match self.target {
            GateEnvelopeTarget::Open => {
                self.gain = (self.gain + self.attack_step).min(1.0);
                if 1.0 - self.gain < 1e-9 {
                    self.gain = 1.0;
                }
            }
            GateEnvelopeTarget::VadClose => {
                self.gain = (self.gain - self.vad_release_step).max(0.0);
                if self.gain < 1e-9 {
                    self.gain = 0.0;
                }
            }
            GateEnvelopeTarget::MuteClose => {
                self.gain = (self.gain - self.mute_release_step).max(0.0);
                if self.gain < 1e-9 {
                    self.gain = 0.0;
                }
            }
        }
        self.gain as f32
    }

    /// Sets `target` and applies the envelope in-place across `samples`.
    pub fn apply_in_place(&mut self, samples: &mut [f32], target: GateEnvelopeTarget) {
        self.set_target(target);
        for sample in samples.iter_mut() {
            let g = self.next_gain();
            *sample = if g == 0.0 {
                0.0
            } else {
                sanitize_f32(*sample) * g
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_linear_below_knee_and_bounded_above() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert!((soft_clip(0.5) - 0.5).abs() < 1e-6);
        assert!((soft_clip(-0.85) + 0.85).abs() < 1e-6);
        let c1 = soft_clip(1.2);
        let c2 = soft_clip(2.5);
        assert!(c1 > 0.85 && c1 < 1.0);
        assert!(c2 > c1 && c2 <= 1.0);
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
    }
}
