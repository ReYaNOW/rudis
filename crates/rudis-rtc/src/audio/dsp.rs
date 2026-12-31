//! Real-time audio DSP primitives: stateful 4-point Catmull-Rom resampler, zero-latency peak
//! limiter, smooth VAD/PTT/mute gate envelope, and playout clock-drift controller.

use super::TARGET_SAMPLE_RATE;

/// Minimum supported `rate_adjust` multiplier for [`StatefulMonoResampler`].
pub const MIN_RATE_ADJUST: f64 = 0.5;
/// Maximum supported `rate_adjust` multiplier for [`StatefulMonoResampler`].
pub const MAX_RATE_ADJUST: f64 = 2.0;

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

/// Playout drift controller EMA time constant in milliseconds (~0.5 s).
pub const DRIFT_EMA_TAU_MS: f64 = 500.0;
/// Playout drift controller deadband in milliseconds (±5 ms).
pub const DRIFT_DEADBAND_MS: f64 = 5.0;
/// Playout drift controller maximum rate offset (±0.2%).
pub const DRIFT_MAX_RATE_OFFSET: f64 = 0.002;
/// Playout drift controller DTX/silence pause threshold in milliseconds (>200 ms resets EMA).
pub const DRIFT_PAUSE_RESET_MS: f64 = 200.0;
/// Excess error beyond the deadband (ms) at which maximum rate correction is reached.
const DRIFT_FULL_SCALE_EXCESS_MS: f64 = 10.0;

#[inline]
fn sanitize_f32(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    let a3 = y1;
    ((a0 * t + a1) * t + a2) * t + a3
}

/// Stateful streaming mono resampler using 4-point Catmull-Rom (Hermite) interpolation.
///
/// Preserves 4-sample history and fractional phase across calls with zero heap allocations on
/// the hot path. Uses an exact passthrough fast-path when `src_rate == dst_rate` and
/// `rate_adjust == 1.0`.
#[derive(Clone, Debug)]
pub struct StatefulMonoResampler {
    src_rate: u32,
    dst_rate: u32,
    rate_adjust: f64,
    history: [f32; 4],
    phase: f64,
}

