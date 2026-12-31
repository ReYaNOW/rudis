//! Dormant audio device enumeration, mic-test, VAD/PTT gate, per-peer gain with soft-clip,
//! and 48 kHz mono resampling/mixing via `cpal`.

mod queue;

#[cfg(feature = "local-media")]
pub use self::queue::select_cpal_buffer_size;
pub use self::queue::{
    AudioIoMetrics, CROSSFADE_FRAMES_48K, CROSSFADE_MS, PlayoutUnderrunSmoother, SoftDropResult,
    SoftDropSample, crossfade_frames_for_rate, playout_samples_for_ms, push_bounded_drop_oldest,
    push_bounded_soft_drop,
};

#[cfg(feature = "local-media")]
use std::collections::VecDeque;
#[cfg(feature = "local-media")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(feature = "local-media")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "local-media")]
use std::thread::{self, JoinHandle};
#[cfg(feature = "local-media")]
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "local-media")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
#[cfg(feature = "local-media")]
use cpal::{BufferSize, SampleFormat, SampleRate, StreamConfig};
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
}

impl VoiceGate {
    #[must_use]
    pub fn new(mode: VoiceMode) -> Self {
        Self {
            mode,
            origin: Instant::now(),
            last_active_ms: None,
            was_transmitting: false,
        }
    }

    pub fn set_mode(&mut self, mode: VoiceMode) {
        if matches!(self.mode, VoiceMode::Vad { .. })
            && matches!(mode, VoiceMode::PushToTalk { .. })
        {
            self.last_active_ms = None;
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
    }

    /// Immediately release Push-to-Talk transmission, bypassing [`PTT_HOLD_MS`].
    ///
    /// Strictly a no-op when the gate is in [`VoiceMode::Vad`].
    pub fn force_release(&mut self) {
        if let VoiceMode::PushToTalk { active } = &mut self.mode {
            *active = false;
            self.last_active_ms = None;
            self.was_transmitting = false;
        }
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
        let stop_for_thread = Arc::clone(&stop_flag);
        let emit_zero_for_thread = Arc::clone(&emit_zero_on_stop);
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
                join_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                Err(MediaEngineError::OperationFailed(
                    "timed out waiting for mic test stream READY".to_string(),
                ))
            }
        }
    }

    /// Stop the mic test and wait for capture/playout resources to exit cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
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
    event_tx: broadcast::Sender<MediaEvent>,
    input_gain: Arc<AtomicU32>,
    master_output_volume: Arc<AtomicU32>,
}

