//! Lock-free capture and playout audio streams backed by SPSC rings, RT-safe wake signals,
//! stateful Catmull-Rom resampling, and playout clock-drift control.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::StreamTrait;
use cpal::{BufferSize, SampleFormat, SampleRate, StreamConfig};
use rudis_core::traits::MediaEngineError;

use super::{
    AudioIoMetrics, AudioWakeSignal, CROSSFADE_FRAMES_48K, FRAME_SAMPLES_10MS,
    PlayoutDriftController, PlayoutUnderrunSmoother, SpscRingF32, SpscRingI16,
    StatefulMonoResampler, TARGET_SAMPLE_RATE, f32_to_i16, open_stream_with_fallback,
    playout_samples_for_ms, push_bounded_soft_drop, resolve_input_device, resolve_output_device,
    select_cpal_buffer_size,
};
use cpal::traits::DeviceTrait;

/// Base software playout target latency in milliseconds (15 ms).
const PLAYOUT_TARGET_MS: f32 = 15.0;
/// Base software playout maximum queue latency in milliseconds (50 ms).
const PLAYOUT_MAX_MS: f32 = 50.0;
/// Extra headroom above the base target when `BufferSize::Default` adapts to a larger OS callback.
const PLAYOUT_DEFAULT_RING_CAP_MS: usize = 120;
/// Stack chunk size for zero-allocation inline downmix in `cpal` capture callbacks.
const CAPTURE_DOWNMIX_CHUNK: usize = 128;
/// Stack buffer capacity for resampled capture output (`>= 128 * 6 + 2` for 8 kHz -> 48 kHz).
const CAPTURE_RESAMPLE_BUF: usize = 1024;

/// Build a preferred `StreamConfig` for capture/playout, selecting a 10–20 ms `BufferSize`
/// on Windows WASAPI and macOS CoreAudio before converting `SupportedStreamConfig`.
pub fn preferred_stream_config(
    supported: cpal::SupportedStreamConfig,
) -> (StreamConfig, SampleFormat) {
    let format = supported.sample_format();
    let supported_buf = *supported.buffer_size();
    let mut config: StreamConfig = supported.into();
    if config.sample_rate.0 == 0 {
        config.sample_rate = SampleRate(TARGET_SAMPLE_RATE);
    }
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        config.buffer_size = select_cpal_buffer_size(config.sample_rate.0, &supported_buf);
    }
    (config, format)
}

fn open_cpal_stream_with_buffer_fallback<F>(
    config: &StreamConfig,
    mut build_and_play: F,
) -> Result<(cpal::Stream, BufferSize), MediaEngineError>
where
    F: FnMut(&StreamConfig) -> Result<cpal::Stream, MediaEngineError>,
{
    match build_and_play(config) {
        Ok(stream) => Ok((stream, config.buffer_size)),
        Err(err) => {
            if cfg!(any(target_os = "windows", target_os = "macos"))
                && matches!(config.buffer_size, BufferSize::Fixed(_))
            {
                tracing::warn!(
                    "cpal stream open/play failed with {:?} ({err}); retrying once with BufferSize::Default",
                    config.buffer_size
                );
                let mut fallback_cfg = config.clone();
                fallback_cfg.buffer_size = BufferSize::Default;
                build_and_play(&fallback_cfg).map(|stream| (stream, BufferSize::Default))
            } else {
                Err(err)
            }
        }
    }
}

#[derive(Clone)]
enum CaptureSink {
    Spsc(Arc<SpscRingI16>),
    /// Backward-compatible sink for callers not yet migrated to `open_spsc`.
    /// Uses `try_lock()` so RT callbacks never block on a mutex.
    Legacy {
        pending: Arc<Mutex<VecDeque<i16>>>,
        target_pending: usize,
        max_pending: usize,
    },
}