impl StatefulMonoResampler {
    /// Creates a new stateful mono resampler between `src_rate` and `dst_rate` (Hz).
    ///
    /// If either rate is `0`, `process` / `process_to_slice` safely produce zero samples.
    #[must_use]
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate,
            dst_rate,
            rate_adjust: 1.0,
            history: [0.0; 4],
            phase: 0.0,
        }
    }

    /// Updates the fine clock-drift multiplier (e.g. `0.998..=1.002`).
    ///
    /// Values > 1.0 consume input faster (produce slightly fewer output samples).
    /// Non-finite inputs are ignored.
    pub fn set_rate_adjust(&mut self, rate_adjust: f64) {
        if rate_adjust.is_finite() {
            self.rate_adjust = rate_adjust.clamp(MIN_RATE_ADJUST, MAX_RATE_ADJUST);
        }
    }

    /// Current fine clock-drift multiplier.
    #[inline]
    #[must_use]
    pub fn rate_adjust(&self) -> f64 {
        self.rate_adjust
    }

    /// Resets sample history and fractional phase to zero.
    pub fn reset(&mut self) {
        self.history = [0.0; 4];
        self.phase = 0.0;
    }

    #[inline]
    fn is_valid(&self) -> bool {
        self.src_rate > 0 && self.dst_rate > 0
    }

    #[inline]
    fn is_unity_rate(&self) -> bool {
        self.src_rate == self.dst_rate && (self.rate_adjust - 1.0).abs() < 1e-7
    }

    #[inline]
    fn is_unity_zero_phase_fast_path(&self) -> bool {
        self.is_unity_rate() && self.phase == 0.0
    }

    #[inline]
    fn step(&self) -> f64 {
        (f64::from(self.src_rate) / f64::from(self.dst_rate)) * self.rate_adjust
    }

    /// Upper bound on output samples produced for `input_len` input samples.
    #[must_use]
    pub fn max_output_len(&self, input_len: usize) -> usize {
        if !self.is_valid() || input_len == 0 {
            return 0;
        }
        if self.is_unity_rate() {
            return input_len;
        }
        let ratio = f64::from(self.dst_rate) / (f64::from(self.src_rate) * self.rate_adjust);
        ((input_len as f64) * ratio).ceil() as usize + 2
    }

    /// Resamples `input` and appends the resulting samples into `output`.
    ///
    /// Callers can reuse `output` with `.clear()` to avoid per-call allocations.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if !self.is_valid() || input.is_empty() {
            return;
        }
        // At unity rate and zero phase, `catmull_rom(h0, h1, h2, h3, 0.0) == h1`, preserving
        // the exact 2-sample pipeline delay and history for click-free `1.0 <-> 0.998` transitions.
        if self.is_unity_zero_phase_fast_path() {
            output.reserve(input.len());
            for &raw in input {
                let s = sanitize_f32(raw);
                self.history[0] = self.history[1];
                self.history[1] = self.history[2];
                self.history[2] = self.history[3];
                self.history[3] = s;
                output.push(self.history[1]);
            }
            return;
        }

        let step = self.step();
        output.reserve(self.max_output_len(input.len()));
        for &raw in input {
            let s = sanitize_f32(raw);
            self.history[0] = self.history[1];
            self.history[1] = self.history[2];
            self.history[2] = self.history[3];
            self.history[3] = s;

            while self.phase < 1.0 {
                let y = catmull_rom(
                    self.history[0],
                    self.history[1],
                    self.history[2],
                    self.history[3],
                    self.phase as f32,
                );
                output.push(y);
                self.phase += step;
            }
            self.phase -= 1.0;
        }
    }

    /// Resamples `input` into a caller-provided slice without allocating.
    ///
    /// Returns the number of samples written to `output`. If `output` fills before `input`
    /// is exhausted, remaining output samples for that call are truncated.
    pub fn process_to_slice(&mut self, input: &[f32], output: &mut [f32]) -> usize {
        if !self.is_valid() || input.is_empty() || output.is_empty() {
            return 0;
        }
        let mut written = 0_usize;
        if self.is_unity_zero_phase_fast_path() {
            let n = input.len().min(output.len());
            for (&raw, dst) in input[..n].iter().zip(output[..n].iter_mut()) {
                let s = sanitize_f32(raw);
                self.history[0] = self.history[1];
                self.history[1] = self.history[2];
                self.history[2] = self.history[3];
                self.history[3] = s;
                *dst = self.history[1];
                written += 1;
            }
            return written;
        }

        let step = self.step();
        for &raw in input {
            let s = sanitize_f32(raw);
            self.history[0] = self.history[1];
            self.history[1] = self.history[2];
            self.history[2] = self.history[3];
            self.history[3] = s;

            while self.phase < 1.0 {
                if written < output.len() {
                    output[written] = catmull_rom(
                        self.history[0],
                        self.history[1],
                        self.history[2],
                        self.history[3],
                        self.phase as f32,
                    );
                    written += 1;
                }
                self.phase += step;
            }
            self.phase -= 1.0;
        }
        written
    }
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

/// Playout buffer clock-drift controller producing a bounded resampler `rate_adjust`.
///
/// Tracks an exponential moving average (`τ = 500 ms`) of observed buffer fill (ms), applies
/// a `±5 ms` deadband, clamps output to `[0.998, 1.002]`, and resets the EMA after pauses
/// longer than `200 ms` (e.g. Opus DTX / silence gaps).
#[derive(Clone, Debug)]
pub struct PlayoutDriftController {
    target_fill_ms: f64,
    ema_fill_ms: Option<f64>,
    rate_adjust: f64,
}

impl PlayoutDriftController {
    /// Creates a drift controller targeting `target_fill_ms` milliseconds of queued audio.
    #[must_use]
    pub fn new(target_fill_ms: f64) -> Self {
        let target = if target_fill_ms.is_finite() && target_fill_ms >= 0.0 {
            target_fill_ms
        } else {
            20.0
        };
        Self {
            target_fill_ms: target,
            ema_fill_ms: None,
            rate_adjust: 1.0,
        }
    }

    /// Updates the target queue fill level in milliseconds.
    pub fn set_target_fill_ms(&mut self, target_fill_ms: f64) {
        if target_fill_ms.is_finite() && target_fill_ms >= 0.0 {
            self.target_fill_ms = target_fill_ms;
        }
    }

    /// Resets the EMA filter and returns `rate_adjust` to `1.0`.
    pub fn reset(&mut self) {
        self.ema_fill_ms = None;
        self.rate_adjust = 1.0;
    }

    /// Current EMA-filtered buffer fill in milliseconds, if initialized.
    #[inline]
    #[must_use]
    pub fn ema_fill_ms(&self) -> Option<f64> {
        self.ema_fill_ms
    }

    /// Most recently computed `rate_adjust` in `[0.998, 1.002]`.
    #[inline]
    #[must_use]
    pub fn current_rate_adjust(&self) -> f64 {
        self.rate_adjust
    }

