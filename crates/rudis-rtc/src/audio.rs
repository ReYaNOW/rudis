//! Dormant audio device enumeration, mic-test, VAD/PTT gate, per-peer gain with soft-clip,
//! and 48 kHz mono resampling/mixing via `cpal`.

pub mod denoise;
pub mod dsp;
mod queue;
pub mod spsc;
#[cfg(feature = "local-media")]
mod streams;

#[cfg(feature = "local-media")]
pub use self::streams::*;
pub use self::{denoise::*, dsp::*, queue::*, spsc::*};

#[cfg(feature = "local-media")]
use std::sync::Arc;
#[cfg(feature = "local-media")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(feature = "local-media")]
use std::thread::{self, JoinHandle};
#[cfg(feature = "local-media")]
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "local-media")]
use cpal::traits::{DeviceTrait, HostTrait};
#[cfg(feature = "local-media")]
use rudis_core::traits::{DeviceId, MediaEvent};
use rudis_core::traits::{MediaDevice, MediaEngineError, VoiceMode};
#[cfg(feature = "local-media")]
use tokio::sync::broadcast;

/// Canonical internal audio sample rate (48 kHz, matching Opus / WebRTC APM).
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Canonical internal channel count (mono).
pub const MONO_CHANNELS: u16 = 1;
/// Number of samples in a 10 ms mono frame at 48 kHz.
pub const FRAME_SAMPLES_10MS: usize = 480;
/// Hold time after voice drops below VAD threshold (ms).
pub const VAD_HOLD_MS: u64 = 250;
/// Hold time after Push-to-Talk key release (ms).
pub const PTT_HOLD_MS: u64 = 150;
/// Minimum allowed per-peer gain multiplier.
pub const MIN_PEER_GAIN: f32 = 0.0;
/// Maximum allowed per-peer gain multiplier.
pub const MAX_PEER_GAIN: f32 = 2.0;

const SILENCE_DB: f32 = -100.0;
const DEFAULT_VAD_THRESHOLD_DB: f32 = -42.0;
const MIN_VAD_THRESHOLD_DB: f32 = -96.0;
const MAX_VAD_THRESHOLD_DB: f32 = 0.0;
const SOFT_CLIP_KNEE: f32 = 0.85;
#[cfg(feature = "local-media")]
const MIC_TEST_LEVEL_INTERVAL: Duration = Duration::from_millis(45);

/// Choose between a primary backend's device list and a fallback backend.
///
/// Only `is_unavailable` errors trigger the fallback; an empty `Ok(Vec::new())` from a
/// responsive server is returned as-is without falling back to raw ALSA PCM devices.
pub fn select_device_list_with_fallback<E, F>(
    primary: Result<Vec<MediaDevice>, E>,
    is_unavailable: impl Fn(&E) -> bool,
    map_err: impl Fn(E) -> MediaEngineError,
    fallback: F,
) -> Result<Vec<MediaDevice>, MediaEngineError>
where
    F: FnOnce() -> Result<Vec<MediaDevice>, MediaEngineError>,
{
    match primary {
        Ok(devices) => Ok(devices),
        Err(err) if is_unavailable(&err) => fallback(),
        Err(err) => Err(map_err(err)),
    }
}

/// Choose between a primary backend's stream and a fallback backend.
///
/// Only `is_unavailable` errors trigger the fallback; device-not-found or daemon errors
/// are returned directly without silently falling back to another backend.
pub fn open_stream_with_fallback<S, E, F>(
    primary: Result<S, E>,
    is_unavailable: impl Fn(&E) -> bool,
    map_err: impl Fn(E) -> MediaEngineError,
    fallback: F,
) -> Result<S, MediaEngineError>
where
    F: FnOnce() -> Result<S, MediaEngineError>,
{
    match primary {
        Ok(stream) => Ok(stream),
        Err(err) if is_unavailable(&err) => fallback(),
        Err(err) => Err(map_err(err)),
    }
}