impl CaptureSink {
    fn push(
        &self,
        samples: &[i16],
        wake: &AudioWakeSignal,
        metrics: Option<&AudioIoMetrics>,
        observed_cb_ms_bits: &AtomicU32,
        cb_frames: usize,
        src_rate: u32,
    ) {
        if cb_frames > 0 && src_rate > 0 {
            let cb_ms = (cb_frames as f32 * 1000.0) / src_rate as f32;
            AudioIoMetrics::store_opt_ms(observed_cb_ms_bits, cb_ms);
            if let Some(m) = metrics
                && AudioIoMetrics::load_opt_ms(&m.actual_callback_ms_bits).is_none()
            {
                AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
            }
        }

        if samples.is_empty() {
            return;
        }

        match self {
            Self::Spsc(ring) => {
                let res = ring.push_slice_lossy(samples);
                if let Some(m) = metrics {
                    if res.overflowed() {
                        m.capture_overflow_events.fetch_add(1, Ordering::Relaxed);
                        m.capture_dropped_samples
                            .fetch_add(res.dropped as u64, Ordering::Relaxed);
                    }
                    let q_ms = (ring.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                    AudioIoMetrics::store_opt_ms(&m.capture_queue_ms_bits, q_ms);
                }
                if res.written > 0 {
                    wake.notify_rt();
                }
            }
            Self::Legacy {
                pending,
                target_pending,
                max_pending,
            } => {
                if let Ok(mut q) = pending.try_lock() {
                    let res = push_bounded_soft_drop(
                        &mut q,
                        samples,
                        1,
                        *target_pending,
                        *max_pending,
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
                    }
                    wake.notify_rt();
                } else if let Some(m) = metrics {
                    m.capture_overflow_events.fetch_add(1, Ordering::Relaxed);
                    m.capture_dropped_samples
                        .fetch_add(samples.len() as u64, Ordering::Relaxed);
                }
            }
        }
    }
}

struct CpalCaptureProcessor {
    src_rate: u32,
    src_channels: usize,
    resampler: StatefulMonoResampler,
    sink: CaptureSink,
    wake: Arc<AudioWakeSignal>,
    metrics: Option<Arc<AudioIoMetrics>>,
    observed_cb_ms_bits: Arc<AtomicU32>,
}

impl CpalCaptureProcessor {
    /// Inline downmix and stateful resample directly from interleaved `cpal` input without allocating.
    fn process_chunk<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        let ch = self.src_channels.max(1);
        let total_frames = data.len() / ch;
        if total_frames == 0 || self.src_rate == 0 {
            return;
        }

        let up_ratio = (TARGET_SAMPLE_RATE / self.src_rate.max(1)).max(1) as usize;
        let batch_limit = ((CAPTURE_RESAMPLE_BUF - 4) / up_ratio).clamp(1, CAPTURE_DOWNMIX_CHUNK);
        let inv_ch = 1.0_f32 / ch as f32;

        let mut mono_chunk = [0.0_f32; CAPTURE_DOWNMIX_CHUNK];
        let mut resampled_f32 = [0.0_f32; CAPTURE_RESAMPLE_BUF];
        let mut out_i16 = [0_i16; CAPTURE_RESAMPLE_BUF];

        let mut frame_offset = 0_usize;
        let mut first_batch = true;
        while frame_offset < total_frames {
            let count = (total_frames - frame_offset).min(batch_limit);
            for (i, dst) in mono_chunk[..count].iter_mut().enumerate() {
                let base = (frame_offset + i) * ch;
                let mut sum = 0.0_f32;
                for c in 0..ch {
                    if let Some(&raw) = data.get(base + c) {
                        sum += to_f32(raw);
                    }
                }
                *dst = sum * inv_ch;
            }

            let written = self
                .resampler
                .process_to_slice(&mono_chunk[..count], &mut resampled_f32);
            for (dst, &s) in out_i16[..written]
                .iter_mut()
                .zip(resampled_f32[..written].iter())
            {
                *dst = f32_to_i16(s);
            }

            let cb_frames = if first_batch { total_frames } else { 0 };
            first_batch = false;
            self.sink.push(
                &out_i16[..written],
                &self.wake,
                self.metrics.as_deref(),
                &self.observed_cb_ms_bits,
                cb_frames,
                self.src_rate,
            );
            frame_offset += count;
        }
    }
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

/// Active 48 kHz mono capture stream (PulseAudio on Linux with `cpal` fallback).
///
/// Use [`open_spsc`](Self::open_spsc) for the lock-free SPSC ring + [`AudioWakeSignal`] path.
pub struct AudioInputStream {
    _inner: CaptureStreamInner,
    ring: Arc<SpscRingI16>,
    wake: Arc<AudioWakeSignal>,
    observed_cb_ms_bits: Arc<AtomicU32>,
    stream_failed: Arc<AtomicBool>,
}

impl AudioInputStream {
    /// Open and start capturing into a lock-free SPSC ring buffer with RT-safe wakeups.
    pub fn open_spsc(
        device_id: Option<&str>,
        max_pending: usize,
        wake: Option<Arc<AudioWakeSignal>>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let cap = max_pending.max(FRAME_SAMPLES_10MS);
        let ring = Arc::new(SpscRingI16::with_capacity(cap));
        let wake = wake.unwrap_or_else(|| Arc::new(AudioWakeSignal::new()));
        let sink = CaptureSink::Spsc(Arc::clone(&ring));
        Self::open_with_sink(device_id, sink, ring, wake, metrics)
    }