    /// Feeds a new buffer-fill observation (ms) taken `dt_ms` after the previous call.
    ///
    /// Returns the updated `rate_adjust` in `[0.998, 1.002]`.
    pub fn update(&mut self, observed_fill_ms: f64, dt_ms: f64) -> f64 {
        if !observed_fill_ms.is_finite()
            || observed_fill_ms < 0.0
            || !dt_ms.is_finite()
            || dt_ms < 0.0
        {
            return self.rate_adjust;
        }

        if dt_ms > DRIFT_PAUSE_RESET_MS {
            self.ema_fill_ms = Some(observed_fill_ms);
            self.rate_adjust = 1.0;
            return self.rate_adjust;
        }

        let ema = match self.ema_fill_ms {
            None => observed_fill_ms,
            Some(prev) => {
                let alpha = 1.0 - (-dt_ms / DRIFT_EMA_TAU_MS).exp();
                prev + alpha * (observed_fill_ms - prev)
            }
        };
        self.ema_fill_ms = Some(ema);

        let err_ms = ema - self.target_fill_ms;
        if err_ms.abs() <= DRIFT_DEADBAND_MS {
            self.rate_adjust = 1.0;
        } else {
            let excess = err_ms.signum() * (err_ms.abs() - DRIFT_DEADBAND_MS);
            let offset = (excess / DRIFT_FULL_SCALE_EXCESS_MS * DRIFT_MAX_RATE_OFFSET)
                .clamp(-DRIFT_MAX_RATE_OFFSET, DRIFT_MAX_RATE_OFFSET);
            self.rate_adjust = 1.0 + offset;
        }
        self.rate_adjust
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    #[test]
    fn resampler_44100_to_48000_phase_continuity_and_no_count_drift() {
        let freq_hz = 440.0_f32;
        let src_rate = 44_100_u32;
        let dst_rate = 48_000_u32;
        let input: Vec<f32> = (0..src_rate as usize)
            .map(|i| (TAU * freq_hz * (i as f32) / (src_rate as f32)).sin() * 0.5)
            .collect();

        // Single-shot vs 441-sample chunked processing must match bit-for-bit.
        let mut single = StatefulMonoResampler::new(src_rate, dst_rate);
        let mut out_single = Vec::new();
        single.process(&input, &mut out_single);

        let mut chunked = StatefulMonoResampler::new(src_rate, dst_rate);
        let mut out_chunked = Vec::new();
        for chunk in input.chunks(441) {
            chunked.process(chunk, &mut out_chunked);
        }

        assert_eq!(out_single.len(), out_chunked.len());
        assert!(
            (out_single.len() as isize - dst_rate as isize).abs() <= 1,
            "expected ~48000 samples, got {}",
            out_single.len()
        );
        for (i, (&a, &b)) in out_single.iter().zip(out_chunked.iter()).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "chunk mismatch at {i}");
        }

        // Check no step discontinuities across chunk boundaries (after initial 4-sample startup).
        let max_expected_step = TAU * freq_hz / (dst_rate as f32) * 0.5 * 1.15;
        for w in out_chunked[8..].windows(2) {
            let diff = (w[1] - w[0]).abs();
            assert!(
                diff <= max_expected_step,
                "phase discontinuity detected: diff={diff} > {max_expected_step}"
            );
        }

