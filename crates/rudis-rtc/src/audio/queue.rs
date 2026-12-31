//! Bounded audio queues with channel-aligned soft-drop + crossfade, DTX-aware playout
//! underrun smoothing, Windows WASAPI `BufferSize` selection, and atomic pipeline metrics.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cfg(feature = "local-media")]
use cpal::{BufferSize, SupportedBufferSize};
use rudis_core::traits::CallPipelineTelemetry;

use super::{SpscRingF32, SpscRingI16, TARGET_SAMPLE_RATE, f32_to_i16};

/// Crossfade duration (ms) used to smooth soft-drop and underrun transitions.
pub const CROSSFADE_MS: usize = 4;
/// Crossfade length in frames at 48 kHz (4 ms = 192 frames).
pub const CROSSFADE_FRAMES_48K: usize = (TARGET_SAMPLE_RATE as usize * CROSSFADE_MS) / 1000;

const MAX_SMOOTHER_CHANNELS: usize = 8;
const F32_SILENCE_EPS: f32 = 1e-4;
const UNDERRUN_ACTIVE_HOLD_MS: usize = 200;

/// Atomic counters and millisecond gauges for audio/video pipeline telemetry.
///
/// Unmeasured millisecond gauges store `f32::NAN.to_bits()` so missing metrics are always
/// reported as `None` rather than a fake `0.0`.
#[derive(Debug)]
pub struct AudioIoMetrics {
    pub capture_overflow_events: AtomicU64,
    pub capture_dropped_samples: AtomicU64,
    pub mixer_overflow_events: AtomicU64,
    pub mixer_dropped_samples: AtomicU64,
    pub playout_overflow_events: AtomicU64,
    pub playout_dropped_samples: AtomicU64,
    pub playout_underrun_events: AtomicU64,
    pub audio_backend_errors: AtomicU64,
    pub actual_callback_ms_bits: AtomicU32,
    pub capture_queue_ms_bits: AtomicU32,
    pub playout_queue_ms_bits: AtomicU32,
    pub audio_capture_ms_bits: AtomicU32,
    pub audio_encode_ms_bits: AtomicU32,
    pub video_capture_ms_bits: AtomicU32,
    pub video_dropped_frames: AtomicU64,
}

impl Default for AudioIoMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioIoMetrics {
    /// Creates an empty [`AudioIoMetrics`] with all millisecond gauges unmeasured (`None`).
    #[must_use]
    pub fn new() -> Self {
        let nan_bits = f32::NAN.to_bits();
        Self {
            capture_overflow_events: AtomicU64::new(0),
            capture_dropped_samples: AtomicU64::new(0),
            mixer_overflow_events: AtomicU64::new(0),
            mixer_dropped_samples: AtomicU64::new(0),
            playout_overflow_events: AtomicU64::new(0),
            playout_dropped_samples: AtomicU64::new(0),
            playout_underrun_events: AtomicU64::new(0),
            audio_backend_errors: AtomicU64::new(0),
            actual_callback_ms_bits: AtomicU32::new(nan_bits),
            capture_queue_ms_bits: AtomicU32::new(nan_bits),
            playout_queue_ms_bits: AtomicU32::new(nan_bits),
            audio_capture_ms_bits: AtomicU32::new(nan_bits),
            audio_encode_ms_bits: AtomicU32::new(nan_bits),
            video_capture_ms_bits: AtomicU32::new(nan_bits),
            video_dropped_frames: AtomicU64::new(0),
        }
    }

    /// Resets all counters and millisecond gauges (e.g. on call teardown/reconnect).
    pub fn reset(&self) {
        let nan_bits = f32::NAN.to_bits();
        self.capture_overflow_events.store(0, Ordering::Relaxed);
        self.capture_dropped_samples.store(0, Ordering::Relaxed);
        self.mixer_overflow_events.store(0, Ordering::Relaxed);
        self.mixer_dropped_samples.store(0, Ordering::Relaxed);
        self.playout_overflow_events.store(0, Ordering::Relaxed);
        self.playout_dropped_samples.store(0, Ordering::Relaxed);
        self.playout_underrun_events.store(0, Ordering::Relaxed);
        self.audio_backend_errors.store(0, Ordering::Relaxed);
        self.actual_callback_ms_bits
            .store(nan_bits, Ordering::Relaxed);
        self.capture_queue_ms_bits
            .store(nan_bits, Ordering::Relaxed);
        self.playout_queue_ms_bits
            .store(nan_bits, Ordering::Relaxed);
        self.audio_capture_ms_bits
            .store(nan_bits, Ordering::Relaxed);
        self.audio_encode_ms_bits.store(nan_bits, Ordering::Relaxed);
        self.video_capture_ms_bits
            .store(nan_bits, Ordering::Relaxed);
        self.video_dropped_frames.store(0, Ordering::Relaxed);
    }