/// Enumerate audio input devices without initializing WebRTC or spawning a worker.
pub fn list_audio_inputs() -> Result<Vec<MediaDevice>, MediaEngineError> {
    #[cfg(target_os = "linux")]
    {
        select_device_list_with_fallback(
            crate::pulse_linux::list_inputs(),
            |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
            MediaEngineError::from,
            || {
                #[cfg(feature = "local-media")]
                {
                    list_audio_inputs_cpal()
                }
                #[cfg(not(feature = "local-media"))]
                {
                    Ok(Vec::new())
                }
            },
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(feature = "local-media")]
        {
            list_audio_inputs_cpal()
        }
        #[cfg(not(feature = "local-media"))]
        {
            Ok(Vec::new())
        }
    }
}

#[cfg(feature = "local-media")]
fn list_audio_inputs_cpal() -> Result<Vec<MediaDevice>, MediaEngineError> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let Ok(devices) = host.input_devices() else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    for (idx, device) in devices.enumerate() {
        let name = device
            .name()
            .unwrap_or_else(|_| format!("Input Device {}", idx + 1));
        let is_default = default_name.as_deref() == Some(name.as_str());
        result.push(MediaDevice {
            id: name.clone(),
            name,
            is_default,
        });
    }
    Ok(result)
}

/// Enumerate audio output devices without initializing WebRTC or spawning a worker.
pub fn list_audio_outputs() -> Result<Vec<MediaDevice>, MediaEngineError> {
    #[cfg(target_os = "linux")]
    {
        select_device_list_with_fallback(
            crate::pulse_linux::list_outputs(),
            |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
            MediaEngineError::from,
            || {
                #[cfg(feature = "local-media")]
                {
                    list_audio_outputs_cpal()
                }
                #[cfg(not(feature = "local-media"))]
                {
                    Ok(Vec::new())
                }
            },
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(feature = "local-media")]
        {
            list_audio_outputs_cpal()
        }
        #[cfg(not(feature = "local-media"))]
        {
            Ok(Vec::new())
        }
    }
}

#[cfg(feature = "local-media")]
fn list_audio_outputs_cpal() -> Result<Vec<MediaDevice>, MediaEngineError> {
    let host = cpal::default_host();
    let default_name = host
        .default_output_device()
        .and_then(|device| device.name().ok());
    let Ok(devices) = host.output_devices() else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    for (idx, device) in devices.enumerate() {
        let name = device
            .name()
            .unwrap_or_else(|_| format!("Output Device {}", idx + 1));
        let is_default = default_name.as_deref() == Some(name.as_str());
        result.push(MediaDevice {
            id: name.clone(),
            name,
            is_default,
        });
    }
    Ok(result)
}

/// Select an input `cpal::Device` by optional device ID (matching device name) or system default.
#[cfg(feature = "local-media")]
pub fn resolve_input_device(device_id: Option<&str>) -> Result<cpal::Device, MediaEngineError> {
    let host = cpal::default_host();
    if let Some(target) = device_id
        && let Ok(devices) = host.input_devices()
    {
        for device in devices {
            if device.name().ok().as_deref() == Some(target) {
                return Ok(device);
            }
        }
        return Err(MediaEngineError::DeviceNotFound(target.to_string()));
    }
    host.default_input_device()
        .ok_or_else(|| MediaEngineError::DeviceNotFound("default audio input".to_string()))
}

/// Select an output `cpal::Device` by optional device ID (matching device name) or system default.
#[cfg(feature = "local-media")]
pub fn resolve_output_device(device_id: Option<&str>) -> Result<cpal::Device, MediaEngineError> {
    let host = cpal::default_host();
    if let Some(target) = device_id
        && let Ok(devices) = host.output_devices()
    {
        for device in devices {
            if device.name().ok().as_deref() == Some(target) {
                return Ok(device);
            }
        }
        return Err(MediaEngineError::DeviceNotFound(target.to_string()));
    }
    host.default_output_device()
        .ok_or_else(|| MediaEngineError::DeviceNotFound("default audio output".to_string()))
}

