//! Dormant audio device enumeration, mic-test, VAD/PTT gate, per-peer gain with soft-clip,
//! and 48 kHz mono resampling/mixing via `cpal`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SampleRate, StreamConfig};
use rudis_core::traits::{DeviceId, MediaDevice, MediaEngineError, MediaEvent, VoiceMode};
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
            list_audio_inputs_cpal,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        list_audio_inputs_cpal()
    }
}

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
            list_audio_outputs_cpal,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        list_audio_outputs_cpal()
    }
}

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
fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32_767.0).round() as i16
    }
}

enum MicTestBackend {
    #[cfg(target_os = "linux")]
    Pulse {
        stream: Option<crate::pulse_linux::PulseRecordStream>,
        event_tx: broadcast::Sender<MediaEvent>,
    },
    Cpal {
        stop_flag: Arc<AtomicBool>,
        join_handle: Option<JoinHandle<()>>,
    },
}

/// Active microphone level test running on the Linux PulseAudio backend (with `cpal` fallback).
pub struct MicTestSession {
    backend: MicTestBackend,
}

impl MicTestSession {
    /// Start capturing microphone input on `device_id` and emitting `MediaEvent::LocalMicLevel`.
    pub fn start(
        device_id: Option<DeviceId>,
        event_tx: broadcast::Sender<MediaEvent>,
    ) -> Result<Self, MediaEngineError> {
        #[cfg(target_os = "linux")]
        {
            let tx_for_cb = event_tx.clone();
            let primary = crate::pulse_linux::PulseRecordStream::start(
                device_id.as_deref(),
                move |samples: &[i16]| {
                    let (rms, _) = compute_rms_and_db(samples);
                    let _ = tx_for_cb.send(MediaEvent::LocalMicLevel(rms));
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    backend: MicTestBackend::Pulse {
                        stream: Some(stream),
                        event_tx: event_tx.clone(),
                    },
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::start_cpal(device_id, event_tx),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::start_cpal(device_id, event_tx)
        }
    }

    fn start_cpal(
        device_id: Option<DeviceId>,
        event_tx: broadcast::Sender<MediaEvent>,
    ) -> Result<Self, MediaEngineError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop_flag);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaEngineError>>(1);

        let handle = thread::Builder::new()
            .name("rudis-mic-test".to_string())
            .spawn(move || {
                if let Err(err) =
                    run_mic_test_loop(device_id.as_deref(), &stop_for_thread, event_tx, ready_tx)
                {
                    tracing::debug!("mic test loop ended with error: {err}");
                }
            })
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to spawn mic test thread: {err}"))
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                backend: MicTestBackend::Cpal {
                    stop_flag,
                    join_handle: Some(handle),
                },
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

    /// Stop the mic test and wait for capture resources to exit cleanly.
    pub fn stop(&mut self) {
        match &mut self.backend {
            #[cfg(target_os = "linux")]
            MicTestBackend::Pulse { stream, event_tx } => {
                if stream.take().is_some() {
                    let _ = event_tx.send(MediaEvent::LocalMicLevel(0.0));
                }
            }
            MicTestBackend::Cpal {
                stop_flag,
                join_handle,
            } => {
                stop_flag.store(true, Ordering::Release);
                if let Some(handle) = join_handle.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for MicTestSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_mic_test_loop(
    device_id: Option<&str>,
    stop_flag: &AtomicBool,
    event_tx: broadcast::Sender<MediaEvent>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), MediaEngineError>>,
) -> Result<(), MediaEngineError> {
    let init = (|| -> Result<cpal::Stream, MediaEngineError> {
        let device = resolve_input_device(device_id)?;
        let supported = device.default_input_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default input config: {err}"))
        })?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let err_fn = |err| tracing::debug!("cpal mic-test stream error: {err}");

        let stream = match sample_format {
            SampleFormat::F32 => {
                let tx = event_tx.clone();
                device.build_input_stream(
                    &config,
                    move |data: &[f32], _| {
                        let rms = rms_f32(data);
                        let _ = tx.send(MediaEvent::LocalMicLevel(rms));
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::I16 => {
                let tx = event_tx.clone();
                device.build_input_stream(
                    &config,
                    move |data: &[i16], _| {
                        let (rms, _) = compute_rms_and_db(data);
                        let _ = tx.send(MediaEvent::LocalMicLevel(rms));
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::U16 => {
                let tx = event_tx.clone();
                device.build_input_stream(
                    &config,
                    move |data: &[u16], _| {
                        let rms = rms_u16(data);
                        let _ = tx.send(MediaEvent::LocalMicLevel(rms));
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
            MediaEngineError::OperationFailed(format!("failed to build mic stream: {err}"))
        })?;

        stream.play().map_err(|err| {
            MediaEngineError::OperationFailed(format!("failed to start mic stream: {err}"))
        })?;

        Ok(stream)
    })();

    let stream = match init {
        Ok(stream) => {
            let _ = ready_tx.send(Ok(()));
            stream
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }
    };

    while !stop_flag.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(20));
    }
    drop(stream);
    let _ = event_tx.send(MediaEvent::LocalMicLevel(0.0));
    Ok(())
}

/// Build a preferred `StreamConfig` for 48 kHz capture/playout if supported, otherwise default.
pub fn preferred_stream_config(
    supported: cpal::SupportedStreamConfig,
) -> (StreamConfig, SampleFormat) {
    let format = supported.sample_format();
    let mut config: StreamConfig = supported.into();
    if config.sample_rate.0 == 0 {
        config.sample_rate = SampleRate(TARGET_SAMPLE_RATE);
    }
    (config, format)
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

pub fn playout_samples_for_ms(sample_rate: u32, channels: usize, ms: usize) -> usize {
    ((usize::try_from(sample_rate).unwrap_or(TARGET_SAMPLE_RATE as usize) * ms) / 1000)
        .saturating_mul(channels.max(1))
        .max(FRAME_SAMPLES_10MS * channels.max(1))
}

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
pub struct AudioInputStream {
    _inner: CaptureStreamInner,
}

impl AudioInputStream {
    /// Open and start capturing into `pending`, confirming stream readiness before returning.
    pub fn open(
        device_id: Option<&str>,
        pending: Arc<Mutex<VecDeque<i16>>>,
        max_pending: usize,
    ) -> Result<Self, MediaEngineError> {
        #[cfg(target_os = "linux")]
        {
            let pending_cb = Arc::clone(&pending);
            let primary = crate::pulse_linux::PulseRecordStream::start(
                device_id,
                move |samples: &[i16]| {
                    if let Ok(mut q) = pending_cb.lock() {
                        push_bounded_drop_oldest(&mut q, samples, max_pending);
                    }
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    _inner: CaptureStreamInner::Pulse { _stream: stream },
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::open_cpal(device_id, pending, max_pending),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(device_id, pending, max_pending)
        }
    }

    fn open_cpal(
        device_id: Option<&str>,
        pending: Arc<Mutex<VecDeque<i16>>>,
        max_pending: usize,
    ) -> Result<Self, MediaEngineError> {
        let device = resolve_input_device(device_id)?;
        let supported = device.default_input_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default input config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let src_rate = config.sample_rate.0;
        let src_channels = usize::from(config.channels);
        let pending_cb = Arc::clone(&pending);

        let stream = match sample_format {
            SampleFormat::F32 => {
                let mut resampled = Vec::new();
                device.build_input_stream(
                    &config,
                    move |data: &[f32], _| {
                        resample_f32_to_mono_48k(data, src_rate, src_channels, &mut resampled);
                        if let Ok(mut q) = pending_cb.lock() {
                            push_bounded_drop_oldest(&mut q, &resampled, max_pending);
                        }
                    },
                    |_| {},
                    None,
                )
            }
            SampleFormat::I16 => {
                let mut f32_buf = Vec::new();
                let mut resampled = Vec::new();
                device.build_input_stream(
                    &config,
                    move |data: &[i16], _| {
                        f32_buf.clear();
                        f32_buf.extend(data.iter().map(|&s| f32::from(s) / 32_768.0));
                        resample_f32_to_mono_48k(&f32_buf, src_rate, src_channels, &mut resampled);
                        if let Ok(mut q) = pending_cb.lock() {
                            push_bounded_drop_oldest(&mut q, &resampled, max_pending);
                        }
                    },
                    |_| {},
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

        Ok(Self {
            _inner: CaptureStreamInner::Cpal { _stream: stream },
        })
    }
}

enum OutputStreamInner {
    #[cfg(target_os = "linux")]
    Pulse {
        _stream: crate::pulse_linux::PulsePlaybackStream,
        queue: Arc<Mutex<VecDeque<i16>>>,
        target_samples: usize,
        max_samples: usize,
    },
    Cpal {
        _stream: cpal::Stream,
        queue: Arc<Mutex<VecDeque<f32>>>,
        dst_rate: u32,
        dst_channels: usize,
        target_samples: usize,
        max_samples: usize,
        resampled_scratch: Vec<f32>,
    },
}

/// Active playout stream accepting 48 kHz mono `i16` frames (PulseAudio on Linux with `cpal` fallback).
pub struct AudioOutputStream {
    inner: OutputStreamInner,
}

impl AudioOutputStream {
    /// Open and start a playout stream, confirming stream readiness before returning.
    pub fn open(device_id: Option<&str>) -> Result<Self, MediaEngineError> {
        #[cfg(target_os = "linux")]
        {
            // PulseAudio already holds ~20 ms (`tlength = 1920`), so keep the software queue tight.
            let target_samples = FRAME_SAMPLES_10MS * 2;
            let max_samples = FRAME_SAMPLES_10MS * 6;
            let queue = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(max_samples)));
            let q_cb = Arc::clone(&queue);
            let primary = crate::pulse_linux::PulsePlaybackStream::start(
                device_id,
                move |buf: &mut [i16]| {
                    if let Ok(mut q) = q_cb.lock() {
                        for slot in buf.iter_mut() {
                            *slot = q.pop_front().unwrap_or(0);
                        }
                    } else {
                        buf.fill(0);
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
                    },
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::open_cpal(device_id),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(device_id)
        }
    }

    fn open_cpal(device_id: Option<&str>) -> Result<Self, MediaEngineError> {
        let device = resolve_output_device(device_id)?;
        let supported = device.default_output_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default output config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let dst_rate = config.sample_rate.0;
        let dst_channels = usize::from(config.channels);
        let target_samples = playout_samples_for_ms(dst_rate, dst_channels, 40);
        let max_samples = playout_samples_for_ms(dst_rate, dst_channels, 150);
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(max_samples)));
        let out_cb = Arc::clone(&queue);

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    if let Ok(mut q) = out_cb.lock() {
                        for slot in data.iter_mut() {
                            *slot = q.pop_front().unwrap_or(0.0);
                        }
                    } else {
                        data.fill(0.0);
                    }
                },
                |_| {},
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    if let Ok(mut q) = out_cb.lock() {
                        for slot in data.iter_mut() {
                            let val = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                            *slot = (val * 32_767.0).round() as i16;
                        }
                    } else {
                        data.fill(0);
                    }
                },
                |_| {},
                None,
            ),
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

        Ok(Self {
            inner: OutputStreamInner::Cpal {
                _stream: stream,
                queue,
                dst_rate,
                dst_channels,
                target_samples,
                max_samples,
                resampled_scratch: Vec::new(),
            },
        })
    }

    /// Returns true when the internal playout queue already holds at least the target latency.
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

    /// Enqueue a 48 kHz mono `i16` frame into the playout buffer.
    pub fn push_48k_mono(&mut self, samples: &[i16]) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse {
                queue, max_samples, ..
            } => {
                if let Ok(mut q) = queue.lock() {
                    push_bounded_drop_oldest(&mut q, samples, *max_samples);
                }
            }
            OutputStreamInner::Cpal {
                queue,
                dst_rate,
                dst_channels,
                max_samples,
                resampled_scratch,
                ..
            } => {
                resample_mono_48k_to_f32(samples, *dst_rate, *dst_channels, resampled_scratch);
                if let Ok(mut q) = queue.lock() {
                    push_bounded_drop_oldest(&mut q, resampled_scratch, *max_samples);
                }
            }
        }
    }
}

fn rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for &s in samples {
        let v = f64::from(s);
        sum_sq += v * v;
    }
    (sum_sq / samples.len() as f64).sqrt().clamp(0.0, 1.0) as f32
}

fn rms_u16(samples: &[u16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for &s in samples {
        let norm = (f64::from(s) - 32_768.0) / 32_768.0;
        sum_sq += norm * norm;
    }
    (sum_sq / samples.len() as f64).sqrt().clamp(0.0, 1.0) as f32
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