    /// Stores a finite non-negative millisecond value into an atomic gauge slot.
    #[inline]
    pub fn store_opt_ms(slot: &AtomicU32, ms: f32) {
        if ms.is_finite() && ms >= 0.0 {
            slot.store(ms.to_bits(), Ordering::Relaxed);
        }
    }

    /// Loads an optional finite non-negative millisecond value from an atomic gauge slot.
    #[inline]
    #[must_use]
    pub fn load_opt_ms(slot: &AtomicU32) -> Option<f32> {
        let val = f32::from_bits(slot.load(Ordering::Relaxed));
        (val.is_finite() && val >= 0.0).then_some(val)
    }

    /// Merges local audio/video measurements and cumulative counters into `telemetry`.
    pub fn apply_to_telemetry(&self, telemetry: &mut CallPipelineTelemetry) {
        if telemetry.audio_capture_ms.is_none() {
            telemetry.audio_capture_ms = Self::load_opt_ms(&self.audio_capture_ms_bits);
        }
        telemetry.audio_capture_queue_ms = Self::load_opt_ms(&self.capture_queue_ms_bits);
        if telemetry.audio_encode_ms.is_none() {
            telemetry.audio_encode_ms = Self::load_opt_ms(&self.audio_encode_ms_bits);
        }
        telemetry.audio_playout_queue_ms = Self::load_opt_ms(&self.playout_queue_ms_bits);
        telemetry.capture_overflow_events = self.capture_overflow_events.load(Ordering::Relaxed);
        telemetry.capture_dropped_samples = self.capture_dropped_samples.load(Ordering::Relaxed);
        telemetry.mixer_overflow_events = self.mixer_overflow_events.load(Ordering::Relaxed);
        telemetry.mixer_dropped_samples = self.mixer_dropped_samples.load(Ordering::Relaxed);
        telemetry.playout_overflow_events = self.playout_overflow_events.load(Ordering::Relaxed);
        telemetry.playout_dropped_samples = self.playout_dropped_samples.load(Ordering::Relaxed);
        telemetry.playout_underrun_events = self.playout_underrun_events.load(Ordering::Relaxed);
        telemetry.audio_backend_errors = self.audio_backend_errors.load(Ordering::Relaxed);
        telemetry.actual_callback_ms = Self::load_opt_ms(&self.actual_callback_ms_bits);
        telemetry.video_capture_ms = Self::load_opt_ms(&self.video_capture_ms_bits);
        telemetry.video_dropped_frames = telemetry
            .video_dropped_frames
            .saturating_add(self.video_dropped_frames.load(Ordering::Relaxed));
    }
}

/// Outcome of [`push_bounded_soft_drop`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoftDropResult {
    pub overflowed: bool,
    pub dropped_samples: usize,
}

/// Audio sample type supporting linear crossfade during queue soft-drops.
pub trait SoftDropSample: Copy {
    fn lerp(old: Self, new: Self, t: f32) -> Self;
}

impl SoftDropSample for f32 {
    #[inline]
    fn lerp(old: Self, new: Self, t: f32) -> Self {
        old + (new - old) * t
    }
}

impl SoftDropSample for i16 {
    #[inline]
    fn lerp(old: Self, new: Self, t: f32) -> Self {
        let a = f32::from(old);
        let b = f32::from(new);
        (a + (b - a) * t)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
    }
}

/// Compute crossfade length in frames (4 ms, minimum 1) for `sample_rate`.
#[must_use]
pub fn crossfade_frames_for_rate(sample_rate: u32) -> usize {
    let rate = usize::try_from(sample_rate).unwrap_or(TARGET_SAMPLE_RATE as usize);
    (rate.saturating_mul(CROSSFADE_MS) / 1000).max(1)
}

/// Push `samples` into a bounded `VecDeque`, dropping oldest items if capacity is exceeded.
pub fn push_bounded_drop_oldest<T: Copy>(queue: &mut VecDeque<T>, samples: &[T], max_len: usize) {
    if max_len == 0 {
        queue.clear();
        return;
    }
    if samples.len() >= max_len {
        queue.clear();
        queue.extend(samples[samples.len() - max_len..].iter().copied());
        return;
    }
    let overflow = (queue.len() + samples.len()).saturating_sub(max_len);
    if overflow > 0 {
        queue.drain(..overflow);
    }
    queue.extend(samples.iter().copied());
}