/// Clamp per-peer volume gain into `0.0..=2.0` (NaN falls back to `1.0`).
#[must_use]
pub fn clamp_peer_gain(gain: f32) -> f32 {
    if !gain.is_finite() {
        return 1.0;
    }
    gain.clamp(MIN_PEER_GAIN, MAX_PEER_GAIN)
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

/// Validate an audio gain (`0.0..=2.0`, finite).
pub fn validate_audio_gain(gain: f32, name: &str) -> Result<f32, MediaEngineError> {
    if !gain.is_finite() || !(MIN_PEER_GAIN..=MAX_PEER_GAIN).contains(&gain) {
        return Err(MediaEngineError::InvalidArgument(format!(
            "{name} must be in 0.0..=2.0"
        )));
    }
    Ok(gain)
}

/// Apply a smooth linear gain ramp (`0.0..=2.0`) from `current_gain` to `target_gain` across
/// `samples` with soft-clipping, updating `current_gain` to the clamped target.
pub fn apply_ramped_gain_i16(samples: &mut [i16], current_gain: &mut f32, target_gain: f32) {
    let start = clamp_peer_gain(*current_gain);
    let target = clamp_peer_gain(target_gain);
    apply_ramped_gain_raw_i16(samples, start, target);
    *current_gain = target;
}

/// Apply a smooth linear combined gain ramp (`0.0..=4.0`, e.g. `input_gain * master_output_volume`)
/// across `samples` with soft-clipping, updating `current_gain` to the clamped target.
pub fn apply_ramped_combined_gain_i16(
    samples: &mut [i16],
    current_gain: &mut f32,
    target_gain: f32,
) {
    let max_combined = MAX_PEER_GAIN * MAX_PEER_GAIN;
    let start = if current_gain.is_finite() {
        current_gain.clamp(MIN_PEER_GAIN, max_combined)
    } else {
        1.0
    };
    let target = if target_gain.is_finite() {
        target_gain.clamp(MIN_PEER_GAIN, max_combined)
    } else {
        1.0
    };
    apply_ramped_gain_raw_i16(samples, start, target);
    *current_gain = target;
}

fn apply_ramped_gain_raw_i16(samples: &mut [i16], start: f32, target: f32) {
    if samples.is_empty() {
        return;
    }
    if start == 0.0 && target == 0.0 {
        samples.fill(0);
        return;
    }
    if (start - 1.0).abs() < 1e-6 && (target - 1.0).abs() < 1e-6 {
        return;
    }
    let denom = samples.len() as f32;
    for (idx, slot) in samples.iter_mut().enumerate() {
        let t = (idx + 1) as f32 / denom;
        let gain = start + (target - start) * t;
        let scaled = (f32::from(*slot) / 32_768.0) * gain;
        *slot = f32_to_i16(soft_clip(scaled));
    }
}

/// Apply clamped per-peer gain (`0.0..=2.0`) with soft-clipping to `i16` PCM samples.
pub fn apply_peer_gain_i16(input: &[i16], gain: f32, out: &mut Vec<i16>) {
    let clamped = clamp_peer_gain(gain);
    out.clear();
    out.reserve(input.len());
    for &sample in input {
        let normalized = (f32::from(sample) / 32_768.0) * clamped;
        let clipped = soft_clip(normalized);
        out.push(f32_to_i16(clipped));
    }
}

/// Mix multiple 48 kHz mono `i16` peer streams with individual `0.0..=2.0` gains and soft-clip.
pub fn mix_streams_48k(streams: &[(&[i16], f32)], out: &mut Vec<i16>) {
    out.clear();
    let max_len = streams.iter().map(|(s, _)| s.len()).max().unwrap_or(0);
    if max_len == 0 {
        return;
    }
    out.resize(max_len, 0);
    for (idx, dst) in out.iter_mut().enumerate() {
        let mut sum = 0.0_f32;
        for (samples, gain) in streams {
            if let Some(&s) = samples.get(idx) {
                sum += (f32::from(s) / 32_768.0) * clamp_peer_gain(*gain);
            }
        }
        *dst = f32_to_i16(soft_clip(sum));
    }
}

/// Fill `out` with a continuous sine wave at `freq_hz` and `sample_rate`, updating `phase`
/// without discontinuities between chunks and clamping into `i16`.
pub fn fill_synthetic_tone_pcm(
    phase: &mut f64,
    freq_hz: f64,
    sample_rate: u32,
    amplitude: f32,
    out: &mut [i16],
) {
    if sample_rate == 0 || !freq_hz.is_finite() || !amplitude.is_finite() || amplitude <= 0.0 {
        out.fill(0);
        return;
    }
    let amp = amplitude.clamp(0.0, 1.0);
    let step = std::f64::consts::TAU * freq_hz / f64::from(sample_rate);
    if !phase.is_finite() {
        *phase = 0.0;
    }
    for slot in out.iter_mut() {
        let sample = ((*phase).sin() as f32) * amp;
        *slot = f32_to_i16(sample);
        *phase = (*phase + step).rem_euclid(std::f64::consts::TAU);
    }
}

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

/// Output of a single [`VoiceGate`] evaluation step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceGateOutput {
    pub transmitting: bool,
    pub rms: f32,
    pub db: f32,
}