#[cfg(feature = "local-media")]
fn run_mic_test_loop_inner(
    cfg: MicTestLoopConfig<'_>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), MediaEngineError>>,
) {
    let target_pending = FRAME_SAMPLES_10MS * 2;
    let max_pending = FRAME_SAMPLES_10MS * 6;
    let pending = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(max_pending)));

    let input_stream = match AudioInputStream::open(
        cfg.input_device_id,
        Arc::clone(&pending),
        target_pending,
        max_pending,
        None,
    ) {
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

    let mut chunk = Vec::with_capacity(FRAME_SAMPLES_10MS);
    let mut loopback_buf = Vec::with_capacity(FRAME_SAMPLES_10MS);
    let mut cur_in_gain = clamp_peer_gain(f32::from_bits(cfg.input_gain.load(Ordering::Relaxed)));
    let mut cur_loopback_gain = cur_in_gain
        * clamp_peer_gain(f32::from_bits(
            cfg.master_output_volume.load(Ordering::Relaxed),
        ));
    let mut throttle = MicLevelThrottle::new();

    while !cfg.stop_flag.load(Ordering::Acquire) {
        chunk.clear();
        let ready = if let Ok(mut q) = pending.lock() {
            if q.len() >= FRAME_SAMPLES_10MS {
                for _ in 0..FRAME_SAMPLES_10MS {
                    chunk.push(q.pop_front().unwrap_or(0));
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        if !ready {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        let in_gain = clamp_peer_gain(f32::from_bits(cfg.input_gain.load(Ordering::Relaxed)));
        let out_gain = clamp_peer_gain(f32::from_bits(
            cfg.master_output_volume.load(Ordering::Relaxed),
        ));

        if let Some(out) = output_stream.as_mut() {
            loopback_buf.clear();
            loopback_buf.extend_from_slice(&chunk);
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

/// Build a preferred `StreamConfig` for capture/playout, selecting a 10–20 ms `BufferSize`
/// on Windows WASAPI before converting `SupportedStreamConfig`.
#[cfg(feature = "local-media")]
pub fn preferred_stream_config(
    supported: cpal::SupportedStreamConfig,
) -> (StreamConfig, SampleFormat) {
    let format = supported.sample_format();
    let supported_buf = *supported.buffer_size();
    let mut config: StreamConfig = supported.into();
    if config.sample_rate.0 == 0 {
        config.sample_rate = SampleRate(TARGET_SAMPLE_RATE);
    }
    if cfg!(target_os = "windows") {
        config.buffer_size = select_cpal_buffer_size(config.sample_rate.0, &supported_buf);
    }
    (config, format)
}

#[cfg(feature = "local-media")]
fn open_cpal_stream_with_buffer_fallback<F>(
    config: &StreamConfig,
    mut build_and_play: F,
) -> Result<cpal::Stream, MediaEngineError>
where
    F: FnMut(&StreamConfig) -> Result<cpal::Stream, MediaEngineError>,
{
    match build_and_play(config) {
        Ok(stream) => Ok(stream),
        Err(err) => {
            if cfg!(target_os = "windows") && matches!(config.buffer_size, BufferSize::Fixed(_)) {
                tracing::warn!(
                    "cpal stream open/play failed with {:?} ({err}); retrying once with BufferSize::Default",
                    config.buffer_size
                );
                let mut fallback_cfg = config.clone();
                fallback_cfg.buffer_size = BufferSize::Default;
                build_and_play(&fallback_cfg)
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(feature = "local-media")]
enum CaptureStreamInner {
    #[cfg(target_os = "linux")]
    Pulse {
        _stream: crate::pulse_linux::PulseRecordStream,
    },
    Cpal {
        _stream: cpal::Stream,
    },
}

/// Active 48 kHz mono capture stream feeding `pending` (PulseAudio on Linux with `cpal` fallback).
#[cfg(feature = "local-media")]
pub struct AudioInputStream {
    _inner: CaptureStreamInner,
}

#[cfg(feature = "local-media")]
impl AudioInputStream {
    /// Open and start capturing into `pending`, confirming stream readiness before returning.
    pub fn open(
        device_id: Option<&str>,
        pending: Arc<Mutex<VecDeque<i16>>>,
        target_pending: usize,
        max_pending: usize,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        #[cfg(target_os = "linux")]
        {
            let pending_cb = Arc::clone(&pending);
            let metrics_cb = metrics.clone();
            let primary = crate::pulse_linux::PulseRecordStream::start(
                device_id,
                move |samples: &[i16]| {
                    if let Ok(mut q) = pending_cb.lock() {
                        let res = push_bounded_soft_drop(
                            &mut q,
                            samples,
                            1,
                            target_pending,
                            max_pending,
                            CROSSFADE_FRAMES_48K,
                        );
                        if let Some(m) = metrics_cb.as_ref() {
                            if res.overflowed {
                                m.capture_overflow_events.fetch_add(1, Ordering::Relaxed);
                                m.capture_dropped_samples
                                    .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
                            }
                            let q_ms = (q.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                            AudioIoMetrics::store_opt_ms(&m.capture_queue_ms_bits, q_ms);
                        }
                    }
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    _inner: CaptureStreamInner::Pulse { _stream: stream },
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::open_cpal(device_id, pending, target_pending, max_pending, metrics),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(device_id, pending, target_pending, max_pending, metrics)
        }
    }

    fn open_cpal(
        device_id: Option<&str>,
        pending: Arc<Mutex<VecDeque<i16>>>,
        target_pending: usize,
        max_pending: usize,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let device = resolve_input_device(device_id)?;
        let supported = device.default_input_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default input config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let src_rate = config.sample_rate.0;
        let src_channels = usize::from(config.channels).max(1);

        let stream = open_cpal_stream_with_buffer_fallback(&config, |cfg| {
            let pending_cb = Arc::clone(&pending);
            let metrics_cb = metrics.clone();
            let err_metrics = metrics.clone();
            let err_fn = move |_| {
                if let Some(m) = err_metrics.as_ref() {
                    m.audio_backend_errors.fetch_add(1, Ordering::Relaxed);
                }
            };

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let mut resampled = Vec::new();
                    device.build_input_stream(
                        cfg,
                        move |data: &[f32], _| {
                            resample_f32_to_mono_48k(data, src_rate, src_channels, &mut resampled);
                            record_capture_push(
                                &pending_cb,
                                &resampled,
                                target_pending,
                                max_pending,
                                metrics_cb.as_deref(),
                                data.len() / src_channels,
                                src_rate,
                            );
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let mut f32_buf = Vec::new();
                    let mut resampled = Vec::new();
                    device.build_input_stream(
                        cfg,
                        move |data: &[i16], _| {
                            f32_buf.clear();
                            f32_buf.extend(data.iter().map(|&s| f32::from(s) / 32_768.0));
                            resample_f32_to_mono_48k(
                                &f32_buf,
                                src_rate,
                                src_channels,
                                &mut resampled,
                            );
                            record_capture_push(
                                &pending_cb,
                                &resampled,
                                target_pending,
                                max_pending,
                                metrics_cb.as_deref(),
                                data.len() / src_channels,
                                src_rate,
                            );
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let mut f32_buf = Vec::new();
                    let mut resampled = Vec::new();
                    device.build_input_stream(
                        cfg,
                        move |data: &[u16], _| {
                            f32_buf.clear();
                            f32_buf
                                .extend(data.iter().map(|&s| (f32::from(s) - 32_768.0) / 32_768.0));
                            resample_f32_to_mono_48k(
                                &f32_buf,
                                src_rate,
                                src_channels,
                                &mut resampled,
                            );
                            record_capture_push(
                                &pending_cb,
                                &resampled,
                                target_pending,
                                max_pending,
                                metrics_cb.as_deref(),
                                data.len() / src_channels,
                                src_rate,
                            );
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    return Err(MediaEngineError::Unavailable(format!(
                        "unsupported audio input sample format: {other:?}"
                    )));
                }
            }
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to build input stream: {err}"))
            })?;

            stream.play().map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to start input stream: {err}"))
            })?;

            Ok(stream)
        })?;

        Ok(Self {
            _inner: CaptureStreamInner::Cpal { _stream: stream },
        })
    }
}

#[cfg(feature = "local-media")]
fn record_capture_push(
    pending: &Mutex<VecDeque<i16>>,
    resampled: &[i16],
    target_pending: usize,
    max_pending: usize,
    metrics: Option<&AudioIoMetrics>,
    cb_frames: usize,
    src_rate: u32,
) {
    if let Ok(mut q) = pending.lock() {
        let res = push_bounded_soft_drop(
            &mut q,
            resampled,
            1,
            target_pending,
            max_pending,
            CROSSFADE_FRAMES_48K,
        );
        if let Some(m) = metrics {
            if res.overflowed {
                m.capture_overflow_events.fetch_add(1, Ordering::Relaxed);
                m.capture_dropped_samples
                    .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
            }
            let q_ms = (q.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
            AudioIoMetrics::store_opt_ms(&m.capture_queue_ms_bits, q_ms);
            if cb_frames > 0
                && src_rate > 0
                && AudioIoMetrics::load_opt_ms(&m.actual_callback_ms_bits).is_none()
            {
                let cb_ms = (cb_frames as f32 * 1000.0) / src_rate as f32;
                AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
            }
        }
    }
}

#[cfg(feature = "local-media")]
enum OutputStreamInner {
    #[cfg(target_os = "linux")]
    Pulse {
        _stream: crate::pulse_linux::PulsePlaybackStream,
        queue: Arc<Mutex<VecDeque<i16>>>,
        target_samples: usize,
        max_samples: usize,
        metrics: Option<Arc<AudioIoMetrics>>,
    },
    Cpal {
        _stream: cpal::Stream,
        queue: Arc<Mutex<VecDeque<f32>>>,
        dst_rate: u32,
        dst_channels: usize,
        target_samples: usize,
        max_samples: usize,
        crossfade_frames: usize,
        resampled_scratch: Vec<f32>,
        metrics: Option<Arc<AudioIoMetrics>>,
    },
}

/// Active playout stream accepting 48 kHz mono `i16` frames (PulseAudio on Linux with `cpal` fallback).
#[cfg(feature = "local-media")]
pub struct AudioOutputStream {
    inner: OutputStreamInner,
}

#[cfg(feature = "local-media")]
impl AudioOutputStream {
    /// Open and start a playout stream, confirming stream readiness before returning.
    pub fn open(
        device_id: Option<&str>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        #[cfg(target_os = "linux")]
        {
            // PulseAudio already holds ~20 ms (`tlength = 1920`), so keep the software queue tight (20/60 ms).
            let target_samples = FRAME_SAMPLES_10MS * 2;
            let max_samples = FRAME_SAMPLES_10MS * 6;
            let queue = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(max_samples)));
            let q_cb = Arc::clone(&queue);
            let metrics_cb = metrics.clone();
            let mut smoother = PlayoutUnderrunSmoother::new(TARGET_SAMPLE_RATE, 1);
            let primary = crate::pulse_linux::PulsePlaybackStream::start(
                device_id,
                move |buf: &mut [i16]| {
                    let underrun_counter =
                        metrics_cb.as_deref().map(|m| &m.playout_underrun_events);
                    if let Ok(mut q) = q_cb.lock() {
                        smoother.fill_i16(&mut q, buf, underrun_counter);
                        if let Some(m) = metrics_cb.as_ref() {
                            let q_ms = (q.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                            AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                        }
                    } else {
                        buf.fill(0);
                    }
                    if let Some(m) = metrics_cb.as_ref()
                        && !buf.is_empty()
                    {
                        let cb_ms = (buf.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                        AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
                    }
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    inner: OutputStreamInner::Pulse {
                        _stream: stream,
                        queue,
                        target_samples,
                        max_samples,
                        metrics: metrics.clone(),
                    },
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::open_cpal(device_id, metrics),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(device_id, metrics)
        }
    }

    fn open_cpal(
        device_id: Option<&str>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let device = resolve_output_device(device_id)?;
        let supported = device.default_output_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default output config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let dst_rate = config.sample_rate.0;
        let dst_channels = usize::from(config.channels).max(1);
        let target_samples = playout_samples_for_ms(dst_rate, dst_channels, 30);
        let max_samples = playout_samples_for_ms(dst_rate, dst_channels, 80);
        let crossfade_frames = crossfade_frames_for_rate(dst_rate);
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(max_samples)));

        let stream = open_cpal_stream_with_buffer_fallback(&config, |cfg| {
            let out_cb = Arc::clone(&queue);
            let metrics_cb = metrics.clone();
            let err_metrics = metrics.clone();
            let err_fn = move |_| {
                if let Some(m) = err_metrics.as_ref() {
                    m.audio_backend_errors.fetch_add(1, Ordering::Relaxed);
                }
            };

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let mut smoother = PlayoutUnderrunSmoother::new(dst_rate, dst_channels);
                    device.build_output_stream(
                        cfg,
                        move |data: &mut [f32], _| {
                            let underrun_counter =
                                metrics_cb.as_deref().map(|m| &m.playout_underrun_events);
                            if let Ok(mut q) = out_cb.lock() {
                                smoother.fill_f32(&mut q, data, underrun_counter);
                                if let Some(m) = metrics_cb.as_ref() {
                                    let q_ms = (q.len() as f32 * 1000.0)
                                        / (dst_rate as f32 * dst_channels as f32);
                                    AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                                }
                            } else {
                                data.fill(0.0);
                            }
                            if let Some(m) = metrics_cb.as_ref() {
                                let frames = data.len() / dst_channels;
                                if frames > 0 && dst_rate > 0 {
                                    let cb_ms = (frames as f32 * 1000.0) / dst_rate as f32;
                                    AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let mut smoother = PlayoutUnderrunSmoother::new(dst_rate, dst_channels);
                    device.build_output_stream(
                        cfg,
                        move |data: &mut [i16], _| {
                            let underrun_counter =
                                metrics_cb.as_deref().map(|m| &m.playout_underrun_events);
                            if let Ok(mut q) = out_cb.lock() {
                                smoother.fill_i16_from_f32(&mut q, data, underrun_counter);
                                if let Some(m) = metrics_cb.as_ref() {
                                    let q_ms = (q.len() as f32 * 1000.0)
                                        / (dst_rate as f32 * dst_channels as f32);
                                    AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                                }
                            } else {
                                data.fill(0);
                            }
                            if let Some(m) = metrics_cb.as_ref() {
                                let frames = data.len() / dst_channels;
                                if frames > 0 && dst_rate > 0 {
                                    let cb_ms = (frames as f32 * 1000.0) / dst_rate as f32;
                                    AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    return Err(MediaEngineError::Unavailable(format!(
                        "unsupported audio output sample format: {other:?}"
                    )));
                }
            }
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to build output stream: {err}"))
            })?;

            stream.play().map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to start output stream: {err}"))
            })?;

            Ok(stream)
        })?;

        Ok(Self {
            inner: OutputStreamInner::Cpal {
                _stream: stream,
                queue,
                dst_rate,
                dst_channels,
                target_samples,
                max_samples,
                crossfade_frames,
                resampled_scratch: Vec::new(),
                metrics,
            },
        })
    }

    /// Returns true when the internal playout queue already holds at least the target latency
    /// (pacing signal, not an overflow).
    #[must_use]
    pub fn is_queue_full(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse {
                queue,
                target_samples,
                max_samples,
                ..
            } => queue.lock().map(|q| q.len()).unwrap_or(*max_samples) >= *target_samples,
            OutputStreamInner::Cpal {
                queue,
                target_samples,
                max_samples,
                ..
            } => queue.lock().map(|q| q.len()).unwrap_or(*max_samples) >= *target_samples,
        }
    }

    /// Enqueue a 48 kHz mono `i16` frame into the playout buffer with soft-drop and crossfade.
    pub fn push_48k_mono(&mut self, samples: &[i16]) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse {
                queue,
                target_samples,
                max_samples,
                metrics,
                ..
            } => {
                if let Ok(mut q) = queue.lock() {
                    let res = push_bounded_soft_drop(
                        &mut q,
                        samples,
                        1,
                        *target_samples,
                        *max_samples,
                        CROSSFADE_FRAMES_48K,
                    );
                    if let Some(m) = metrics.as_ref() {
                        if res.overflowed {
                            m.playout_overflow_events.fetch_add(1, Ordering::Relaxed);
                            m.playout_dropped_samples
                                .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
                        }
                        let q_ms = (q.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                        AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                    }
                }
            }
            OutputStreamInner::Cpal {
                queue,
                dst_rate,
                dst_channels,
                target_samples,
                max_samples,
                crossfade_frames,
                resampled_scratch,
                metrics,
                ..
            } => {
                resample_mono_48k_to_f32(samples, *dst_rate, *dst_channels, resampled_scratch);
                if let Ok(mut q) = queue.lock() {
                    let res = push_bounded_soft_drop(
                        &mut q,
                        resampled_scratch,
                        *dst_channels,
                        *target_samples,
                        *max_samples,
                        *crossfade_frames,
                    );
                    if let Some(m) = metrics.as_ref() {
                        if res.overflowed {
                            m.playout_overflow_events.fetch_add(1, Ordering::Relaxed);
                            m.playout_dropped_samples
                                .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
                        }
                        let q_ms =
                            (q.len() as f32 * 1000.0) / (*dst_rate as f32 * *dst_channels as f32);
                        AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                    }
                }
            }
        }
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
        // 10 ms later (well within 150 ms PTT_HOLD_MS): must already be closed.
        assert!(!ptt.evaluate_at_ms(&silence, 110).transmitting);

        // 2. PushToTalk already in the 150 ms hold tail: force_release cuts hold immediately.
        ptt.set_mode(VoiceMode::PushToTalk { active: true });
        assert!(ptt.evaluate_at_ms(&silence, 200).transmitting);
        ptt.set_mode(VoiceMode::PushToTalk { active: false });
        assert!(ptt.evaluate_at_ms(&silence, 250).transmitting);
        ptt.force_release();
        assert_eq!(ptt.last_active_ms, None);
        assert!(!ptt.evaluate_at_ms(&silence, 260).transmitting);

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
    }
}