/// Push `incoming` samples into a channel-aligned bounded queue with soft-drop and crossfade.
///
/// When `queue.len() + incoming.len() > max_len`, trims the combined stream to the trailing
/// `target_len` samples (aligned to whole `channels`-sample frames), blending up to
/// `crossfade_frames` frames between the old front continuation and the new tail without
/// heap allocations.
pub fn push_bounded_soft_drop<T: SoftDropSample>(
    queue: &mut VecDeque<T>,
    incoming: &[T],
    channels: usize,
    target_len: usize,
    max_len: usize,
    crossfade_frames: usize,
) -> SoftDropResult {
    let ch = channels.max(1);
    let max_aligned = (max_len / ch) * ch;
    let target_aligned = (target_len.min(max_len) / ch) * ch;
    let total = queue.len().saturating_add(incoming.len());

    if max_aligned == 0 {
        queue.clear();
        return SoftDropResult {
            overflowed: total > 0,
            dropped_samples: total,
        };
    }

    if total <= max_aligned {
        queue.extend(incoming.iter().copied());
        return SoftDropResult::default();
    }

    let old_rem = queue.len() % ch;
    if old_rem != 0 {
        let new_len = queue.len() - old_rem;
        queue.truncate(new_len);
    }
    let aligned_in_len = (incoming.len() / ch) * ch;
    let incoming_aligned = &incoming[..aligned_in_len];
    let aligned_total = queue.len().saturating_add(incoming_aligned.len());
    let keep = target_aligned.min(aligned_total);
    let drop_count = aligned_total.saturating_sub(keep);

    if keep == 0 {
        queue.clear();
        return SoftDropResult {
            overflowed: true,
            dropped_samples: total,
        };
    }

    let old_len = queue.len();
    let xfade_frames = if drop_count == 0 {
        0
    } else {
        crossfade_frames.min(old_len / ch).min(keep / ch)
    };
    let xfade_samples = xfade_frames * ch;

    if drop_count >= old_len {
        let skip_in = drop_count - old_len;
        queue.truncate(xfade_samples);
        for f in 0..xfade_frames {
            let t = (f + 1) as f32 / (xfade_frames + 1) as f32;
            let frame_base = f * ch;
            for c in 0..ch {
                let idx = frame_base + c;
                if let (Some(old_slot), Some(&new_val)) =
                    (queue.get_mut(idx), incoming_aligned.get(skip_in + idx))
                {
                    *old_slot = T::lerp(*old_slot, new_val, t);
                }
            }
        }
        let tail_start = skip_in + xfade_samples;
        let tail_end = skip_in + keep;
        if tail_start < tail_end && tail_end <= incoming_aligned.len() {
            queue.extend(incoming_aligned[tail_start..tail_end].iter().copied());
        }
    } else {
        let rem_old = old_len - drop_count;
        let incoming_keep = keep.saturating_sub(rem_old);
        for f in 0..xfade_frames {
            let t = (f + 1) as f32 / (xfade_frames + 1) as f32;
            let frame_base = f * ch;
            for c in 0..ch {
                let idx = frame_base + c;
                let src_idx = drop_count + idx;
                let new_val = if src_idx < old_len {
                    queue.get(src_idx).copied()
                } else {
                    incoming_aligned.get(src_idx - old_len).copied()
                };
                if let (Some(old_slot), Some(new_val)) = (queue.get_mut(idx), new_val) {
                    *old_slot = T::lerp(*old_slot, new_val, t);
                }
            }
        }
        if xfade_samples <= rem_old {
            queue.drain(xfade_samples..drop_count + xfade_samples);
            if incoming_keep <= incoming_aligned.len() {
                queue.extend(incoming_aligned[..incoming_keep].iter().copied());
            }
        } else {
            queue.truncate(xfade_samples);
            let in_start = xfade_samples - rem_old;
            if in_start < incoming_keep && incoming_keep <= incoming_aligned.len() {
                queue.extend(incoming_aligned[in_start..incoming_keep].iter().copied());
            }
        }
    }

    SoftDropResult {
        overflowed: true,
        dropped_samples: total.saturating_sub(queue.len()),
    }
}