/// Sanitize a [`VoiceMode`] so VAD `threshold_db` is always finite and within
/// `[-96.0, 0.0]` dBFS (falling back to `-42.0` dBFS for `NaN`/`±Inf`).
pub(crate) fn sanitize_voice_mode(mode: VoiceMode) -> VoiceMode {
    match mode {
        VoiceMode::Vad { threshold_db } => {
            let sanitized = if threshold_db.is_finite() {
                threshold_db.clamp(MIN_VAD_THRESHOLD_DB, MAX_VAD_THRESHOLD_DB)
            } else {
                DEFAULT_VAD_THRESHOLD_DB
            };
            VoiceMode::Vad {
                threshold_db: sanitized,
            }
        }
        VoiceMode::PushToTalk { active } => VoiceMode::PushToTalk { active },
    }
}

/// Local voice activity detection (VAD) and Push-to-Talk (PTT) transmission gate.
///
/// - VAD: opens when RMS dBFS >= `threshold_db`, holds open for [`VAD_HOLD_MS`] (250 ms) after
///   dropping below threshold.
/// - PTT: opens while `active == true`, holds open for [`PTT_HOLD_MS`] (150 ms) after release.
#[derive(Clone, Debug)]
pub struct VoiceGate {
    mode: VoiceMode,
    origin: Instant,
    last_active_ms: Option<u64>,
    was_transmitting: bool,
    force_cut_pending: bool,
}

impl VoiceGate {
    #[must_use]
    pub fn new(mode: VoiceMode) -> Self {
        Self {
            mode: sanitize_voice_mode(mode),
            origin: Instant::now(),
            last_active_ms: None,
            was_transmitting: false,
            force_cut_pending: false,
        }
    }

    pub fn set_mode(&mut self, mode: VoiceMode) {
        let mode = sanitize_voice_mode(mode);
        if matches!(self.mode, VoiceMode::Vad { .. })
            && matches!(mode, VoiceMode::PushToTalk { .. })
        {
            self.last_active_ms = None;
        }
        if matches!(
            mode,
            VoiceMode::Vad { .. } | VoiceMode::PushToTalk { active: true }
        ) {
            self.force_cut_pending = false;
        }
        self.mode = mode;
    }

    #[must_use]
    pub fn mode(&self) -> VoiceMode {
        self.mode
    }