    /// Backward-compatible capture opener feeding a caller-supplied `VecDeque` via `try_lock()`.
    pub fn open(
        device_id: Option<&str>,
        pending: Arc<Mutex<VecDeque<i16>>>,
        target_pending: usize,
        max_pending: usize,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let ring = Arc::new(SpscRingI16::with_capacity(1));
        let wake = Arc::new(AudioWakeSignal::new());
        let sink = CaptureSink::Legacy {
            pending,
            target_pending,
            max_pending,
        };
        Self::open_with_sink(device_id, sink, ring, wake, metrics)
    }

    fn open_with_sink(
        device_id: Option<&str>,
        sink: CaptureSink,
        ring: Arc<SpscRingI16>,
        wake: Arc<AudioWakeSignal>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let observed_cb_ms_bits = Arc::new(AtomicU32::new(f32::NAN.to_bits()));
        let stream_failed = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "linux")]
        {
            let sink_cb = sink.clone();
            let wake_cb = Arc::clone(&wake);
            let metrics_cb = metrics.clone();
            let cb_ms_bits = Arc::clone(&observed_cb_ms_bits);
            let primary = crate::pulse_linux::PulseRecordStream::start_with_wake(
                device_id,
                Some(Arc::clone(&wake)),
                move |samples: &[i16]| {
                    sink_cb.push(
                        samples,
                        &wake_cb,
                        metrics_cb.as_deref(),
                        &cb_ms_bits,
                        samples.len(),
                        TARGET_SAMPLE_RATE,
                    );
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    _inner: CaptureStreamInner::Pulse { _stream: stream },
                    ring: Arc::clone(&ring),
                    wake: Arc::clone(&wake),
                    observed_cb_ms_bits: Arc::clone(&observed_cb_ms_bits),
                    stream_failed: Arc::clone(&stream_failed),
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || {
                    Self::open_cpal(
                        device_id,
                        sink,
                        ring,
                        wake,
                        observed_cb_ms_bits,
                        stream_failed,
                        metrics,
                    )
                },
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(
                device_id,
                sink,
                ring,
                wake,
                observed_cb_ms_bits,
                stream_failed,
                metrics,
            )
        }
    }

    fn open_cpal(
        device_id: Option<&str>,
        sink: CaptureSink,
        ring: Arc<SpscRingI16>,
        wake: Arc<AudioWakeSignal>,
        observed_cb_ms_bits: Arc<AtomicU32>,
        stream_failed: Arc<AtomicBool>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let device = resolve_input_device(device_id)?;
        let supported = device.default_input_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default input config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let src_rate = config.sample_rate.0;
        let src_channels = usize::from(config.channels).max(1);

        let (stream, _) = open_cpal_stream_with_buffer_fallback(&config, |cfg| {
            stream_failed.store(false, Ordering::Release);
            let mut processor = CpalCaptureProcessor {
                src_rate,
                src_channels,
                resampler: StatefulMonoResampler::new(src_rate, TARGET_SAMPLE_RATE),
                sink: sink.clone(),
                wake: Arc::clone(&wake),
                metrics: metrics.clone(),
                observed_cb_ms_bits: Arc::clone(&observed_cb_ms_bits),
            };
            let err_metrics = metrics.clone();
            let err_failed = Arc::clone(&stream_failed);
            let err_wake = Arc::clone(&wake);
            let err_fn = move |err: cpal::StreamError| {
                handle_cpal_stream_error(
                    "input",
                    &err,
                    &err_failed,
                    &err_wake,
                    err_metrics.as_deref(),
                );
            };

            let stream = match sample_format {
                SampleFormat::F32 => device.build_input_stream(
                    cfg,
                    move |data: &[f32], _| {
                        processor.process_chunk(data, |s| s);
                    },
                    err_fn,
                    None,
                ),
                SampleFormat::I16 => device.build_input_stream(
                    cfg,
                    move |data: &[i16], _| {
                        processor.process_chunk(data, |s| f32::from(s) / 32_768.0);
                    },
                    err_fn,
                    None,
                ),
                SampleFormat::U16 => device.build_input_stream(
                    cfg,
                    move |data: &[u16], _| {
                        processor.process_chunk(data, |s| (f32::from(s) - 32_768.0) / 32_768.0);
                    },
                    err_fn,
                    None,
                ),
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
            ring,
            wake,
            observed_cb_ms_bits,
            stream_failed,
        })
    }

    /// Returns `true` if the underlying audio backend reported a stream error
    /// (for example, device hot-unplug on Windows/macOS).
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.stream_failed.load(Ordering::Acquire)
    }

    /// Pops a full `out.len()` frame from the SPSC ring if available.
    #[must_use]
    pub fn pop_frame(&self, out: &mut [i16]) -> bool {
        if out.is_empty() || self.ring.len() < out.len() {
            return false;
        }
        self.ring.pop_slice(out) == out.len()
    }

    /// Consumer-side reset of buffered capture samples.
    pub fn clear_pending(&self) {
        self.ring.clear();
    }

    /// Waits up to `timeout` for newly captured samples or a teardown wakeup.
    #[must_use]
    pub fn wait_for_frame(&self, timeout: Duration) -> bool {
        self.wake.wait_timeout(timeout)
    }

    /// Wakes any thread blocked in [`wait_for_frame`](Self::wait_for_frame).
    pub fn notify_wake(&self) {
        self.wake.notify_blocking();
    }

    /// Returns a cloned handle to the underlying wake signal.
    #[must_use]
    pub fn wake_signal(&self) -> Arc<AudioWakeSignal> {
        Arc::clone(&self.wake)
    }

    /// Approximate number of pending 48 kHz mono samples in the SPSC ring.
    #[must_use]
    pub fn pending_samples(&self) -> usize {
        self.ring.len()
    }

    /// Approximate queued capture duration in milliseconds.
    #[must_use]
    pub fn queued_ms(&self) -> f32 {
        (self.ring.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32
    }

    /// Most recently observed hardware callback duration in milliseconds, if measured.
    #[must_use]
    pub fn observed_callback_ms(&self) -> Option<f32> {
        AudioIoMetrics::load_opt_ms(&self.observed_cb_ms_bits)
    }
}

impl Drop for AudioInputStream {
    fn drop(&mut self) {
        self.wake.notify_blocking();
    }
}

fn handle_cpal_stream_error(
    kind: &'static str,
    err: &dyn std::fmt::Display,
    stream_failed: &AtomicBool,
    wake: &AudioWakeSignal,
    metrics: Option<&AudioIoMetrics>,
) {
    if let Some(m) = metrics {
        m.audio_backend_errors.fetch_add(1, Ordering::Relaxed);
    }
    if !stream_failed.swap(true, Ordering::AcqRel) {
        tracing::warn!("cpal {kind} stream error (marking stream failed): {err}");
    }
    wake.notify_rt();
}

fn effective_cpal_target_and_max_ms(
    used_default_buffer: bool,
    observed_cb_ms: Option<f32>,
) -> (f32, f32) {
    let headroom_ms = if used_default_buffer { 10.0 } else { 5.0 };
    let target_ms = observed_cb_ms.map_or(PLAYOUT_TARGET_MS, |cb| {
        PLAYOUT_TARGET_MS.max(cb + headroom_ms)
    });
    let max_ms = PLAYOUT_MAX_MS.max(target_ms + 30.0);
    (target_ms, max_ms)
}

enum OutputStreamInner {
    #[cfg(target_os = "linux")]
    Pulse {
        _stream: crate::pulse_linux::PulsePlaybackStream,
        ring: Arc<SpscRingI16>,
        target_samples: usize,
        resampler: StatefulMonoResampler,
        drift: PlayoutDriftController,
        last_push_at: Option<Instant>,
        in_f32_scratch: Vec<f32>,
        resampled_f32_scratch: Vec<f32>,
        out_i16_scratch: Vec<i16>,
        metrics: Option<Arc<AudioIoMetrics>>,
    },
    Cpal {
        _stream: cpal::Stream,
        ring: Arc<SpscRingF32>,
        dst_rate: u32,
        dst_channels: usize,
        used_default_buffer: bool,
        resampler: StatefulMonoResampler,
        drift: PlayoutDriftController,
        last_push_at: Option<Instant>,
        in_f32_scratch: Vec<f32>,
        resampled_f32_scratch: Vec<f32>,
        interleaved_scratch: Vec<f32>,
        metrics: Option<Arc<AudioIoMetrics>>,
    },
}

/// Active playout stream accepting 48 kHz mono `i16` frames (PulseAudio on Linux with `cpal` fallback).
pub struct AudioOutputStream {
    inner: OutputStreamInner,
    wake: Arc<AudioWakeSignal>,
    observed_cb_ms_bits: Arc<AtomicU32>,
    stream_failed: Arc<AtomicBool>,
}

impl AudioOutputStream {
    /// Open and start a playout stream, confirming stream readiness before returning.
    pub fn open(
        device_id: Option<&str>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        Self::open_with_wake(device_id, None, metrics)
    }

    /// Open and start a playout stream with an optional shared [`AudioWakeSignal`].
    pub fn open_with_wake(
        device_id: Option<&str>,
        wake: Option<Arc<AudioWakeSignal>>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let wake = wake.unwrap_or_else(|| Arc::new(AudioWakeSignal::new()));
        let observed_cb_ms_bits = Arc::new(AtomicU32::new(f32::NAN.to_bits()));
        let stream_failed = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "linux")]
        {
            // PulseAudio holds ~20 ms (`tlength = 1920`, `prebuf = 960`, `minreq = 960`),
            // so keep the SW ring tight at 15 ms target / 50 ms max.
            let target_samples =
                playout_samples_for_ms(TARGET_SAMPLE_RATE, 1, PLAYOUT_TARGET_MS.ceil() as usize);
            let max_samples = FRAME_SAMPLES_10MS * 5;
            let ring = Arc::new(SpscRingI16::with_capacity(max_samples));
            let ring_cb = Arc::clone(&ring);
            let wake_cb = Arc::clone(&wake);
            let metrics_cb = metrics.clone();
            let cb_ms_bits = Arc::clone(&observed_cb_ms_bits);
            let mut smoother = PlayoutUnderrunSmoother::new(TARGET_SAMPLE_RATE, 1);

            let primary = crate::pulse_linux::PulsePlaybackStream::start_with_wake(
                device_id,
                Some(Arc::clone(&wake)),
                move |buf: &mut [i16]| {
                    let underrun_counter =
                        metrics_cb.as_deref().map(|m| &m.playout_underrun_events);
                    smoother.fill_i16_spsc(&ring_cb, buf, underrun_counter);
                    wake_cb.notify_rt();
                    if !buf.is_empty() {
                        let cb_ms = (buf.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                        AudioIoMetrics::store_opt_ms(&cb_ms_bits, cb_ms);
                        if let Some(m) = metrics_cb.as_ref() {
                            AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
                            let q_ms = (ring_cb.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                            AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                        }
                    }
                },
            );
            open_stream_with_fallback(
                primary.map(|stream| Self {
                    inner: OutputStreamInner::Pulse {
                        _stream: stream,
                        ring,
                        target_samples,
                        resampler: StatefulMonoResampler::new(
                            TARGET_SAMPLE_RATE,
                            TARGET_SAMPLE_RATE,
                        ),
                        drift: PlayoutDriftController::new(f64::from(PLAYOUT_TARGET_MS)),
                        last_push_at: None,
                        in_f32_scratch: Vec::with_capacity(FRAME_SAMPLES_10MS),
                        resampled_f32_scratch: Vec::with_capacity(FRAME_SAMPLES_10MS + 16),
                        out_i16_scratch: Vec::with_capacity(FRAME_SAMPLES_10MS + 16),
                        metrics: metrics.clone(),
                    },
                    wake: Arc::clone(&wake),
                    observed_cb_ms_bits: Arc::clone(&observed_cb_ms_bits),
                    stream_failed: Arc::clone(&stream_failed),
                }),
                |err| matches!(err, crate::pulse_linux::PulseError::Unavailable(_)),
                MediaEngineError::from,
                || Self::open_cpal(device_id, wake, observed_cb_ms_bits, stream_failed, metrics),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::open_cpal(device_id, wake, observed_cb_ms_bits, stream_failed, metrics)
        }
    }

    fn open_cpal(
        device_id: Option<&str>,
        wake: Arc<AudioWakeSignal>,
        observed_cb_ms_bits: Arc<AtomicU32>,
        stream_failed: Arc<AtomicBool>,
        metrics: Option<Arc<AudioIoMetrics>>,
    ) -> Result<Self, MediaEngineError> {
        let device = resolve_output_device(device_id)?;
        let supported = device.default_output_config().map_err(|err| {
            MediaEngineError::Unavailable(format!("failed to query default output config: {err}"))
        })?;
        let (config, sample_format) = preferred_stream_config(supported);
        let dst_rate = config.sample_rate.0;
        let dst_channels = usize::from(config.channels).max(1);
        // Always allocate the CPAL playout ring with `PLAYOUT_DEFAULT_RING_CAP_MS` (120 ms)
        // before attempting `BufferSize::Fixed`: if WASAPI or another backend falls back to
        // `BufferSize::Default`, the logical ceiling is still enforced by
        // `effective_cpal_target_and_max_ms` without truncating headroom to 50 ms.
        let ring_cap = cpal_playout_ring_capacity(dst_rate, dst_channels);
        let ring = Arc::new(SpscRingF32::with_capacity(ring_cap));

        let (stream, actual_buf_size) = open_cpal_stream_with_buffer_fallback(&config, |cfg| {
            stream_failed.store(false, Ordering::Release);
            let ring_cb = Arc::clone(&ring);
            let wake_cb = Arc::clone(&wake);
            let metrics_cb = metrics.clone();
            let cb_ms_bits = Arc::clone(&observed_cb_ms_bits);
            let err_metrics = metrics.clone();
            let err_failed = Arc::clone(&stream_failed);
            let err_wake = Arc::clone(&wake);
            let err_fn = move |err: cpal::StreamError| {
                handle_cpal_stream_error(
                    "output",
                    &err,
                    &err_failed,
                    &err_wake,
                    err_metrics.as_deref(),
                );
            };

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let mut smoother = PlayoutUnderrunSmoother::new(dst_rate, dst_channels);
                    device.build_output_stream(
                        cfg,
                        move |data: &mut [f32], _| {
                            let underrun_counter =
                                metrics_cb.as_deref().map(|m| &m.playout_underrun_events);
                            smoother.fill_f32_spsc(&ring_cb, data, underrun_counter);
                            wake_cb.notify_rt();
                            record_cpal_playout_cb_metrics(
                                data.len() / dst_channels,
                                dst_rate,
                                dst_channels,
                                ring_cb.len(),
                                &cb_ms_bits,
                                metrics_cb.as_deref(),
                            );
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
                            smoother.fill_i16_from_f32_spsc(&ring_cb, data, underrun_counter);
                            wake_cb.notify_rt();
                            record_cpal_playout_cb_metrics(
                                data.len() / dst_channels,
                                dst_rate,
                                dst_channels,
                                ring_cb.len(),
                                &cb_ms_bits,
                                metrics_cb.as_deref(),
                            );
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

        let used_default_buffer = matches!(actual_buf_size, BufferSize::Default);
        let resampler = StatefulMonoResampler::new(TARGET_SAMPLE_RATE, dst_rate);
        let est_out = resampler.max_output_len(FRAME_SAMPLES_10MS);

        Ok(Self {
            inner: OutputStreamInner::Cpal {
                _stream: stream,
                ring,
                dst_rate,
                dst_channels,
                used_default_buffer,
                resampler,
                drift: PlayoutDriftController::new(f64::from(PLAYOUT_TARGET_MS)),
                last_push_at: None,
                in_f32_scratch: Vec::with_capacity(FRAME_SAMPLES_10MS),
                resampled_f32_scratch: Vec::with_capacity(est_out),
                interleaved_scratch: Vec::with_capacity(est_out * dst_channels),
                metrics,
            },
            wake,
            observed_cb_ms_bits,
            stream_failed,
        })
    }

    /// Returns `true` if the underlying audio backend reported a stream error
    /// (for example, device hot-unplug on Windows/macOS).
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.stream_failed.load(Ordering::Acquire)
    }

    /// Returns true when the internal playout queue already holds at least the target latency
    /// (pacing signal, not an overflow).
    #[must_use]
    pub fn is_queue_full(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse {
                ring,
                target_samples,
                ..
            } => ring.len() >= *target_samples,
            OutputStreamInner::Cpal {
                ring,
                dst_rate,
                dst_channels,
                used_default_buffer,
                ..
            } => {
                let (target_ms, _) = effective_cpal_target_and_max_ms(
                    *used_default_buffer,
                    self.observed_callback_ms(),
                );
                let target_samples =
                    playout_samples_for_ms(*dst_rate, *dst_channels, target_ms.ceil() as usize);
                ring.len() >= target_samples
            }
        }
    }

    /// Waits up to `timeout` for playout space to free up or a teardown wakeup.
    #[must_use]
    pub fn wait_for_output_space(&self, timeout: Duration) -> bool {
        self.wake.wait_timeout(timeout)
    }

    /// Wakes any thread blocked in [`wait_for_output_space`](Self::wait_for_output_space).
    pub fn notify_wake(&self) {
        self.wake.notify_blocking();
    }

    /// Returns a cloned handle to the underlying wake signal.
    #[must_use]
    pub fn wake_signal(&self) -> Arc<AudioWakeSignal> {
        Arc::clone(&self.wake)
    }

    /// Approximate number of pending samples currently buffered for playout.
    #[must_use]
    pub fn pending_samples(&self) -> usize {
        match &self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse { ring, .. } => ring.len(),
            OutputStreamInner::Cpal { ring, .. } => ring.len(),
        }
    }

    /// Approximate queued playout duration in milliseconds.
    #[must_use]
    pub fn queued_ms(&self) -> f32 {
        match &self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse { ring, .. } => {
                (ring.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32
            }
            OutputStreamInner::Cpal {
                ring,
                dst_rate,
                dst_channels,
                ..
            } => {
                if *dst_rate == 0 || *dst_channels == 0 {
                    0.0
                } else {
                    (ring.len() as f32 * 1000.0) / (*dst_rate as f32 * *dst_channels as f32)
                }
            }
        }
    }

    /// Most recently observed hardware callback duration in milliseconds, if measured.
    #[must_use]
    pub fn observed_callback_ms(&self) -> Option<f32> {
        AudioIoMetrics::load_opt_ms(&self.observed_cb_ms_bits)
    }

    /// Enqueue a 48 kHz mono `i16` frame into the lock-free playout ring with clock-drift control.
    pub fn push_48k_mono(&mut self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let now = Instant::now();
        let observed_cb = AudioIoMetrics::load_opt_ms(&self.observed_cb_ms_bits);

        match &mut self.inner {
            #[cfg(target_os = "linux")]
            OutputStreamInner::Pulse {
                ring,
                resampler,
                drift,
                last_push_at,
                in_f32_scratch,
                resampled_f32_scratch,
                out_i16_scratch,
                metrics,
                ..
            } => {
                let dt_ms = last_push_at.map_or(10.0, |prev| {
                    now.saturating_duration_since(prev).as_secs_f64() * 1000.0
                });
                *last_push_at = Some(now);
                let fill_ms = (ring.len() as f64 * 1000.0) / f64::from(TARGET_SAMPLE_RATE);
                let rate_adjust = drift.update(fill_ms, dt_ms);
                resampler.set_rate_adjust(rate_adjust);

                // Always feed `resampler.process` even at `rate_adjust == 1.0` so sample
                // history and fractional phase stay continuous across `1.0 <-> 0.998` transitions.
                in_f32_scratch.clear();
                in_f32_scratch.extend(samples.iter().map(|&s| f32::from(s) / 32_768.0));
                resampled_f32_scratch.clear();
                resampler.process(in_f32_scratch, resampled_f32_scratch);
                out_i16_scratch.clear();
                out_i16_scratch.extend(resampled_f32_scratch.iter().map(|&s| f32_to_i16(s)));
                let push_slice = out_i16_scratch.as_slice();

                let res = ring.push_slice_lossy(push_slice);
                if let Some(m) = metrics.as_ref() {
                    if res.overflowed() {
                        m.playout_overflow_events.fetch_add(1, Ordering::Relaxed);
                        m.playout_dropped_samples
                            .fetch_add(res.dropped as u64, Ordering::Relaxed);
                    }
                    let q_ms = (ring.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                    AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                }
            }
            OutputStreamInner::Cpal {
                ring,
                dst_rate,
                dst_channels,
                used_default_buffer,
                resampler,
                drift,
                last_push_at,
                in_f32_scratch,
                resampled_f32_scratch,
                interleaved_scratch,
                metrics,
                ..
            } => {
                let (target_ms, max_ms) =
                    effective_cpal_target_and_max_ms(*used_default_buffer, observed_cb);
                drift.set_target_fill_ms(f64::from(target_ms));

                let dt_ms = last_push_at.map_or(10.0, |prev| {
                    now.saturating_duration_since(prev).as_secs_f64() * 1000.0
                });
                *last_push_at = Some(now);
                let fill_ms = if *dst_rate > 0 && *dst_channels > 0 {
                    (ring.len() as f64 * 1000.0) / (f64::from(*dst_rate) * (*dst_channels as f64))
                } else {
                    0.0
                };
                let rate_adjust = drift.update(fill_ms, dt_ms);
                resampler.set_rate_adjust(rate_adjust);

                in_f32_scratch.clear();
                in_f32_scratch.extend(samples.iter().map(|&s| f32::from(s) / 32_768.0));
                resampled_f32_scratch.clear();
                resampler.process(in_f32_scratch, resampled_f32_scratch);

                let ch = (*dst_channels).max(1);
                interleaved_scratch.clear();
                interleaved_scratch.reserve(resampled_f32_scratch.len() * ch);
                for &s in resampled_f32_scratch.iter() {
                    for _ in 0..ch {
                        interleaved_scratch.push(s);
                    }
                }

                let raw_max = playout_samples_for_ms(*dst_rate, ch, max_ms.ceil() as usize);
                let max_aligned = ((raw_max / ch) * ch).min(ring.capacity());
                let cur_len = ring.len();
                let budget = (max_aligned.saturating_sub(cur_len) / ch) * ch;
                let to_push = interleaved_scratch.len().min(budget);
                let res = ring.push_slice_lossy(&interleaved_scratch[..to_push]);
                let total_dropped = res
                    .dropped
                    .saturating_add(interleaved_scratch.len().saturating_sub(to_push));

                if let Some(m) = metrics.as_ref() {
                    if total_dropped > 0 {
                        m.playout_overflow_events.fetch_add(1, Ordering::Relaxed);
                        m.playout_dropped_samples
                            .fetch_add(total_dropped as u64, Ordering::Relaxed);
                    }
                    if *dst_rate > 0 {
                        let q_ms = (ring.len() as f32 * 1000.0) / (*dst_rate as f32 * ch as f32);
                        AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
                    }
                }
            }
        }
    }
}

impl Drop for AudioOutputStream {
    fn drop(&mut self) {
        self.wake.notify_blocking();
    }
}

fn cpal_playout_ring_capacity(dst_rate: u32, dst_channels: usize) -> usize {
    let ch = dst_channels.max(1);
    let raw_cap = playout_samples_for_ms(dst_rate, ch, PLAYOUT_DEFAULT_RING_CAP_MS);
    (raw_cap / ch).max(1) * ch
}

fn record_cpal_playout_cb_metrics(
    frames: usize,
    dst_rate: u32,
    dst_channels: usize,
    ring_len: usize,
    cb_ms_bits: &AtomicU32,
    metrics: Option<&AudioIoMetrics>,
) {
    if frames > 0 && dst_rate > 0 {
        let cb_ms = (frames as f32 * 1000.0) / dst_rate as f32;
        AudioIoMetrics::store_opt_ms(cb_ms_bits, cb_ms);
        if let Some(m) = metrics {
            AudioIoMetrics::store_opt_ms(&m.actual_callback_ms_bits, cb_ms);
        }
    }
    if let Some(m) = metrics
        && dst_rate > 0
        && dst_channels > 0
    {
        let q_ms = (ring_len as f32 * 1000.0) / (dst_rate as f32 * dst_channels as f32);
        AudioIoMetrics::store_opt_ms(&m.playout_queue_ms_bits, q_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_cpal_floor_raises_target_for_large_default_callbacks() {
        // Fixed buffer adapts to large observed callbacks with 5 ms headroom.
        assert_eq!(
            effective_cpal_target_and_max_ms(false, Some(30.0)),
            (35.0, 65.0)
        );
        // Default buffer with small callback stays at 15 ms / 50 ms.
        assert_eq!(
            effective_cpal_target_and_max_ms(true, Some(5.0)),
            (15.0, 50.0)
        );
        // Default buffer with 10 ms callback raises target to 20 ms while max stays 50 ms.
        assert_eq!(
            effective_cpal_target_and_max_ms(true, Some(10.0)),
            (20.0, 50.0)
        );
        // Default buffer with 25 ms callback raises target to 35 ms and max to 65 ms.
        assert_eq!(
            effective_cpal_target_and_max_ms(true, Some(25.0)),
            (35.0, 65.0)
        );
    }

    #[test]
    fn fixed_buffer_adapts_target_and_max_for_large_observed_callbacks() {
        assert_eq!(effective_cpal_target_and_max_ms(false, None), (15.0, 50.0));
        assert_eq!(
            effective_cpal_target_and_max_ms(false, Some(10.0)),
            (15.0, 50.0)
        );
        let (target_ms, max_ms) = effective_cpal_target_and_max_ms(false, Some(20.0));
        assert!(
            target_ms >= 25.0,
            "expected fixed-buffer target >= 25.0 ms for 20 ms callback, got {target_ms}"
        );
        assert!(
            max_ms > target_ms,
            "expected max_ms ({max_ms}) > target_ms ({target_ms})"
        );
        assert_eq!((target_ms, max_ms), (25.0, 55.0));
    }

    #[test]
    fn cpal_stream_error_marks_failed_wakes_and_counts_metrics() {
        let stream_failed = AtomicBool::new(false);
        let wake = AudioWakeSignal::new();
        let metrics = AudioIoMetrics::new();

        handle_cpal_stream_error(
            "output",
            &"device invalidated",
            &stream_failed,
            &wake,
            Some(&metrics),
        );
        assert!(stream_failed.load(Ordering::Acquire));
        assert!(wake.wait_timeout(Duration::ZERO));
        assert_eq!(metrics.audio_backend_errors.load(Ordering::Relaxed), 1);

        handle_cpal_stream_error(
            "output",
            &"device invalidated again",
            &stream_failed,
            &wake,
            Some(&metrics),
        );
        assert!(stream_failed.load(Ordering::Acquire));
        assert!(wake.wait_timeout(Duration::ZERO));
        assert_eq!(metrics.audio_backend_errors.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn cpal_playout_ring_capacity_preserves_headroom_after_default_buffer_fallback() {
        let dst_rate = 48_000;
        let dst_channels = 2;
        let ring_cap = cpal_playout_ring_capacity(dst_rate, dst_channels);
        assert_eq!(ring_cap % dst_channels, 0);

        // Even when WASAPI falls back from `BufferSize::Fixed` to `BufferSize::Default`
        // with large 25 ms or 40 ms callbacks, `ring_cap` must not truncate `max_ms`.
        for cb_ms in [10.0_f32, 25.0, 40.0, 60.0] {
            let (target_ms, max_ms) = effective_cpal_target_and_max_ms(true, Some(cb_ms));
            let needed = playout_samples_for_ms(dst_rate, dst_channels, max_ms.ceil() as usize);
            assert!(
                ring_cap >= needed,
                "cb_ms={cb_ms}: ring_cap={ring_cap} < needed={needed} (target={target_ms}, max={max_ms})"
            );
        }
    }
}