/// Compute buffer length in interleaved samples for `ms` milliseconds at `sample_rate` and
/// `channels`, clamped to a minimum of 10 ms (`((sample_rate * 10) / 1000).max(1) * channels`).
#[must_use]
pub fn playout_samples_for_ms(sample_rate: u32, channels: usize, ms: usize) -> usize {
    let ch = channels.max(1);
    let rate = usize::try_from(sample_rate).unwrap_or(TARGET_SAMPLE_RATE as usize);
    let min_frames = (rate.saturating_mul(10) / 1000).max(1);
    let frames = (rate.saturating_mul(ms) / 1000).max(min_frames);
    frames.saturating_mul(ch)
}

/// Select an explicit 10–20 ms `cpal::BufferSize` in frames (never multiplied by channels)
/// for `sample_rate` given the device's [`SupportedBufferSize`].
#[cfg(feature = "local-media")]
#[must_use]
pub fn select_cpal_buffer_size(sample_rate: u32, supported: &SupportedBufferSize) -> BufferSize {
    if sample_rate == 0 {
        return BufferSize::Default;
    }
    let min_10ms = (u64::from(sample_rate).saturating_mul(10))
        .div_ceil(1000)
        .max(1) as u32;
    let max_20ms = (u64::from(sample_rate).saturating_mul(20))
        .div_ceil(1000)
        .max(u64::from(min_10ms)) as u32;
    let desired = min_10ms;

    match supported {
        SupportedBufferSize::Range { min, max } => {
            if min > max {
                return BufferSize::Default;
            }
            let lo = (*min).max(min_10ms);
            let hi = (*max).min(max_20ms);
            if lo <= hi {
                BufferSize::Fixed(desired.clamp(lo, hi))
            } else {
                BufferSize::Default
            }
        }
        SupportedBufferSize::Unknown => BufferSize::Fixed(desired),
    }
}

/// Zero-allocation playout callback underrun smoother with DTX-aware underrun counting.
///
/// Applies a short linear fade-out to `0.0` when active playback starves and a short linear
/// fade-in when audio resumes. Only increments `underrun_counter` when recent non-silent audio
/// was playing (preventing false underruns during DTX silence or idle startup).
pub struct PlayoutUnderrunSmoother {
    channels: usize,
    fade_frames: usize,
    active_hold_frames: usize,
    last_frame: [f32; MAX_SMOOTHER_CHANNELS],
    active_signal_countdown: usize,
    in_underrun: bool,
    fade_out_pos: usize,
    fade_in_pos: usize,
    fade_in_active: bool,
}