    /// Evaluate the gate at a monotonic millisecond timestamp (deterministic for tests).
    pub fn evaluate_at_ms(&mut self, samples: &[i16], now_ms: u64) -> VoiceGateOutput {
        let (rms, db) = compute_rms_and_db(samples);
        let transmitting = match self.mode {
            VoiceMode::Vad { threshold_db } => {
                if db >= threshold_db {
                    self.last_active_ms = Some(now_ms);
                    true
                } else {
                    self.last_active_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) < VAD_HOLD_MS)
                }
            }
            VoiceMode::PushToTalk { active } => {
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
    /// Strictly a no-op when the gate is in [`VoiceMode::Vad`].
    pub fn force_release(&mut self) {
        if let VoiceMode::PushToTalk { active } = &mut self.mode {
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

/// Downmix interleaved `f32` audio and linearly resample to 48 kHz mono `i16`.
pub fn resample_f32_to_mono_48k(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    out: &mut Vec<i16>,
) {
    out.clear();
    if input.is_empty() || src_rate == 0 || src_channels == 0 {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }
    if src_rate == TARGET_SAMPLE_RATE {
        out.reserve(src_frames);
        for frame in 0..src_frames {
            let sample = downmix_frame_f32(input, frame, src_channels);
            out.push(f32_to_i16(sample));
        }
        return;
    }

    let ratio = f64::from(src_rate) / f64::from(TARGET_SAMPLE_RATE);
    let dst_frames = ((src_frames as f64) / ratio).round().max(1.0) as usize;
    out.reserve(dst_frames);
    for dst_idx in 0..dst_frames {
        let src_pos = (dst_idx as f64) * ratio;
        let idx0 = (src_pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        let s0 = downmix_frame_f32(input, idx0, src_channels);
        let s1 = downmix_frame_f32(input, idx1, src_channels);
        let interp = s0 + (s1 - s0) * frac;
        out.push(f32_to_i16(interp));
    }
}

/// Resample mono 48 kHz `i16` audio into interleaved `f32` output frames.
pub fn resample_mono_48k_to_f32(
    input: &[i16],
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || dst_rate == 0 || dst_channels == 0 {
        return;
    }
    if dst_rate == TARGET_SAMPLE_RATE {
        out.reserve(input.len() * dst_channels);
        for &s in input {
            let val = f32::from(s) / 32_768.0;
            for _ in 0..dst_channels {
                out.push(val);
            }
        }
        return;
    }

    let ratio = f64::from(TARGET_SAMPLE_RATE) / f64::from(dst_rate);
    let dst_frames = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    out.reserve(dst_frames * dst_channels);
    for dst_idx in 0..dst_frames {
        let src_pos = (dst_idx as f64) * ratio;
        let idx0 = (src_pos.floor() as usize).min(input.len() - 1);
        let idx1 = (idx0 + 1).min(input.len() - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        let s0 = f32::from(input[idx0]) / 32_768.0;
        let s1 = f32::from(input[idx1]) / 32_768.0;
        let interp = s0 + (s1 - s0) * frac;
        for _ in 0..dst_channels {
            out.push(interp);
        }
    }
}

fn downmix_frame_f32(input: &[f32], frame_idx: usize, channels: usize) -> f32 {
    let base = frame_idx * channels;
    let mut sum = 0.0_f32;
    for ch in 0..channels {
        if let Some(&val) = input.get(base + ch) {
            sum += val;
        }
    }
    sum / (channels as f32)
}

#[inline]
pub(crate) fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32_767.0).round() as i16
    }
}

#[cfg(feature = "local-media")]
struct MicLevelThrottle {
    last_emit: Option<Instant>,
    peak_rms: f32,
    last_emitted_zero: bool,
}

#[cfg(feature = "local-media")]
impl MicLevelThrottle {
    fn new() -> Self {
        Self {
            last_emit: None,
            peak_rms: 0.0,
            last_emitted_zero: false,
        }
    }

    fn push_rms(&mut self, rms: f32, event_tx: &broadcast::Sender<MediaEvent>) {
        let now = Instant::now();
        self.peak_rms = self.peak_rms.max(rms);
        let due = self
            .last_emit
            .is_none_or(|prev| now.saturating_duration_since(prev) >= MIC_TEST_LEVEL_INTERVAL);
        if due {
            let is_zero = self.peak_rms <= 0.0;
            if !is_zero || !self.last_emitted_zero {
                let _ = event_tx.send(MediaEvent::LocalMicLevel(self.peak_rms));
                self.last_emitted_zero = is_zero;
            }
            self.last_emit = Some(now);
            self.peak_rms = 0.0;
        }
    }
}

/// Active microphone test session (meter-only or live headphone loopback) backed by
/// [`AudioInputStream`] and optional [`AudioOutputStream`].
#[cfg(feature = "local-media")]
pub struct MicTestSession {
    stop_flag: Arc<AtomicBool>,
    emit_zero_on_stop: Arc<AtomicBool>,
    wake: Arc<AudioWakeSignal>,
    join_handle: Option<JoinHandle<()>>,
}

#[cfg(feature = "local-media")]
impl MicTestSession {
    /// Start capturing microphone input on `device_id` and emitting throttled `LocalMicLevel`.
    pub fn start(
        device_id: Option<DeviceId>,
        event_tx: broadcast::Sender<MediaEvent>,
        input_gain: Arc<AtomicU32>,
        master_output_volume: Arc<AtomicU32>,
    ) -> Result<Self, MediaEngineError> {
        Self::start_with_options(
            device_id,
            None,
            false,
            event_tx,
            input_gain,
            master_output_volume,
        )
    }

    /// Start capturing microphone input with live headphone loopback to `output_device_id`.
    ///
    /// If `output_device_id` is unavailable, logs a warning and continues in meter-only mode.
    pub fn start_loopback(
        input_device_id: Option<DeviceId>,
        output_device_id: Option<DeviceId>,
        event_tx: broadcast::Sender<MediaEvent>,
        input_gain: Arc<AtomicU32>,
        master_output_volume: Arc<AtomicU32>,
    ) -> Result<Self, MediaEngineError> {
        Self::start_with_options(
            input_device_id,
            output_device_id,
            true,
            event_tx,
            input_gain,
            master_output_volume,
        )
    }

    /// Start a mic test session with explicit loopback flag and live gain atomics.
    pub fn start_with_options(
        input_device_id: Option<DeviceId>,
        output_device_id: Option<DeviceId>,
        loopback: bool,
        event_tx: broadcast::Sender<MediaEvent>,
        input_gain: Arc<AtomicU32>,
        master_output_volume: Arc<AtomicU32>,
    ) -> Result<Self, MediaEngineError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let emit_zero_on_stop = Arc::new(AtomicBool::new(true));
        let wake = Arc::new(AudioWakeSignal::new());
        let stop_for_thread = Arc::clone(&stop_flag);
        let emit_zero_for_thread = Arc::clone(&emit_zero_on_stop);
        let wake_for_thread = Arc::clone(&wake);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaEngineError>>(1);

        let handle = thread::Builder::new()
            .name("rudis-mic-test".to_string())
            .spawn(move || {
                let cfg = MicTestLoopConfig {
                    input_device_id: input_device_id.as_deref(),
                    output_device_id: output_device_id.as_deref(),
                    loopback,
                    stop_flag: &stop_for_thread,
                    emit_zero_on_stop: &emit_zero_for_thread,
                    wake: wake_for_thread,
                    event_tx,
                    input_gain,
                    master_output_volume,
                };
                run_mic_test_loop_inner(cfg, ready_tx);
            })
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to spawn mic test thread: {err}"))
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                emit_zero_on_stop,
                wake,
                join_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::Release);
                wake.notify_blocking();
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                wake.notify_blocking();
                Err(MediaEngineError::OperationFailed(
                    "timed out waiting for mic test stream READY".to_string(),
                ))
            }
        }
    }

    /// Stop the mic test and wait for capture/playout resources to exit cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.wake.notify_blocking();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }

    /// Stop the mic test during a live device replacement without emitting a stale
    /// `LocalMicLevel(0.0)` event.
    pub fn stop_without_zero_emit(&mut self) {
        self.emit_zero_on_stop.store(false, Ordering::Release);
        self.stop();
    }

    #[cfg(test)]
    pub(crate) fn dormant_for_test() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            emit_zero_on_stop: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(AudioWakeSignal::new()),
            join_handle: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_stopped_for_test(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }
}