        // Reverse direction: 48 kHz -> 44.1 kHz count accuracy.
        let mut down = StatefulMonoResampler::new(dst_rate, src_rate);
        let mut out_down = Vec::new();
        down.process(&out_single, &mut out_down);
        assert!(
            (out_down.len() as isize - src_rate as isize).abs() <= 2,
            "expected ~44100 samples, got {}",
            out_down.len()
        );
    }

    #[test]
    fn resampler_48k_drift_nudge_and_unity_fast_path() {
        let input = vec![0.25_f32; 48_000];

        let mut unity = StatefulMonoResampler::new(48_000, 48_000);
        let mut out = Vec::new();
        unity.process(&input, &mut out);
        assert_eq!(out.len(), 48_000);
        assert!(out[2..].iter().all(|&x| (x - 0.25).abs() < 1e-6));

        let mut fast = StatefulMonoResampler::new(48_000, 48_000);
        fast.set_rate_adjust(1.002);
        out.clear();
        fast.process(&input, &mut out);
        let expected_fast = (48_000.0_f64 / 1.002).round() as isize;
        assert!(
            (out.len() as isize - expected_fast).abs() <= 2,
            "rate_adjust=1.002 produced {}, expected ~{expected_fast}",
            out.len()
        );

        let mut slow = StatefulMonoResampler::new(48_000, 48_000);
        slow.set_rate_adjust(0.998);
        out.clear();
        slow.process(&input, &mut out);
        let expected_slow = (48_000.0_f64 / 0.998).round() as isize;
        assert!(
            (out.len() as isize - expected_slow).abs() <= 2,
            "rate_adjust=0.998 produced {}, expected ~{expected_slow}",
            out.len()
        );
    }

    #[test]
    fn resampler_rate_adjust_transitions_are_continuous() {
        let freq_hz = 440.0_f32;
        let sr = 48_000_u32;
        let frame_len = 480_usize;
        let rates = [1.0, 0.998, 1.0, 1.002, 1.0, 0.998];
        let total = frame_len * rates.len();
        let input: Vec<f32> = (0..total)
            .map(|i| (TAU * freq_hz * (i as f32) / (sr as f32)).sin() * 0.5)
            .collect();

        let mut resampler = StatefulMonoResampler::new(sr, sr);
        let mut out = Vec::with_capacity(total + 32);
        for (idx, &rate) in rates.iter().enumerate() {
            resampler.set_rate_adjust(rate);
            let chunk = &input[idx * frame_len..(idx + 1) * frame_len];
            resampler.process(chunk, &mut out);
        }

        // Max per-sample slope of a 440 Hz, 0.5-amp sine at 48 kHz * 1.002 is ~0.02885.
        // Any 2-sample jump or stale-history reset produces a ~0.06+ discontinuity.
        let max_expected_step = TAU * freq_hz / (sr as f32) * 0.5 * 1.002 * 1.15;
        for (i, w) in out[8..].windows(2).enumerate() {
            let diff = (w[1] - w[0]).abs();
            assert!(
                diff <= max_expected_step,
                "discontinuity across rate_adjust transition at sample {}: diff={diff} > {max_expected_step}",
                i + 8
            );
        }

        // Verify `process_to_slice` matches `process` across the same transitions.
        let mut slice_resampler = StatefulMonoResampler::new(sr, sr);
        let mut slice_out = Vec::with_capacity(total + 32);
        let mut scratch = vec![0.0_f32; frame_len + 16];
        for (idx, &rate) in rates.iter().enumerate() {
            slice_resampler.set_rate_adjust(rate);
            let chunk = &input[idx * frame_len..(idx + 1) * frame_len];
            let n = slice_resampler.process_to_slice(chunk, &mut scratch);
            slice_out.extend_from_slice(&scratch[..n]);
        }
        assert_eq!(out.len(), slice_out.len());
        for (i, (&a, &b)) in out.iter().zip(slice_out.iter()).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "process_to_slice mismatch at {i}");
        }
    }

    #[test]
    fn peak_limiter_transparent_below_ceiling_and_limits_overload() {
        let mut limiter = PeakLimiter::new(48_000);

        // Signals <= 0.95 pass through bit-identically.
        let clean = [0.0_f32, 0.25, -0.5, 0.95, -0.95, 0.1];
        for &s in &clean {
            assert_eq!(limiter.process_sample(s), s);
            assert_eq!(limiter.current_gain(), 1.0);
        }

        // Multi-peer overload (e.g. 2 peers summing to 1.8) is clamped <= 0.955 without hard wrap.
        let mut overloaded = vec![0.0_f32; 4800];
        for (i, slot) in overloaded.iter_mut().enumerate() {
            let s1 = (TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.9;
            let s2 = (TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.9;
            *slot = s1 + s2;
        }
        limiter.process_in_place(&mut overloaded);
        let max_abs = overloaded.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        assert!(
            max_abs <= 0.955,
            "peak limiter exceeded ceiling: max_abs={max_abs}"
        );
        assert!(limiter.current_gain() < 0.99);

        // After hold (20 ms = 960) + release (~80 ms = 3840) of silence, gain returns to 1.0.
        let mut silence = vec![0.0_f32; 960 + 5000];
        limiter.process_in_place(&mut silence);
        assert_eq!(limiter.current_gain(), 1.0);
    }

    #[test]
    fn smooth_gate_envelope_timings_and_exact_zero() {
        let mut env = SmoothGateEnvelope::new(48_000);
        assert_eq!(env.current_gain(), 0.0);
        assert!(env.is_silent());

        // Attack: 6 ms = 288 samples at 48 kHz.
        env.set_target(GateEnvelopeTarget::Open);
        for _ in 0..144 {
            let _ = env.next_gain();
        }
        assert!((env.current_gain() - 0.5).abs() < 0.01);
        for _ in 0..144 {
            let _ = env.next_gain();
        }
        assert_eq!(env.current_gain(), 1.0);

        // VAD/PTT release: 35 ms = 1680 samples -> strict 0.0.
        env.set_target(GateEnvelopeTarget::VadClose);
        for _ in 0..840 {
            let _ = env.next_gain();
        }
        assert!((env.current_gain() - 0.5).abs() < 0.01);
        for _ in 0..840 {
            let _ = env.next_gain();
        }
        assert_eq!(env.current_gain(), 0.0);
        assert!(env.is_silent());

        // Re-open, then mute release: 10 ms = 480 samples -> strict 0.0.
        env.set_target(GateEnvelopeTarget::Open);
        for _ in 0..288 {
            let _ = env.next_gain();
        }
        assert_eq!(env.current_gain(), 1.0);

        env.set_target(GateEnvelopeTarget::MuteClose);
        for _ in 0..240 {
            let _ = env.next_gain();
        }
        assert!((env.current_gain() - 0.5).abs() < 0.01);
        for _ in 0..240 {
            let _ = env.next_gain();
        }
        assert_eq!(env.current_gain(), 0.0);
        assert!(env.is_silent());
    }

    #[test]
    fn playout_drift_controller_deadband_clamp_and_dtx_reset() {
        let mut ctrl = PlayoutDriftController::new(20.0);

        // Within ±5 ms deadband -> exact 1.0.
        for _ in 0..30 {
            assert_eq!(ctrl.update(24.5, 10.0), 1.0);
        }
        for _ in 0..30 {
            assert_eq!(ctrl.update(15.5, 10.0), 1.0);
        }

        // Persistent high fill -> clamps at +0.2% (1.002).
        let mut rate = 1.0;
        for _ in 0..300 {
            rate = ctrl.update(60.0, 10.0);
        }
        assert!((rate - 1.002).abs() < 1e-9, "expected 1.002, got {rate}");

        // Pause > 200 ms (DTX gap) resets EMA and returns 1.0 immediately.
        let after_pause = ctrl.update(20.0, 250.0);
        assert_eq!(after_pause, 1.0);
        assert_eq!(ctrl.ema_fill_ms(), Some(20.0));

        // Persistent low fill -> clamps at -0.2% (0.998).
        for _ in 0..300 {
            rate = ctrl.update(0.0, 10.0);
        }
        assert!((rate - 0.998).abs() < 1e-9, "expected 0.998, got {rate}");
    }

    #[test]
    fn dsp_negative_inputs_are_safe() {
        // 0 Hz resampler & empty/NaN/Inf inputs never panic.
        let mut zero_sr = StatefulMonoResampler::new(0, 48_000);
        let mut out = Vec::new();
        zero_sr.process(&[1.0, f32::NAN, f32::INFINITY], &mut out);
        assert!(out.is_empty());

        let mut resampler = StatefulMonoResampler::new(44_100, 48_000);
        resampler.set_rate_adjust(f64::NAN);
        assert_eq!(resampler.rate_adjust(), 1.0);
        resampler.set_rate_adjust(f64::INFINITY);
        assert_eq!(resampler.rate_adjust(), 1.0);
        let mut slice_out = [0.0_f32; 8];
        assert_eq!(resampler.process_to_slice(&[], &mut slice_out), 0);
        let written =
            resampler.process_to_slice(&[f32::NAN, f32::NEG_INFINITY, 0.5], &mut slice_out);
        assert!(written > 0);
        assert!(slice_out[..written].iter().all(|x| x.is_finite()));

        // PeakLimiter with NaN/Inf.
        let mut limiter = PeakLimiter::new(0);
        let mut bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
        limiter.process_in_place(&mut bad);
        assert!(bad.iter().all(|x| x.is_finite()));
        assert_eq!(bad[3], 0.5);

        // SmoothGateEnvelope with 0 Hz and NaN.
        let mut env = SmoothGateEnvelope::new(0);
        let mut samples = [f32::NAN, 0.5];
        env.apply_in_place(&mut samples, GateEnvelopeTarget::Open);
        assert!(samples.iter().all(|x| x.is_finite()));

        // PlayoutDriftController with NaN/negative inputs.
        let mut ctrl = PlayoutDriftController::new(f64::NAN);
        assert_eq!(ctrl.update(f64::NAN, 10.0), 1.0);
        assert_eq!(ctrl.update(-5.0, 10.0), 1.0);
        assert_eq!(ctrl.update(20.0, f64::INFINITY), 1.0);
        assert_eq!(ctrl.update(20.0, -1.0), 1.0);
    }
}