impl PlayoutUnderrunSmoother {
    #[must_use]
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let rate = usize::try_from(sample_rate).unwrap_or(TARGET_SAMPLE_RATE as usize);
        let active_hold_frames = (rate.saturating_mul(UNDERRUN_ACTIVE_HOLD_MS) / 1000).max(1);
        Self {
            channels: channels.max(1),
            fade_frames: crossfade_frames_for_rate(sample_rate),
            active_hold_frames,
            last_frame: [0.0; MAX_SMOOTHER_CHANNELS],
            active_signal_countdown: 0,
            in_underrun: false,
            fade_out_pos: 0,
            fade_in_pos: 0,
            fade_in_active: false,
        }
    }

    /// Fill `out` (`f32` interleaved) from `queue`, smoothing underruns and counting active xruns.
    pub fn fill_f32(
        &mut self,
        queue: &mut VecDeque<f32>,
        out: &mut [f32],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = queue.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || queue.pop_front().unwrap_or(0.0),
            |f, c, s| {
                out[f * ch + c] = s;
            },
        );
        out[out_frames * ch..].fill(0.0);
    }

    /// Fill `out` (`i16` interleaved) from an `f32` `queue`, smoothing underruns.
    pub fn fill_i16_from_f32(
        &mut self,
        queue: &mut VecDeque<f32>,
        out: &mut [i16],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = queue.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || queue.pop_front().unwrap_or(0.0),
            |f, c, s| {
                out[f * ch + c] = f32_to_i16(s);
            },
        );
        out[out_frames * ch..].fill(0);
    }

    /// Fill `out` (`i16` interleaved) from an `i16` `queue`, smoothing underruns.
    pub fn fill_i16(
        &mut self,
        queue: &mut VecDeque<i16>,
        out: &mut [i16],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = queue.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || f32::from(queue.pop_front().unwrap_or(0)) / 32_768.0,
            |f, c, s| {
                out[f * ch + c] = f32_to_i16(s);
            },
        );
        out[out_frames * ch..].fill(0);
    }

    /// Fill `out` (`f32` interleaved) from a lock-free [`SpscRingF32`], smoothing underruns.
    pub fn fill_f32_spsc(
        &mut self,
        ring: &SpscRingF32,
        out: &mut [f32],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = ring.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || ring.pop_one().unwrap_or(0.0),
            |f, c, s| {
                out[f * ch + c] = s;
            },
        );
        out[out_frames * ch..].fill(0.0);
    }

    /// Fill `out` (`i16` interleaved) from a lock-free [`SpscRingF32`], smoothing underruns.
    pub fn fill_i16_from_f32_spsc(
        &mut self,
        ring: &SpscRingF32,
        out: &mut [i16],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = ring.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || ring.pop_one().unwrap_or(0.0),
            |f, c, s| {
                out[f * ch + c] = f32_to_i16(s);
            },
        );
        out[out_frames * ch..].fill(0);
    }

    /// Fill `out` (`i16` interleaved) from a lock-free [`SpscRingI16`], smoothing underruns.
    pub fn fill_i16_spsc(
        &mut self,
        ring: &SpscRingI16,
        out: &mut [i16],
        underrun_counter: Option<&AtomicU64>,
    ) {
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let avail_frames = ring.len() / ch;
        self.fill_with(
            avail_frames,
            out_frames,
            underrun_counter,
            || f32::from(ring.pop_one().unwrap_or(0)) / 32_768.0,
            |f, c, s| {
                out[f * ch + c] = f32_to_i16(s);
            },
        );
        out[out_frames * ch..].fill(0);
    }

    fn fill_with(
        &mut self,
        avail_frames: usize,
        out_frames: usize,
        underrun_counter: Option<&AtomicU64>,
        mut pop_sample: impl FnMut() -> f32,
        mut write_sample: impl FnMut(usize, usize, f32),
    ) {
        let ch = self.channels;
        let mut remaining_frames = avail_frames;

        for f in 0..out_frames {
            if remaining_frames > 0 {
                remaining_frames -= 1;
                if self.in_underrun {
                    self.in_underrun = false;
                    self.fade_in_active = true;
                    self.fade_in_pos = 0;
                }
                let fade_in_gain = if self.fade_in_active {
                    let g = (self.fade_in_pos + 1) as f32 / (self.fade_frames + 1) as f32;
                    self.fade_in_pos += 1;
                    if self.fade_in_pos >= self.fade_frames {
                        self.fade_in_active = false;
                    }
                    g
                } else {
                    1.0
                };

                let mut frame_non_silent = false;
                for c in 0..ch {
                    let raw = pop_sample();
                    if raw.is_finite() && raw.abs() > F32_SILENCE_EPS {
                        frame_non_silent = true;
                    }
                    let shaped = if raw.is_finite() {
                        raw * fade_in_gain
                    } else {
                        0.0
                    };
                    if let Some(slot) = self.last_frame.get_mut(c) {
                        *slot = shaped;
                    }
                    write_sample(f, c, shaped);
                }
                if frame_non_silent {
                    self.active_signal_countdown = self.active_hold_frames;
                } else {
                    self.active_signal_countdown = self.active_signal_countdown.saturating_sub(1);
                }
            } else {
                if !self.in_underrun {
                    if self.active_signal_countdown > 0 {
                        if let Some(counter) = underrun_counter {
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                        self.in_underrun = true;
                        self.fade_out_pos = 0;
                        self.fade_in_active = false;
                    } else {
                        self.last_frame.fill(0.0);
                        for c in 0..ch {
                            write_sample(f, c, 0.0);
                        }
                        continue;
                    }
                }

                if self.fade_out_pos < self.fade_frames {
                    let gain =
                        1.0 - ((self.fade_out_pos + 1) as f32 / (self.fade_frames + 1) as f32);
                    self.fade_out_pos += 1;
                    for c in 0..ch {
                        let s = self.last_frame.get(c).map_or(0.0, |&last| last * gain);
                        write_sample(f, c, s);
                    }
                    if self.fade_out_pos >= self.fade_frames {
                        self.last_frame.fill(0.0);
                        self.active_signal_countdown = 0;
                    }
                } else {
                    for c in 0..ch {
                        write_sample(f, c, 0.0);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{apply_ramped_gain_i16, validate_audio_gain};

    #[test]
    fn push_bounded_soft_drop_aligns_channels_trims_to_target_and_crossfades() {
        // Stereo f32 queue: 6 frames (12 samples), max = 8 frames (16), target = 4 frames (8), xfade = 2 frames.
        let mut q: VecDeque<f32> = VecDeque::from(vec![
            1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0,
        ]);
        // Push 4 more stereo frames (8 samples) of 0.0 -> total 20 > 16, keep last 8 (4 frames), drop 12.
        let incoming = vec![0.0_f32; 8];
        let res = push_bounded_soft_drop(&mut q, &incoming, 2, 8, 16, 2);
        assert!(res.overflowed);
        assert_eq!(res.dropped_samples, 12);
        assert_eq!(q.len(), 8);
        assert_eq!(q.len() % 2, 0, "must preserve stereo frame alignment");
        // First 2 frames are crossfaded between old (1.0, -1.0) and new (0.0, 0.0).
        // t0 = 1/3 -> (2/3, -2/3), t1 = 2/3 -> (1/3, -1/3), remaining frames are 0.0.
        assert!((q[0] - (2.0 / 3.0)).abs() < 1e-5, "q[0]={}", q[0]);
        assert!((q[1] + (2.0 / 3.0)).abs() < 1e-5, "q[1]={}", q[1]);
        assert!((q[2] - (1.0 / 3.0)).abs() < 1e-5, "q[2]={}", q[2]);
        assert!((q[3] + (1.0 / 3.0)).abs() < 1e-5, "q[3]={}", q[3]);
        assert_eq!(q[4], 0.0);
        assert_eq!(q[5], 0.0);
        assert_eq!(q[6], 0.0);
        assert_eq!(q[7], 0.0);
    }

    #[test]
    fn push_bounded_soft_drop_handles_i16_partial_old_keep_and_oversized_input() {
        // Case 1: drop_count < old_len (part of old queue remains + incoming appended).
        let mut q: VecDeque<i16> = VecDeque::from(vec![1000, 1000, 1000, 1000, 2000, 2000]);
        let incoming = [3000_i16, 3000, 3000, 3000];
        // total = 10 > max 8, target = 6 -> drop_count = 4 (< old_len 6), rem_old = 2 (2000, 2000).
        let res = push_bounded_soft_drop(&mut q, &incoming, 1, 6, 8, 2);
        assert!(res.overflowed);
        assert_eq!(res.dropped_samples, 4);
        assert_eq!(q.len(), 6);
        // Frame 0: lerp(1000, 2000, 1/3) = 1333; Frame 1: lerp(1000, 2000, 2/3) = 1667.
        assert_eq!(q[0], 1333);
        assert_eq!(q[1], 1667);
        assert_eq!(q[2], 3000);
        assert_eq!(q[5], 3000);

        // Case 2: oversized single incoming push exceeding max_len on empty queue.
        let mut empty_q: VecDeque<i16> = VecDeque::new();
        let big: Vec<i16> = (0..20).collect();
        let res2 = push_bounded_soft_drop(&mut empty_q, &big, 2, 6, 10, 2);
        assert!(res2.overflowed);
        assert_eq!(res2.dropped_samples, 14);
        assert_eq!(
            empty_q.iter().copied().collect::<Vec<_>>(),
            vec![14, 15, 16, 17, 18, 19]
        );

        // Case 3: under max_len does not overflow.
        let res3 = push_bounded_soft_drop(&mut empty_q, &[20, 21], 2, 6, 10, 2);
        assert!(!res3.overflowed);
        assert_eq!(res3.dropped_samples, 0);
        assert_eq!(empty_q.len(), 8);
    }

    #[test]
    fn playout_underrun_smoother_fades_and_ignores_dtx_silence() {
        let mut smoother = PlayoutUnderrunSmoother::new(1000, 1);
        let counter = AtomicU64::new(0);
        let mut q = VecDeque::<f32>::new();
        let mut out = vec![0.0_f32; 8];

        // 1. Idle startup (empty queue, no active signal) -> no underrun counted.
        smoother.fill_f32(&mut q, &mut out, Some(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert!(out.iter().all(|&s| s == 0.0));

        // 2. Active audio followed by mid-stream starvation -> counts 1 underrun and fades out.
        q.extend([0.8_f32, 0.8]);
        smoother.fill_f32(&mut q, &mut out, Some(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert!((out[0] - 0.8).abs() < 1e-5);
        assert!((out[1] - 0.8).abs() < 1e-5);
        // Fade-out over fade_frames (4 frames at 1000 Hz): strictly decreasing toward 0.0.
        assert!(out[2] < 0.8 && out[2] > out[3]);
        assert!(out[3] > out[4] && out[4] > out[5]);
        assert_eq!(out[6], 0.0);

        // 3. Audio resumes after underrun -> smooth fade-in starting below full amplitude.
        q.extend([0.8_f32; 8]);
        smoother.fill_f32(&mut q, &mut out, Some(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert!(out[0] > 0.0 && out[0] < out[1]);
        assert!(out[1] < out[2] && out[2] < out[3]);
        assert!((out[4] - 0.8).abs() < 1e-5);

        // 4. Long DTX silence (>200 ms = 200 frames at 1000 Hz) then empty queue -> NO underrun.
        q.extend(std::iter::repeat_n(0.0_f32, 220));
        let mut silence_out = vec![0.0_f32; 230];
        smoother.fill_f32(&mut q, &mut silence_out, Some(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn playout_underrun_smoother_spsc_fades_recovers_and_ignores_dtx() {
        // SpscRingF32 path: fade-out -> silence -> recovery fade-in -> DTX silence.
        let mut smoother_f32 = PlayoutUnderrunSmoother::new(1000, 1);
        let counter_f32 = AtomicU64::new(0);
        let ring_f32 = SpscRingF32::with_capacity(256);
        let mut out_f32 = vec![0.0_f32; 8];

        smoother_f32.fill_f32_spsc(&ring_f32, &mut out_f32, Some(&counter_f32));
        assert_eq!(counter_f32.load(Ordering::Relaxed), 0);
        assert!(out_f32.iter().all(|&s| s == 0.0));

        assert_eq!(ring_f32.push_slice(&[0.8_f32, 0.8]), 2);
        smoother_f32.fill_f32_spsc(&ring_f32, &mut out_f32, Some(&counter_f32));
        assert_eq!(counter_f32.load(Ordering::Relaxed), 1);
        assert!((out_f32[0] - 0.8).abs() < 1e-5);
        assert!((out_f32[1] - 0.8).abs() < 1e-5);
        assert!(out_f32[2] < 0.8 && out_f32[2] > out_f32[3]);
        assert!(out_f32[3] > out_f32[4] && out_f32[4] > out_f32[5]);
        assert_eq!(out_f32[6], 0.0);
        assert_eq!(out_f32[7], 0.0);

        assert_eq!(ring_f32.push_slice(&[0.8_f32; 8]), 8);
        smoother_f32.fill_f32_spsc(&ring_f32, &mut out_f32, Some(&counter_f32));
        assert_eq!(counter_f32.load(Ordering::Relaxed), 1);
        assert!(out_f32[0] > 0.0 && out_f32[0] < out_f32[1]);
        assert!(out_f32[1] < out_f32[2] && out_f32[2] < out_f32[3]);
        assert!((out_f32[4] - 0.8).abs() < 1e-5);

        let zeros_f32 = vec![0.0_f32; 220];
        assert_eq!(ring_f32.push_slice(&zeros_f32), 220);
        let mut silence_f32 = vec![0.0_f32; 230];
        smoother_f32.fill_f32_spsc(&ring_f32, &mut silence_f32, Some(&counter_f32));
        assert_eq!(counter_f32.load(Ordering::Relaxed), 1);

        // SpscRingI16 path: fade-out -> silence -> recovery fade-in.
        let mut smoother_i16 = PlayoutUnderrunSmoother::new(1000, 1);
        let counter_i16 = AtomicU64::new(0);
        let ring_i16 = SpscRingI16::with_capacity(64);
        let mut out_i16 = vec![0_i16; 8];

        assert_eq!(ring_i16.push_slice(&[20_000_i16, 20_000]), 2);
        smoother_i16.fill_i16_spsc(&ring_i16, &mut out_i16, Some(&counter_i16));
        assert_eq!(counter_i16.load(Ordering::Relaxed), 1);
        assert!(out_i16[0] > 19_900 && out_i16[1] > 19_900);
        assert!(out_i16[2] < out_i16[1] && out_i16[2] > out_i16[3]);
        assert!(out_i16[3] > out_i16[4] && out_i16[4] > out_i16[5]);
        assert_eq!(out_i16[6], 0);
        assert_eq!(out_i16[7], 0);

        assert_eq!(ring_i16.push_slice(&[20_000_i16; 8]), 8);
        smoother_i16.fill_i16_spsc(&ring_i16, &mut out_i16, Some(&counter_i16));
        assert_eq!(counter_i16.load(Ordering::Relaxed), 1);
        assert!(out_i16[0] > 0 && out_i16[0] < out_i16[1]);
        assert!(out_i16[1] < out_i16[2] && out_i16[2] < out_i16[3]);
        assert!(out_i16[4] > 19_900);
    }

    #[cfg(feature = "local-media")]
    #[test]
    fn select_cpal_buffer_size_handles_ranges_unknown_and_rates() {
        // 48 kHz: [480, 960]
        assert_eq!(
            select_cpal_buffer_size(
                48_000,
                &SupportedBufferSize::Range {
                    min: 128,
                    max: 2048
                }
            ),
            BufferSize::Fixed(480)
        );
        assert_eq!(
            select_cpal_buffer_size(48_000, &SupportedBufferSize::Range { min: 64, max: 256 }),
            BufferSize::Default
        );
        assert_eq!(
            select_cpal_buffer_size(
                48_000,
                &SupportedBufferSize::Range {
                    min: 1024,
                    max: 4096
                }
            ),
            BufferSize::Default
        );
        assert_eq!(
            select_cpal_buffer_size(
                48_000,
                &SupportedBufferSize::Range {
                    min: 600,
                    max: 2048
                }
            ),
            BufferSize::Fixed(600)
        );
        assert_eq!(
            select_cpal_buffer_size(48_000, &SupportedBufferSize::Range { min: 128, max: 700 }),
            BufferSize::Fixed(480)
        );
        assert_eq!(
            select_cpal_buffer_size(48_000, &SupportedBufferSize::Unknown),
            BufferSize::Fixed(480)
        );

        // 44.1 kHz: [441, 882]
        assert_eq!(
            select_cpal_buffer_size(44_100, &SupportedBufferSize::Unknown),
            BufferSize::Fixed(441)
        );
        assert_eq!(
            select_cpal_buffer_size(
                44_100,
                &SupportedBufferSize::Range {
                    min: 512,
                    max: 1024
                }
            ),
            BufferSize::Fixed(512)
        );

        // 8 kHz: [80, 160]
        assert_eq!(
            select_cpal_buffer_size(8_000, &SupportedBufferSize::Unknown),
            BufferSize::Fixed(80)
        );
        assert_eq!(
            select_cpal_buffer_size(8_000, &SupportedBufferSize::Range { min: 200, max: 512 }),
            BufferSize::Default
        );
    }

    #[test]
    fn playout_samples_for_ms_respects_rate_specific_10ms_minimum() {
        // 8 kHz: 10 ms minimum = 80 frames (not fixed 480).
        assert_eq!(playout_samples_for_ms(8_000, 1, 5), 80);
        assert_eq!(playout_samples_for_ms(8_000, 1, 10), 80);
        assert_eq!(playout_samples_for_ms(8_000, 2, 30), 480);
        assert_eq!(playout_samples_for_ms(8_000, 2, 5), 160);

        // 48 kHz: 10 ms minimum = 480 frames.
        assert_eq!(playout_samples_for_ms(48_000, 1, 5), 480);
        assert_eq!(playout_samples_for_ms(48_000, 1, 30), 1440);
        assert_eq!(playout_samples_for_ms(48_000, 2, 80), 7680);
    }

    #[test]
    fn ramped_gain_and_validation_enforce_bounds_and_smooth_transition() {
        assert!(validate_audio_gain(0.0, "input gain").is_ok());
        assert!(validate_audio_gain(1.0, "input gain").is_ok());
        assert!(validate_audio_gain(2.0, "input gain").is_ok());
        assert!(validate_audio_gain(-0.01, "input gain").is_err());
        assert!(validate_audio_gain(2.01, "input gain").is_err());
        assert!(validate_audio_gain(f32::NAN, "input gain").is_err());
        assert!(validate_audio_gain(f32::INFINITY, "input gain").is_err());

        let mut samples = vec![10_000_i16; 10];
        let mut current = 0.0_f32;
        apply_ramped_gain_i16(&mut samples, &mut current, 1.0);
        assert!((current - 1.0).abs() < 1e-6);
        // Strictly increasing linear ramp from ~1000 to ~10000.
        for pair in samples.windows(2) {
            assert!(pair[0] < pair[1], "expected monotonic ramp: {samples:?}");
        }
        assert!((i32::from(samples[9]) - 10_000).abs() <= 2);

        // 2.0x gain on high amplitude soft-clips cleanly without wrapping.
        let mut hot = vec![28_000_i16; 4];
        let mut cur_hot = 2.0_f32;
        apply_ramped_gain_i16(&mut hot, &mut cur_hot, 2.0);
        assert!(hot.iter().all(|&s| s > 28_000));
    }
}