#[cfg(feature = "local-media")]
impl Drop for MicTestSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(feature = "local-media")]
struct MicTestLoopConfig<'a> {
    input_device_id: Option<&'a str>,
    output_device_id: Option<&'a str>,
    loopback: bool,
    stop_flag: &'a AtomicBool,
    emit_zero_on_stop: &'a AtomicBool,
    wake: Arc<AudioWakeSignal>,
    event_tx: broadcast::Sender<MediaEvent>,
    input_gain: Arc<AtomicU32>,
    master_output_volume: Arc<AtomicU32>,
}

#[cfg(feature = "local-media")]
fn run_mic_test_loop_inner(
    cfg: MicTestLoopConfig<'_>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), MediaEngineError>>,
) {
    let max_pending = FRAME_SAMPLES_10MS * 4;

    let input_stream =
        match AudioInputStream::open_spsc(cfg.input_device_id, max_pending, Some(cfg.wake), None) {
            Ok(stream) => stream,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

    let mut output_stream = if cfg.loopback {
        match AudioOutputStream::open(cfg.output_device_id, None) {
            Ok(stream) => Some(stream),
            Err(err) => {
                tracing::warn!(
                    "mic test loopback output unavailable, continuing in meter-only mode: {err}"
                );
                None
            }
        }
    } else {
        None
    };

    let _ = ready_tx.send(Ok(()));

    let mut chunk = [0_i16; FRAME_SAMPLES_10MS];
    let mut loopback_buf = [0_i16; FRAME_SAMPLES_10MS];
    let mut cur_in_gain = clamp_peer_gain(f32::from_bits(cfg.input_gain.load(Ordering::Relaxed)));
    let mut cur_loopback_gain = cur_in_gain
        * clamp_peer_gain(f32::from_bits(
            cfg.master_output_volume.load(Ordering::Relaxed),
        ));
    let mut throttle = MicLevelThrottle::new();

    while !cfg.stop_flag.load(Ordering::Acquire) {
        if !input_stream.pop_frame(&mut chunk) {
            let _ = input_stream.wait_for_frame(Duration::from_millis(15));
            continue;
        }

        let in_gain = clamp_peer_gain(f32::from_bits(cfg.input_gain.load(Ordering::Relaxed)));
        let out_gain = clamp_peer_gain(f32::from_bits(
            cfg.master_output_volume.load(Ordering::Relaxed),
        ));

        if let Some(out) = output_stream.as_mut() {
            loopback_buf.copy_from_slice(&chunk);
            apply_ramped_combined_gain_i16(
                &mut loopback_buf,
                &mut cur_loopback_gain,
                in_gain * out_gain,
            );
            out.push_48k_mono(&loopback_buf);
        }

        apply_ramped_gain_i16(&mut chunk, &mut cur_in_gain, in_gain);
        let (rms, _) = compute_rms_and_db(&chunk);
        throttle.push_rms(rms, &cfg.event_tx);
    }

    drop(output_stream);
    drop(input_stream);
    if cfg.emit_zero_on_stop.load(Ordering::Acquire) {
        let _ = cfg.event_tx.send(MediaEvent::LocalMicLevel(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_gate_force_release_bypasses_150ms_hold() {
        let loud = vec![10_000_i16; FRAME_SAMPLES_10MS];
        let silence = vec![0_i16; FRAME_SAMPLES_10MS];

        // 1. Active PushToTalk: force_release clears last_active_ms and closes immediately.
        let mut ptt = VoiceGate::new(VoiceMode::PushToTalk { active: true });
        assert!(ptt.evaluate_at_ms(&silence, 100).transmitting);
        assert_eq!(ptt.last_active_ms, Some(100));

        ptt.force_release();
        assert_eq!(ptt.mode(), VoiceMode::PushToTalk { active: false });
        assert_eq!(ptt.last_active_ms, None);
        // 10 ms later (well within 150 ms PTT_HOLD_MS): must already be closed with force cut.
        assert!(!ptt.evaluate_at_ms(&silence, 110).transmitting);
        assert!(ptt.take_force_cut());
        assert!(!ptt.take_force_cut());

        // 2. PushToTalk already in the 150 ms hold tail: force_release cuts hold immediately.
        ptt.set_mode(VoiceMode::PushToTalk { active: true });
        assert!(ptt.evaluate_at_ms(&silence, 200).transmitting);
        ptt.set_mode(VoiceMode::PushToTalk { active: false });
        assert!(ptt.evaluate_at_ms(&silence, 250).transmitting);
        assert!(!ptt.take_force_cut());
        ptt.force_release();
        assert_eq!(ptt.last_active_ms, None);
        assert!(!ptt.evaluate_at_ms(&silence, 260).transmitting);
        assert!(ptt.take_force_cut());

        // 3. VAD mode: force_release is strictly a no-op and preserves VAD hold.
        let mut vad = VoiceGate::new(VoiceMode::Vad {
            threshold_db: -40.0,
        });
        assert!(vad.evaluate_at_ms(&loud, 100).transmitting);
        assert_eq!(vad.last_active_ms, Some(100));

        vad.force_release();
        assert_eq!(
            vad.mode(),
            VoiceMode::Vad {
                threshold_db: -40.0
            }
        );
        assert_eq!(vad.last_active_ms, Some(100));
        assert!(vad.evaluate_at_ms(&silence, 110).transmitting);
        assert!(!vad.take_force_cut());
    }

    #[test]
    fn voice_gate_sanitizes_non_finite_and_out_of_range_thresholds() {
        let silence = vec![0_i16; FRAME_SAMPLES_10MS];
        let loud = vec![10_000_i16; FRAME_SAMPLES_10MS];
        let full_scale = vec![i16::MIN; FRAME_SAMPLES_10MS];

        let cases: &[(f32, f32, &[i16])] = &[
            (f32::NAN, DEFAULT_VAD_THRESHOLD_DB, &loud),
            (f32::INFINITY, DEFAULT_VAD_THRESHOLD_DB, &loud),
            (f32::NEG_INFINITY, DEFAULT_VAD_THRESHOLD_DB, &loud),
            (-200.0, MIN_VAD_THRESHOLD_DB, &loud),
            (50.0, MAX_VAD_THRESHOLD_DB, &full_scale),
        ];

        for &(raw_db, expected_db, open_signal) in cases {
            let mut gate = VoiceGate::new(VoiceMode::Vad {
                threshold_db: raw_db,
            });
            assert_eq!(
                gate.mode(),
                VoiceMode::Vad {
                    threshold_db: expected_db,
                }
            );
            assert!(
                !gate.evaluate_at_ms(&silence, 0).transmitting,
                "silence must not open gate for raw threshold {raw_db}"
            );
            assert!(
                gate.evaluate_at_ms(open_signal, 10).transmitting,
                "loud signal must open gate for raw threshold {raw_db}"
            );
            assert!(
                !gate.evaluate_at_ms(&silence, 10 + VAD_HOLD_MS).transmitting,
                "gate must close after VAD hold for raw threshold {raw_db}"
            );

            // Verify set_mode applies the same sanitization after switching from PTT.
            gate.set_mode(VoiceMode::PushToTalk { active: false });
            gate.set_mode(VoiceMode::Vad {
                threshold_db: raw_db,
            });
            assert_eq!(
                gate.mode(),
                VoiceMode::Vad {
                    threshold_db: expected_db,
                }
            );
            assert!(!gate.evaluate_at_ms(&silence, 1_000).transmitting);
            assert!(gate.evaluate_at_ms(open_signal, 1_010).transmitting);
        }
    }

    #[test]
    fn sanitized_voice_mode_serializes_as_valid_ipc_json() {
        let cases = [
            (f32::NAN, DEFAULT_VAD_THRESHOLD_DB),
            (f32::INFINITY, DEFAULT_VAD_THRESHOLD_DB),
            (f32::NEG_INFINITY, DEFAULT_VAD_THRESHOLD_DB),
            (-200.0, MIN_VAD_THRESHOLD_DB),
            (50.0, MAX_VAD_THRESHOLD_DB),
        ];

        for (raw_db, expected_db) in cases {
            let mode = sanitize_voice_mode(VoiceMode::Vad {
                threshold_db: raw_db,
            });
            assert_eq!(
                mode,
                VoiceMode::Vad {
                    threshold_db: expected_db,
                }
            );
            let cmd = crate::ipc::WorkerCommand::SetVoiceMode { mode };
            let encoded = crate::ipc::encode_json_line(&cmd).expect("encode SetVoiceMode");
            assert!(
                !encoded.contains("null"),
                "sanitized SetVoiceMode IPC JSON must not contain null: {encoded}"
            );
            let decoded = crate::ipc::decode_json_line::<crate::ipc::WorkerCommand>(&encoded)
                .expect("decode sanitized SetVoiceMode");
            assert_eq!(decoded, cmd);
        }
    }
}
