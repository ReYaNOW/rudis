//! Non-blocking audio capture/playout thread spawning and generation-tracked switching
//! for `rudis-media-worker`.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::id::TrackSid;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::native::apm::AudioProcessingModule;
use rudis_core::traits::{DeviceId, VoiceMode};
use rudis_rtc::audio::{
    AudioInputStream, AudioIoMetrics, AudioOutputStream, AudioWakeSignal, CROSSFADE_FRAMES_48K,
    FRAME_SAMPLES_10MS, GateEnvelopeTarget, PeakLimiter, SmoothGateEnvelope, TARGET_SAMPLE_RATE,
    VoiceGate, VoiceGateOutput, VoiceNoiseSuppressor, VoiceProcessingConfig, clamp_peer_gain,
    compute_rms_and_db, fill_synthetic_tone_pcm, push_bounded_soft_drop,
};
use rudis_rtc::ipc::{SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, WorkerEvent};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    ActiveCall, DEFAULT_APM_STREAM_DELAY_MS, MAX_CAPTURE_PENDING_SAMPLES, MAX_MIXER_BUFFER_SAMPLES,
    MIC_LEVEL_EMIT_INTERVAL, STREAM_READY_TIMEOUT, SYNTHETIC_TONE_AMPLITUDE,
    SYNTHETIC_TONE_FREQ_HZ, TARGET_MIXER_BUFFER_SAMPLES, emit_event,
};

const AEC_DELAY_MIN_MS: i32 = 10;
const AEC_DELAY_MAX_MS: i32 = 250;
const AEC_DELAY_HYSTERESIS_MS: i32 = 5;
const AEC_DELAY_EMA_ALPHA: f32 = 0.1;
const DEFAULT_HW_CALLBACK_MS: f32 = 10.0;
const STREAM_RECOVERY_BACKOFF_MS: [u64; 4] = [200, 500, 1000, 2000];
/// Minimum consecutive closed-VAD 10 ms frames (1.5 s) before VAD-aware FastEnhancer-M
/// silence bypass may engage for room noise above `-60 dBFS`.
const VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES: u32 = 150;
/// Minimum consecutive quiet 10 ms frames (500 ms) below the VAD-aware silence bypass
/// threshold before entering or re-entering bypass (matches `SILENCE_HOLD_FRAMES`).
const VAD_SILENCE_BYPASS_HOLD_FRAMES: u32 = 50;
/// Upper ceiling (dBFS) for VAD-aware FastEnhancer-M silence bypass.
const VAD_SILENCE_BYPASS_MAX_DB: f32 = -52.0;
/// Safety margin (dB) below the configured VAD threshold for VAD-aware silence bypass.
const VAD_SILENCE_BYPASS_MARGIN_DB: f32 = 10.0;
/// Number of 10 ms pre-roll frames (20 ms) buffered during VAD-aware silence bypass
/// to warm up FastEnhancer-M STFT/GRU state on speech onset.
const VAD_SILENCE_BYPASS_PREROLL_FRAMES: usize = 2;

/// Computes the RMS threshold (dBFS) below which VAD-aware FastEnhancer-M silence bypass
/// may engage once VAD has been continuously closed for [`VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES`].
fn vad_silence_bypass_threshold_db(vad_threshold_db: f32) -> f32 {
    if vad_threshold_db.is_finite() {
        VAD_SILENCE_BYPASS_MAX_DB.min(vad_threshold_db - VAD_SILENCE_BYPASS_MARGIN_DB)
    } else {
        VAD_SILENCE_BYPASS_MAX_DB
    }
}

struct VadSilenceBypassState {
    closed_frames: u32,
    quiet_frames: u32,
    bypassed: bool,
    preroll: [[i16; FRAME_SAMPLES_10MS]; VAD_SILENCE_BYPASS_PREROLL_FRAMES],
    preroll_write_idx: usize,
    preroll_len: usize,
}

impl VadSilenceBypassState {
    const fn new() -> Self {
        Self {
            closed_frames: 0,
            quiet_frames: 0,
            bypassed: false,
            preroll: [[0; FRAME_SAMPLES_10MS]; VAD_SILENCE_BYPASS_PREROLL_FRAMES],
            preroll_write_idx: 0,
            preroll_len: 0,
        }
    }

    fn reset(&mut self) {
        self.closed_frames = 0;
        self.quiet_frames = 0;
        self.bypassed = false;
        self.preroll_write_idx = 0;
        self.preroll_len = 0;
    }

    fn push_preroll(&mut self, frame: &[i16; FRAME_SAMPLES_10MS]) {
        self.preroll[self.preroll_write_idx] = *frame;
        self.preroll_write_idx = (self.preroll_write_idx + 1) % VAD_SILENCE_BYPASS_PREROLL_FRAMES;
        if self.preroll_len < VAD_SILENCE_BYPASS_PREROLL_FRAMES {
            self.preroll_len += 1;
        }
    }

    fn take_preroll(
        &mut self,
    ) -> (
        [[i16; FRAME_SAMPLES_10MS]; VAD_SILENCE_BYPASS_PREROLL_FRAMES],
        usize,
    ) {
        let count = self.preroll_len.min(VAD_SILENCE_BYPASS_PREROLL_FRAMES);
        let frames = match count {
            0 => [[0; FRAME_SAMPLES_10MS]; VAD_SILENCE_BYPASS_PREROLL_FRAMES],
            1 => {
                let latest_idx = (self.preroll_write_idx + VAD_SILENCE_BYPASS_PREROLL_FRAMES - 1)
                    % VAD_SILENCE_BYPASS_PREROLL_FRAMES;
                [self.preroll[latest_idx], [0; FRAME_SAMPLES_10MS]]
            }
            _ => {
                let oldest_idx = self.preroll_write_idx;
                let newest_idx = (self.preroll_write_idx + 1) % VAD_SILENCE_BYPASS_PREROLL_FRAMES;
                [self.preroll[oldest_idx], self.preroll[newest_idx]]
            }
        };
        self.preroll_write_idx = 0;
        self.preroll_len = 0;
        (frames, count)
    }

    /// Processes a post-APM 10 ms frame through `noise_suppressor`, applying VAD-aware
    /// silence bypass in `VoiceMode::Vad` once VAD has been continuously closed for >= 1.5 s
    /// and the frame RMS has stayed below `min(-52.0, vad_threshold_db - 10.0)` for at least
    /// [`VAD_SILENCE_BYPASS_HOLD_FRAMES`].
    fn process_frame(
        &mut self,
        frame_10ms: &mut [i16; FRAME_SAMPLES_10MS],
        voice_mode: Option<VoiceMode>,
        noise_suppressor: &mut VoiceNoiseSuppressor,
    ) {
        if !noise_suppressor.mode().uses_neural() {
            self.reset();
            let _ = noise_suppressor.process_10ms_with_silence_bypass(frame_10ms);
            return;
        }

        let vad_bypass_eligible = match voice_mode {
            Some(VoiceMode::Vad { threshold_db }) => {
                let (_, db) = compute_rms_and_db(frame_10ms);
                if db < vad_silence_bypass_threshold_db(threshold_db) {
                    let eligible = self.closed_frames >= VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES
                        && (self.bypassed || self.quiet_frames >= VAD_SILENCE_BYPASS_HOLD_FRAMES);
                    self.quiet_frames = self.quiet_frames.saturating_add(1);
                    eligible
                } else {
                    self.quiet_frames = 0;
                    false
                }
            }
            _ => {
                self.closed_frames = 0;
                self.quiet_frames = 0;
                false
            }
        };

        if vad_bypass_eligible {
            self.push_preroll(frame_10ms);
            self.bypassed = true;
            frame_10ms.fill(0);
            return;
        }

        if self.bypassed {
            self.bypassed = false;
            self.closed_frames = 0;
            self.quiet_frames = 0;
            let (mut preroll, preroll_count) = self.take_preroll();
            for pre_frame in &mut preroll[..preroll_count] {
                noise_suppressor.process_10ms(pre_frame);
            }
        }

        let _ = noise_suppressor.process_10ms_with_silence_bypass(frame_10ms);
    }

    fn record_gate_outcome(&mut self, voice_mode: Option<VoiceMode>, transmitting: bool) {
        if matches!(voice_mode, Some(VoiceMode::Vad { .. })) && !transmitting {
            self.closed_frames = self.closed_frames.saturating_add(1);
        } else {
            self.closed_frames = 0;
        }
    }
}

fn stream_recovery_backoff(attempt: usize) -> Duration {
    let idx = attempt.min(STREAM_RECOVERY_BACKOFF_MS.len().saturating_sub(1));
    Duration::from_millis(STREAM_RECOVERY_BACKOFF_MS[idx])
}

fn stream_recovery_device(preferred_device: Option<&str>, attempt: usize) -> Option<&str> {
    if attempt == 0 { preferred_device } else { None }
}

fn wait_recovery_backoff(
    duration: Duration,
    stop_flag: &AtomicBool,
    wake: &AudioWakeSignal,
) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        if remaining.is_zero() {
            return true;
        }
        let _ = wake.wait_timeout(remaining);
    }
}

fn reopen_failed_audio_stream<T, E, F>(
    kind: &'static str,
    preferred_device: Option<&str>,
    stop_flag: &AtomicBool,
    wake: &AudioWakeSignal,
    mut open_fn: F,
) -> Option<T>
where
    E: std::fmt::Display,
    F: FnMut(Option<&str>) -> Result<T, E>,
{
    reopen_failed_audio_stream_with_wait(
        kind,
        preferred_device,
        stop_flag,
        |backoff| wait_recovery_backoff(backoff, stop_flag, wake),
        &mut open_fn,
    )
}

fn reopen_failed_audio_stream_with_wait<T, E, W, F>(
    kind: &'static str,
    preferred_device: Option<&str>,
    stop_flag: &AtomicBool,
    mut wait_fn: W,
    mut open_fn: F,
) -> Option<T>
where
    E: std::fmt::Display,
    W: FnMut(Duration) -> bool,
    F: FnMut(Option<&str>) -> Result<T, E>,
{
    tracing::warn!(
        "audio {kind} stream failed (device={:?}); attempting recovery",
        preferred_device
    );
    let mut attempt = 0usize;
    while !stop_flag.load(Ordering::Acquire) {
        let backoff = stream_recovery_backoff(attempt);
        if !wait_fn(backoff) || stop_flag.load(Ordering::Acquire) {
            return None;
        }
        let target_device = stream_recovery_device(preferred_device, attempt);
        match open_fn(target_device) {
            Ok(stream) => {
                tracing::info!(
                    "audio {kind} stream recovered on attempt {} (device={:?})",
                    attempt + 1,
                    target_device
                );
                return Some(stream);
            }
            Err(err) => {
                tracing::warn!(
                    "audio {kind} stream recovery attempt {} failed (device={:?}): {err}",
                    attempt + 1,
                    target_device
                );
                attempt = attempt.saturating_add(1);
            }
        }
    }
    None
}

#[inline]
fn f32_norm_to_i16(x: f32) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

pub(super) struct PeerAudioQueue {
    pub(super) samples: VecDeque<i16>,
    pub(super) current_gain: f32,
}

impl PeerAudioQueue {
    pub(super) fn with_gain(gain: f32) -> Self {
        Self {
            samples: VecDeque::new(),
            current_gain: clamp_peer_gain(gain),
        }
    }

    #[cfg(test)]
    pub(super) fn from_samples(samples: VecDeque<i16>) -> Self {
        Self {
            samples,
            current_gain: 1.0,
        }
    }
}

impl Default for PeerAudioQueue {
    fn default() -> Self {
        Self::with_gain(1.0)
    }
}

const ADAPTIVE_MIXER_MIN_FRAMES: usize = TARGET_MIXER_BUFFER_SAMPLES / FRAME_SAMPLES_10MS;
const ADAPTIVE_MIXER_MAX_FRAMES: usize = 4;
const ADAPTIVE_MIXER_UNDERRUN_WINDOW: Duration = Duration::from_secs(5);
const ADAPTIVE_MIXER_UNDERRUN_THRESHOLD: usize = 3;
const ADAPTIVE_MIXER_STEP_UP_COOLDOWN: Duration = Duration::from_secs(4);
const ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS: u32 = 3_000;

/// Zero-allocation adaptive target buffer controller for the RX playout mixer.
///
/// Starts at `min_frames` (20 ms) to preserve low latency on wired/stable links, steps up
/// by 10 ms (up to 40 ms) when >= 3 playout underruns occur within a sliding 5 s window
/// (with a step-up cooldown), and steps back down by 10 ms after 30 s of clean active playout.
pub(super) struct AdaptiveMixerBuffer {
    min_frames: usize,
    max_frames: usize,
    current_frames: usize,
    underrun_times: [Option<Instant>; ADAPTIVE_MIXER_UNDERRUN_THRESHOLD],
    underrun_write_idx: usize,
    last_step_up: Option<Instant>,
    clean_active_ticks: u32,
}

impl AdaptiveMixerBuffer {
    pub(super) fn new() -> Self {
        let max_allowed = (MAX_MIXER_BUFFER_SAMPLES / FRAME_SAMPLES_10MS).max(1);
        let min_frames = ADAPTIVE_MIXER_MIN_FRAMES.clamp(1, max_allowed);
        let max_frames = ADAPTIVE_MIXER_MAX_FRAMES.clamp(min_frames, max_allowed);
        Self {
            min_frames,
            max_frames,
            current_frames: min_frames,
            underrun_times: [None; ADAPTIVE_MIXER_UNDERRUN_THRESHOLD],
            underrun_write_idx: 0,
            last_step_up: None,
            clean_active_ticks: 0,
        }
    }

    pub(super) fn target_frames(&self) -> usize {
        self.current_frames
    }

    pub(super) fn target_samples(&self) -> usize {
        self.target_frames()
            .saturating_mul(FRAME_SAMPLES_10MS)
            .min(MAX_MIXER_BUFFER_SAMPLES)
    }

    pub(super) fn record_underrun(&mut self, now: Instant) -> bool {
        self.clean_active_ticks = 0;
        self.underrun_times[self.underrun_write_idx] = Some(now);
        self.underrun_write_idx = (self.underrun_write_idx + 1) % ADAPTIVE_MIXER_UNDERRUN_THRESHOLD;

        let recent_count = self
            .underrun_times
            .iter()
            .flatten()
            .filter(|&&ts| now.saturating_duration_since(ts) <= ADAPTIVE_MIXER_UNDERRUN_WINDOW)
            .count();

        if recent_count < ADAPTIVE_MIXER_UNDERRUN_THRESHOLD {
            return false;
        }

        let cooldown_elapsed = self.last_step_up.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= ADAPTIVE_MIXER_STEP_UP_COOLDOWN
        });
        if !cooldown_elapsed || self.current_frames >= self.max_frames {
            return false;
        }

        self.current_frames += 1;
        self.last_step_up = Some(now);
        self.underrun_times = [None; ADAPTIVE_MIXER_UNDERRUN_THRESHOLD];
        self.underrun_write_idx = 0;
        tracing::debug!(
            target_frames = self.current_frames,
            target_ms = self.current_frames * 10,
            "adaptive mixer buffer stepped up after underruns"
        );
        true
    }

    pub(super) fn record_underruns(&mut self, now: Instant, count: u64) -> bool {
        let clamped = count.min(ADAPTIVE_MIXER_UNDERRUN_THRESHOLD as u64);
        let mut stepped_up = false;
        for _ in 0..clamped {
            if self.record_underrun(now) {
                stepped_up = true;
            }
        }
        stepped_up
    }

    pub(super) fn on_active_playout_tick(&mut self) -> bool {
        if self.current_frames <= self.min_frames {
            self.clean_active_ticks = 0;
            return false;
        }
        self.clean_active_ticks = self.clean_active_ticks.saturating_add(1);
        if self.clean_active_ticks < ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS {
            return false;
        }
        self.current_frames = self.current_frames.saturating_sub(1).max(self.min_frames);
        self.clean_active_ticks = 0;
        tracing::debug!(
            target_frames = self.current_frames,
            target_ms = self.current_frames * 10,
            "adaptive mixer buffer stepped down after clean playout"
        );
        true
    }

    pub(super) fn reset(&mut self) {
        self.current_frames = self.min_frames;
        self.underrun_times = [None; ADAPTIVE_MIXER_UNDERRUN_THRESHOLD];
        self.underrun_write_idx = 0;
        self.last_step_up = None;
        self.clean_active_ticks = 0;
    }
}

impl Default for AdaptiveMixerBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub(super) struct RxMixerState {
    pub(super) peer_volumes: HashMap<Uuid, f32>,
    pub(super) screen_volumes: HashMap<Uuid, f32>,
    pub(super) voice_queues: HashMap<(Uuid, TrackSid), PeerAudioQueue>,
    pub(super) screen_audio_queues: HashMap<(Uuid, TrackSid), PeerAudioQueue>,
    pub(super) adaptive_buffer: AdaptiveMixerBuffer,
    #[cfg(test)]
    pub(super) last_mixed_playout_frame: Option<Vec<i16>>,
}

/// Shared audio control & DSP state with lock-free atomics and 3 independent mutexes.
///
/// Invariant: never lock more than one of `voice_gate`, `apm`, or `rx_mixer` at the same time.
pub(super) struct SharedAudioState {
    mic_muted: AtomicBool,
    deafened: AtomicBool,
    input_gain_bits: AtomicU32,
    master_output_volume_bits: AtomicU32,
    voice_processing_packed: AtomicU32,
    apm_applied_vp_packed: AtomicU32,
    apm_applied_ns: AtomicBool,
    aec_delay_ms: AtomicI32,
    capture_queued_ms_bits: AtomicU32,
    playout_queued_ms_bits: AtomicU32,
    hw_cb_ms_bits: AtomicU32,
    pub(super) voice_gate: Mutex<VoiceGate>,
    pub(super) apm: Mutex<AudioProcessingModule>,
    pub(super) rx_mixer: Mutex<RxMixerState>,
    pub(super) rx_wake: Arc<AudioWakeSignal>,
    #[cfg(test)]
    pub(super) capture_frames_published: AtomicUsize,
}

impl SharedAudioState {
    pub(super) fn new(
        voice_mode: VoiceMode,
        mic_muted: bool,
        deafened: bool,
        input_gain: f32,
        master_output_volume: f32,
        ai_noise_suppression: bool,
    ) -> Self {
        let vp = VoiceProcessingConfig {
            noise_mode: if ai_noise_suppression {
                rudis_rtc::audio::NoiseSuppressionMode::FastEnhancer
            } else {
                rudis_rtc::audio::NoiseSuppressionMode::WebRtcClean
            },
            ..VoiceProcessingConfig::default()
        };
        let initial_apm_ns = vp.effective_apm_noise_suppression();
        let mut apm = AudioProcessingModule::new(
            true,
            vp.agc_enabled,
            vp.apm_high_pass_filter(),
            initial_apm_ns,
        );
        let _ = apm.set_stream_delay_ms(DEFAULT_APM_STREAM_DELAY_MS);
        Self {
            mic_muted: AtomicBool::new(mic_muted || deafened),
            deafened: AtomicBool::new(deafened),
            input_gain_bits: AtomicU32::new(clamp_peer_gain(input_gain).to_bits()),
            master_output_volume_bits: AtomicU32::new(
                clamp_peer_gain(master_output_volume).to_bits(),
            ),
            voice_processing_packed: AtomicU32::new(vp.pack_u32()),
            apm_applied_vp_packed: AtomicU32::new(vp.pack_u32()),
            apm_applied_ns: AtomicBool::new(initial_apm_ns),
            aec_delay_ms: AtomicI32::new(DEFAULT_APM_STREAM_DELAY_MS),
            capture_queued_ms_bits: AtomicU32::new(0.0_f32.to_bits()),
            playout_queued_ms_bits: AtomicU32::new(0.0_f32.to_bits()),
            hw_cb_ms_bits: AtomicU32::new(DEFAULT_HW_CALLBACK_MS.to_bits()),
            voice_gate: Mutex::new(VoiceGate::new(voice_mode)),
            apm: Mutex::new(apm),
            rx_mixer: Mutex::new(RxMixerState::default()),
            rx_wake: Arc::new(AudioWakeSignal::new()),
            #[cfg(test)]
            capture_frames_published: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub(super) fn mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Release);
    }

    #[inline]
    pub(super) fn deafened(&self) -> bool {
        self.deafened.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Release);
        if deafened {
            self.mic_muted.store(true, Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn input_gain(&self) -> f32 {
        f32::from_bits(self.input_gain_bits.load(Ordering::Acquire))
    }

    #[inline]
    fn apm_applied_vp(&self) -> VoiceProcessingConfig {
        VoiceProcessingConfig::unpack_u32(self.apm_applied_vp_packed.load(Ordering::Acquire))
    }

    #[inline]
    fn apm_applied_ns(&self) -> bool {
        self.apm_applied_ns.load(Ordering::Acquire)
    }

    #[inline]
    fn set_apm_applied(&self, vp: VoiceProcessingConfig, effective_ns: bool) {
        self.apm_applied_vp_packed
            .store(vp.pack_u32(), Ordering::Release);
        self.apm_applied_ns.store(effective_ns, Ordering::Release);
    }

    #[inline]
    pub(super) fn set_input_gain(&self, gain: f32) {
        self.input_gain_bits
            .store(clamp_peer_gain(gain).to_bits(), Ordering::Release);
    }

    #[inline]
    pub(super) fn master_output_volume(&self) -> f32 {
        f32::from_bits(self.master_output_volume_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_master_output_volume(&self, gain: f32) {
        self.master_output_volume_bits
            .store(clamp_peer_gain(gain).to_bits(), Ordering::Release);
    }

    #[inline]
    pub(super) fn voice_processing(&self) -> VoiceProcessingConfig {
        VoiceProcessingConfig::unpack_u32(self.voice_processing_packed.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_ai_noise_suppression(&self, enabled: bool) {
        let mut vp = self.voice_processing();
        vp.noise_mode = if enabled {
            rudis_rtc::audio::NoiseSuppressionMode::FastEnhancer
        } else {
            rudis_rtc::audio::NoiseSuppressionMode::WebRtcClean
        };
        self.voice_processing_packed
            .store(vp.pack_u32(), Ordering::Release);
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn set_voice_processing(&self, cfg: VoiceProcessingConfig) {
        self.voice_processing_packed
            .store(cfg.pack_u32(), Ordering::Release);
    }

    #[inline]
    pub(super) fn aec_delay_ms(&self) -> i32 {
        self.aec_delay_ms.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn set_aec_delay_ms(&self, delay_ms: i32) {
        self.aec_delay_ms.store(
            delay_ms.clamp(AEC_DELAY_MIN_MS, AEC_DELAY_MAX_MS),
            Ordering::Release,
        );
    }

    #[inline]
    pub(super) fn capture_queued_ms(&self) -> f32 {
        f32::from_bits(self.capture_queued_ms_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_capture_queued_ms(&self, ms: f32) {
        if ms.is_finite() {
            self.capture_queued_ms_bits
                .store(ms.max(0.0).to_bits(), Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn playout_queued_ms(&self) -> f32 {
        f32::from_bits(self.playout_queued_ms_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_playout_queued_ms(&self, ms: f32) {
        if ms.is_finite() {
            self.playout_queued_ms_bits
                .store(ms.max(0.0).to_bits(), Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn hw_cb_ms(&self) -> f32 {
        f32::from_bits(self.hw_cb_ms_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_hw_cb_ms(&self, ms: f32) {
        if ms.is_finite() && ms > 0.0 {
            self.hw_cb_ms_bits.store(ms.to_bits(), Ordering::Release);
        }
    }
}

pub(super) struct PlayoutMixerScratch {
    pub(super) accum: [f32; FRAME_SAMPLES_10MS],
    pub(super) mixed_10ms: [i16; FRAME_SAMPLES_10MS],
    pub(super) current_master_gain: f32,
    pub(super) limiter: PeakLimiter,
}

impl PlayoutMixerScratch {
    pub(super) fn new(initial_master_gain: f32) -> Self {
        Self {
            accum: [0.0; FRAME_SAMPLES_10MS],
            mixed_10ms: [0; FRAME_SAMPLES_10MS],
            current_master_gain: clamp_peer_gain(initial_master_gain),
            limiter: PeakLimiter::new(TARGET_SAMPLE_RATE),
        }
    }
}

struct AecDelayTracker {
    ema_ms: f32,
    applied_delay_ms: i32,
}

impl AecDelayTracker {
    fn new(initial_delay_ms: i32) -> Self {
        let clamped = initial_delay_ms.clamp(AEC_DELAY_MIN_MS, AEC_DELAY_MAX_MS);
        Self {
            ema_ms: clamped as f32,
            applied_delay_ms: clamped,
        }
    }

    fn update(&mut self, playout_q_ms: f32, capture_q_ms: f32, hw_cb_ms: f32) -> Option<i32> {
        let p = if playout_q_ms.is_finite() {
            playout_q_ms.max(0.0)
        } else {
            0.0
        };
        let c = if capture_q_ms.is_finite() {
            capture_q_ms.max(0.0)
        } else {
            0.0
        };
        let h = if hw_cb_ms.is_finite() {
            hw_cb_ms.max(0.0)
        } else {
            0.0
        };
        let raw_ms = (p + c + h * 1.5).clamp(AEC_DELAY_MIN_MS as f32, AEC_DELAY_MAX_MS as f32);
        self.ema_ms += AEC_DELAY_EMA_ALPHA * (raw_ms - self.ema_ms);
        let candidate = self
            .ema_ms
            .round()
            .clamp(AEC_DELAY_MIN_MS as f32, AEC_DELAY_MAX_MS as f32) as i32;
        if (candidate - self.applied_delay_ms).abs() >= AEC_DELAY_HYSTERESIS_MS {
            self.applied_delay_ms = candidate;
            Some(candidate)
        } else {
            None
        }
    }

    fn applied_delay_ms(&self) -> i32 {
        self.applied_delay_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioSwitchKind {
    Input,
    Output,
}

#[derive(Default)]
pub(super) struct AudioSwitchTracker {
    generation: u64,
    pending_stop: Option<Arc<AtomicBool>>,
    pending_wake: Option<Arc<AudioWakeSignal>>,
    pending_device: Option<Option<DeviceId>>,
}

impl AudioSwitchTracker {
    pub(super) fn start(
        &mut self,
        device_id: Option<DeviceId>,
    ) -> (u64, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AudioWakeSignal>) {
        let _ = self.cancel_pending();
        self.generation = self.generation.wrapping_add(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let activate_flag = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(AudioWakeSignal::new());
        self.pending_stop = Some(Arc::clone(&stop_flag));
        self.pending_wake = Some(Arc::clone(&wake));
        self.pending_device = Some(device_id);
        (self.generation, stop_flag, activate_flag, wake)
    }

    pub(super) fn cancel_pending(&mut self) -> Option<Option<DeviceId>> {
        self.generation = self.generation.wrapping_add(1);
        if let Some(prev) = self.pending_stop.take() {
            prev.store(true, Ordering::Release);
        }
        if let Some(prev_wake) = self.pending_wake.take() {
            prev_wake.notify_blocking();
        }
        self.pending_device.take()
    }

    pub(super) fn accept(
        &mut self,
        generation: u64,
        stop_flag: &AtomicBool,
        wake: &AudioWakeSignal,
    ) -> bool {
        if generation != self.generation {
            stop_flag.store(true, Ordering::Release);
            wake.notify_blocking();
            return false;
        }
        self.pending_stop = None;
        self.pending_wake = None;
        self.pending_device = None;
        true
    }
}

pub(super) struct AudioSwitchOutcome {
    pub kind: AudioSwitchKind,
    pub generation: u64,
    pub device_id: Option<DeviceId>,
    pub stop_flag: Arc<AtomicBool>,
    pub activate_flag: Arc<AtomicBool>,
    pub wake: Arc<AudioWakeSignal>,
    pub rx_wake: Option<Arc<AudioWakeSignal>>,
    pub result: Result<JoinHandle<()>, String>,
}

pub(super) fn discard_audio_switch_outcome(outcome: AudioSwitchOutcome) {
    outcome.stop_flag.store(true, Ordering::Release);
    outcome.wake.notify_blocking();
    if let Some(rx_wake) = &outcome.rx_wake {
        rx_wake.notify_blocking();
    }
    if let Ok(handle) = outcome.result {
        tokio::task::spawn_blocking(move || {
            let _ = handle.join();
        });
    }
}

fn wait_for_activation(
    activate_flag: &AtomicBool,
    stop_flag: &AtomicBool,
    wake: &AudioWakeSignal,
    mut on_wait: impl FnMut(),
) -> bool {
    while !activate_flag.load(Ordering::Acquire) {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        on_wait();
        let _ = wake.wait_timeout(Duration::from_millis(2));
    }
    !stop_flag.load(Ordering::Acquire)
}

struct CaptureLoopState {
    last_level_emit: Option<Instant>,
    last_emitted_zero: bool,
    peak_rms: f32,
    current_input_gain: f32,
    gate_envelope: SmoothGateEnvelope,
    capture_limiter: PeakLimiter,
    noise_suppressor: VoiceNoiseSuppressor,
    vad_silence_bypass: VadSilenceBypassState,
    last_vp_config: VoiceProcessingConfig,
    last_effective_apm_ns: bool,
    aec_delay: AecDelayTracker,
    #[cfg(test)]
    apm_process_calls: u64,
    #[cfg(test)]
    emitted_mic_levels: Vec<f32>,
}

impl CaptureLoopState {
    fn prepare_noise_suppressor(audio_state: &SharedAudioState) -> VoiceNoiseSuppressor {
        let vp = audio_state.voice_processing();
        let mut noise_suppressor = VoiceNoiseSuppressor::new(vp.noise_mode);
        // Eagerly initialize and warm up FastEnhancer before activation so 128-frame warmup
        // never stalls frame 0 and `effective_apm_noise_suppression()` reflects actual CPU
        // support (AVX2/FMA/F16C). `prepare()` only initializes the global engine and does not
        // claim ownership or reset an active capture thread's streaming state.
        if vp.uses_neural() {
            let _ = noise_suppressor.prepare();
        }
        noise_suppressor
    }

    fn from_prepared(
        audio_state: &SharedAudioState,
        mut noise_suppressor: VoiceNoiseSuppressor,
    ) -> Self {
        let vp = audio_state.voice_processing();
        if noise_suppressor.mode() != vp.noise_mode {
            noise_suppressor.set_mode(vp.noise_mode);
            if vp.uses_neural() {
                let _ = noise_suppressor.prepare();
            }
        }
        let effective_apm_ns = vp.effective_apm_noise_suppression();
        let applied_vp = audio_state.apm_applied_vp();
        let applied_ns = audio_state.apm_applied_ns();
        let aec_delay = AecDelayTracker::new(audio_state.aec_delay_ms());
        let needs_reconfig = effective_apm_ns != applied_ns
            || vp.apm_high_pass_filter() != applied_vp.apm_high_pass_filter()
            || vp.agc_enabled != applied_vp.agc_enabled;
        if needs_reconfig && let Ok(mut apm) = audio_state.apm.lock() {
            *apm = AudioProcessingModule::new(
                true,
                vp.agc_enabled,
                vp.apm_high_pass_filter(),
                effective_apm_ns,
            );
            let _ = apm.set_stream_delay_ms(aec_delay.applied_delay_ms());
            audio_state.set_apm_applied(vp, effective_apm_ns);
        }
        Self {
            last_level_emit: None,
            last_emitted_zero: false,
            peak_rms: 0.0,
            current_input_gain: audio_state.input_gain(),
            gate_envelope: SmoothGateEnvelope::new(TARGET_SAMPLE_RATE),
            capture_limiter: PeakLimiter::new(TARGET_SAMPLE_RATE),
            noise_suppressor,
            vad_silence_bypass: VadSilenceBypassState::new(),
            last_vp_config: vp,
            last_effective_apm_ns: effective_apm_ns,
            aec_delay,
            #[cfg(test)]
            apm_process_calls: 0,
            #[cfg(test)]
            emitted_mic_levels: Vec::new(),
        }
    }

    #[cfg(test)]
    fn new(audio_state: &SharedAudioState) -> Self {
        let noise_suppressor = Self::prepare_noise_suppressor(audio_state);
        Self::from_prepared(audio_state, noise_suppressor)
    }
}

fn apply_capture_gate_and_gain(
    frame_10ms: &mut [i16; FRAME_SAMPLES_10MS],
    gate_transmitting: bool,
    muted_or_deafened: bool,
    force_cut: bool,
    target_gain: f32,
    loop_state: &mut CaptureLoopState,
) {
    // Emergency failsafe (`ForcePttRelease`) and explicit mute/deafen must cut audio with
    // zero samples of leakage and reset the envelope to closed. Normal VAD / PTT-after-hold
    // closing keeps the smooth fade-out.
    if muted_or_deafened || force_cut {
        loop_state.gate_envelope.reset();
        for sample in frame_10ms.iter_mut() {
            let _ = loop_state.capture_limiter.process_sample(0.0);
            *sample = 0;
        }
        loop_state.current_input_gain = target_gain;
        return;
    }

    let env_target = if gate_transmitting {
        GateEnvelopeTarget::Open
    } else {
        GateEnvelopeTarget::VadClose
    };
    loop_state.gate_envelope.set_target(env_target);

    let start_gain = loop_state.current_input_gain;
    let gain_step = (target_gain - start_gain) / FRAME_SAMPLES_10MS as f32;
    for (i, sample) in frame_10ms.iter_mut().enumerate() {
        let g = start_gain + gain_step * (i as f32);
        let env_g = loop_state.gate_envelope.next_gain();
        if env_g == 0.0 {
            let _ = loop_state.capture_limiter.process_sample(0.0);
            *sample = 0;
        } else {
            let raw = (f32::from(*sample) / 32_768.0) * g * env_g;
            let limited = loop_state.capture_limiter.process_sample(raw);
            *sample = f32_norm_to_i16(limited);
        }
    }
    loop_state.current_input_gain = target_gain;
}

fn emit_local_mic_level(level: f32, loop_state: &mut CaptureLoopState) {
    emit_event(&WorkerEvent::LocalMicLevel { level });
    #[cfg(test)]
    {
        loop_state.emitted_mic_levels.push(level);
    }
    #[cfg(not(test))]
    {
        let _ = loop_state;
    }
}

fn emit_zero_mic_level_once(t0: Instant, loop_state: &mut CaptureLoopState) {
    loop_state.peak_rms = 0.0;
    if !loop_state.last_emitted_zero {
        emit_local_mic_level(0.0, loop_state);
        loop_state.last_emitted_zero = true;
        loop_state.last_level_emit = Some(t0);
    }
}

fn run_capture_apm_stage(
    frame_10ms: &mut [i16; FRAME_SAMPLES_10MS],
    audio_state: &Arc<SharedAudioState>,
    loop_state: &mut CaptureLoopState,
    vp: VoiceProcessingConfig,
    effective_apm_ns: bool,
) {
    // 1) Dynamic AEC delay (EMA + clamp [10, 250] + >=5 ms hysteresis).
    let new_delay = loop_state.aec_delay.update(
        audio_state.playout_queued_ms(),
        audio_state.capture_queued_ms(),
        audio_state.hw_cb_ms(),
    );
    if let Some(delay_ms) = new_delay {
        audio_state.set_aec_delay_ms(delay_ms);
    }

    // 2) WebRTC APM (brief `apm` lock only; never held with any other lock).
    let apm_reconfig = effective_apm_ns != loop_state.last_effective_apm_ns
        || vp.apm_high_pass_filter() != loop_state.last_vp_config.apm_high_pass_filter()
        || vp.agc_enabled != loop_state.last_vp_config.agc_enabled;
    if let Ok(mut apm) = audio_state.apm.lock() {
        if apm_reconfig {
            *apm = AudioProcessingModule::new(
                true,
                vp.agc_enabled,
                vp.apm_high_pass_filter(),
                effective_apm_ns,
            );
            let _ = apm.set_stream_delay_ms(loop_state.aec_delay.applied_delay_ms());
            audio_state.set_apm_applied(vp, effective_apm_ns);
        } else if let Some(delay_ms) = new_delay {
            let _ = apm.set_stream_delay_ms(delay_ms);
        }
        let _ = apm.process_stream(frame_10ms, TARGET_SAMPLE_RATE as i32, 1);
        #[cfg(test)]
        {
            loop_state.apm_process_calls = loop_state.apm_process_calls.saturating_add(1);
        }
    }
    loop_state.last_vp_config = vp;
    loop_state.last_effective_apm_ns = effective_apm_ns;
}

fn publish_capture_frame_to_source(
    frame_10ms: &[i16; FRAME_SAMPLES_10MS],
    audio_metrics: &AudioIoMetrics,
    audio_source: &NativeAudioSource,
    rt_handle: &tokio::runtime::Handle,
) {
    let audio_frame = AudioFrame {
        data: Cow::Borrowed(frame_10ms.as_slice()),
        sample_rate: TARGET_SAMPLE_RATE,
        num_channels: 1,
        samples_per_channel: FRAME_SAMPLES_10MS as u32,
    };
    let t_enc = Instant::now();
    let _ = rt_handle.block_on(audio_source.capture_frame(&audio_frame));
    AudioIoMetrics::store_opt_ms(
        &audio_metrics.audio_encode_ms_bits,
        t_enc.elapsed().as_secs_f32() * 1000.0,
    );
}

fn process_and_publish_capture_frame(
    frame_10ms: &mut [i16; FRAME_SAMPLES_10MS],
    audio_state: &Arc<SharedAudioState>,
    audio_metrics: &AudioIoMetrics,
    audio_source: &NativeAudioSource,
    rt_handle: &tokio::runtime::Handle,
    loop_state: &mut CaptureLoopState,
) {
    let t0 = Instant::now();
    #[cfg(test)]
    {
        audio_state
            .capture_frames_published
            .fetch_add(1, Ordering::Relaxed);
    }

    let deafened = audio_state.deafened();
    let mic_muted = audio_state.mic_muted();
    let (voice_mode, ptt_inactive_after_hold) = if !deafened && !mic_muted {
        if let Ok(mut vg) = audio_state.voice_gate.lock() {
            let mode = vg.mode();
            let inactive = matches!(mode, VoiceMode::PushToTalk { active: false })
                && !vg.evaluate(&[], t0).transmitting;
            (Some(mode), inactive)
        } else {
            (None, false)
        }
    } else {
        (None, false)
    };

    // Fast-path A: deafened (playout is also disabled) -> skip BOTH FastEnhancer-M and WebRTC APM.
    if deafened {
        loop_state.noise_suppressor.reset_for_muted();
        loop_state.vad_silence_bypass.reset();
        if let Ok(mut vg) = audio_state.voice_gate.lock() {
            vg.reset();
            let _ = vg.take_force_cut();
        }
        apply_capture_gate_and_gain(
            frame_10ms,
            false,
            true,
            false,
            audio_state.input_gain(),
            loop_state,
        );
        AudioIoMetrics::store_opt_ms(
            &audio_metrics.audio_capture_ms_bits,
            t0.elapsed().as_secs_f32() * 1000.0,
        );
        emit_zero_mic_level_once(t0, loop_state);
        publish_capture_frame_to_source(frame_10ms, audio_metrics, audio_source, rt_handle);
        return;
    }

    // Sync neural suppressor mode before APM so `effective_apm_noise_suppression()`
    // reflects FastEnhancer availability on the very same frame (including live toggles).
    let vp = audio_state.voice_processing();
    if loop_state.noise_suppressor.mode() != vp.noise_mode {
        loop_state.noise_suppressor.set_mode(vp.noise_mode);
        loop_state.vad_silence_bypass.reset();
        if vp.uses_neural() {
            let _ = loop_state.noise_suppressor.prepare();
        }
    }
    let effective_apm_ns = vp.effective_apm_noise_suppression();

    // Fast-path B: mic_muted or PTT released after PTT_HOLD_MS (150 ms) -> keep WebRTC APM
    // (AEC + HPF + current `effective_apm_ns`) so echo canceller stays converged without
    // recreating APM on mute/unmute or PTT, skip FE, reset denoiser & VoiceGate, and emit
    // LocalMicLevel { level: 0.0 } once.
    if mic_muted || ptt_inactive_after_hold {
        run_capture_apm_stage(frame_10ms, audio_state, loop_state, vp, effective_apm_ns);
        loop_state.noise_suppressor.reset_for_muted();
        loop_state.vad_silence_bypass.reset();
        if let Ok(mut vg) = audio_state.voice_gate.lock() {
            vg.reset();
            let _ = vg.take_force_cut();
        }
        apply_capture_gate_and_gain(
            frame_10ms,
            false,
            true,
            false,
            audio_state.input_gain(),
            loop_state,
        );
        AudioIoMetrics::store_opt_ms(
            &audio_metrics.audio_capture_ms_bits,
            t0.elapsed().as_secs_f32() * 1000.0,
        );
        emit_zero_mic_level_once(t0, loop_state);
        publish_capture_frame_to_source(frame_10ms, audio_metrics, audio_source, rt_handle);
        return;
    }

    // 1-3) WebRTC APM (AEC + HPF + effective APM NS).
    run_capture_apm_stage(frame_10ms, audio_state, loop_state, vp, effective_apm_ns);

    // 4) Built-in FastEnhancer-M post-processing with post-APM deep-silence bypass (< -60 dBFS),
    //    VAD-aware silence bypass (closed VAD >= 1.5 s and RMS < min(-52, vad_threshold - 10)),
    //    and 20 ms pre-roll warmup on speech onset.
    loop_state.vad_silence_bypass.process_frame(
        frame_10ms,
        voice_mode,
        &mut loop_state.noise_suppressor,
    );

    // 5) Voice gate STRICTLY BEFORE `input_gain` so VAD threshold (-42 dBFS) does not drift.
    let (gate, force_cut) = if let Ok(mut vg) = audio_state.voice_gate.lock() {
        let out = vg.evaluate(frame_10ms, t0);
        let cut = vg.take_force_cut();
        (out, cut)
    } else {
        (
            VoiceGateOutput {
                transmitting: false,
                rms: 0.0,
                db: -120.0,
            },
            true,
        )
    };
    loop_state
        .vad_silence_bypass
        .record_gate_outcome(voice_mode, gate.transmitting);

    // 6) Single-pass SmoothGateEnvelope (or immediate zero cutoff on mute/ForcePttRelease)
    //    + ramped input_gain + capture PeakLimiter.
    let muted_or_deafened = audio_state.mic_muted() || audio_state.deafened();
    apply_capture_gate_and_gain(
        frame_10ms,
        gate.transmitting,
        muted_or_deafened,
        force_cut,
        audio_state.input_gain(),
        loop_state,
    );

    AudioIoMetrics::store_opt_ms(
        &audio_metrics.audio_capture_ms_bits,
        t0.elapsed().as_secs_f32() * 1000.0,
    );

    loop_state.peak_rms = loop_state.peak_rms.max(gate.rms);
    let due = loop_state
        .last_level_emit
        .is_none_or(|prev| t0.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
    if due {
        let is_zero = loop_state.peak_rms <= 0.0;
        if !is_zero || !loop_state.last_emitted_zero {
            emit_local_mic_level(loop_state.peak_rms, loop_state);
            loop_state.last_emitted_zero = is_zero;
        }
        loop_state.last_level_emit = Some(t0);
        loop_state.peak_rms = 0.0;
    }

    publish_capture_frame_to_source(frame_10ms, audio_metrics, audio_source, rt_handle);
}

#[cfg(test)]
static TIMED_OUT_REAPER_JOINED_COUNT: AtomicUsize = AtomicUsize::new(0);

fn reap_timed_out_audio_thread(handle: JoinHandle<()>, label: &'static str) {
    let reap = move || {
        let _ = handle.join();
        #[cfg(test)]
        TIMED_OUT_REAPER_JOINED_COUNT.fetch_add(1, Ordering::AcqRel);
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(reap);
    } else if let Err(err) = thread::Builder::new()
        .name(format!("rudis-reap-{label}"))
        .spawn(reap)
    {
        tracing::warn!("failed to spawn reaper for timed-out audio {label} thread: {err}");
    }
}

fn await_audio_thread_ready(
    ready_rx: std::sync::mpsc::Receiver<Result<(), String>>,
    handle: JoinHandle<()>,
    stop_flag: &AtomicBool,
    primary_wake: &AudioWakeSignal,
    secondary_wake: Option<&AudioWakeSignal>,
    timeout: Duration,
    label: &'static str,
) -> Result<JoinHandle<()>, String> {
    match ready_rx.recv_timeout(timeout) {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(err)) => {
            stop_flag.store(true, Ordering::Release);
            primary_wake.notify_blocking();
            if let Some(wake) = secondary_wake {
                wake.notify_blocking();
            }
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            primary_wake.notify_blocking();
            if let Some(wake) = secondary_wake {
                wake.notify_blocking();
            }
            reap_timed_out_audio_thread(handle, label);
            Err(format!("timed out waiting for audio {label} stream READY"))
        }
    }
}

pub(super) struct AudioThreadControl {
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) activate_flag: Arc<AtomicBool>,
    pub(super) wake: Arc<AudioWakeSignal>,
}

pub(super) fn spawn_audio_capture_thread(
    device_id: Option<DeviceId>,
    audio_source: NativeAudioSource,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
    control: AudioThreadControl,
    rt_handle: tokio::runtime::Handle,
) -> Result<JoinHandle<()>, String> {
    let AudioThreadControl {
        stop_flag,
        activate_flag,
        wake: capture_wake,
    } = control;
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let wake_for_thread = Arc::clone(&capture_wake);
    let handle = thread::Builder::new()
        .name("rudis-worker-audio-in".to_string())
        .spawn(move || {
            let mut frame_10ms = [0_i16; FRAME_SAMPLES_10MS];

            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_INPUT_ID) {
                let noise_suppressor = CaptureLoopState::prepare_noise_suppressor(&audio_state);
                let _ = ready_tx.send(Ok(()));
                if !wait_for_activation(&activate_flag, &stop_for_thread, &wake_for_thread, || {}) {
                    return;
                }
                let mut loop_state =
                    CaptureLoopState::from_prepared(&audio_state, noise_suppressor);
                let mut phase = 0.0_f64;
                let mut next_tick = Instant::now();
                while !stop_for_thread.load(Ordering::Acquire) {
                    fill_synthetic_tone_pcm(
                        &mut phase,
                        SYNTHETIC_TONE_FREQ_HZ,
                        TARGET_SAMPLE_RATE,
                        SYNTHETIC_TONE_AMPLITUDE,
                        &mut frame_10ms,
                    );
                    AudioIoMetrics::store_opt_ms(&audio_metrics.capture_queue_ms_bits, 0.0);
                    audio_state.set_capture_queued_ms(0.0);
                    process_and_publish_capture_frame(
                        &mut frame_10ms,
                        &audio_state,
                        &audio_metrics,
                        &audio_source,
                        &rt_handle,
                        &mut loop_state,
                    );
                    next_tick += Duration::from_millis(10);
                    let now = Instant::now();
                    if let Some(rem) = next_tick.checked_duration_since(now) {
                        let _ = wake_for_thread.wait_timeout(rem);
                    } else if now.saturating_duration_since(next_tick) > Duration::from_millis(50) {
                        next_tick = now;
                    }
                }
                return;
            }

            let mut stream = match AudioInputStream::open_spsc(
                device_id.as_deref(),
                MAX_CAPTURE_PENDING_SAMPLES,
                Some(Arc::clone(&wake_for_thread)),
                Some(Arc::clone(&audio_metrics)),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let noise_suppressor = CaptureLoopState::prepare_noise_suppressor(&audio_state);
            let _ = ready_tx.send(Ok(()));

            if !wait_for_activation(&activate_flag, &stop_for_thread, &wake_for_thread, || {
                stream.clear_pending();
            }) {
                drop(stream);
                return;
            }
            let mut loop_state = CaptureLoopState::from_prepared(&audio_state, noise_suppressor);
            stream.clear_pending();

            while !stop_for_thread.load(Ordering::Acquire) {
                if stream.is_failed() {
                    drop(stream);
                    let Some(recovered) = reopen_failed_audio_stream(
                        "capture",
                        device_id.as_deref(),
                        &stop_for_thread,
                        &wake_for_thread,
                        |dev| {
                            AudioInputStream::open_spsc(
                                dev,
                                MAX_CAPTURE_PENDING_SAMPLES,
                                Some(Arc::clone(&wake_for_thread)),
                                Some(Arc::clone(&audio_metrics)),
                            )
                        },
                    ) else {
                        return;
                    };
                    stream = recovered;
                    stream.clear_pending();
                    continue;
                }

                let q_ms = stream.queued_ms();
                AudioIoMetrics::store_opt_ms(&audio_metrics.capture_queue_ms_bits, q_ms);
                audio_state.set_capture_queued_ms(q_ms);
                if let Some(cb_ms) = stream.observed_callback_ms() {
                    audio_state.set_hw_cb_ms(cb_ms);
                }

                if !stream.pop_frame(&mut frame_10ms) {
                    let _ = stream.wait_for_frame(Duration::from_millis(15));
                    continue;
                }

                process_and_publish_capture_frame(
                    &mut frame_10ms,
                    &audio_state,
                    &audio_metrics,
                    &audio_source,
                    &rt_handle,
                    &mut loop_state,
                );
            }
            drop(stream);
        })
        .map_err(|err| format!("failed to spawn audio capture thread: {err}"))?;

    await_audio_thread_ready(
        ready_rx,
        handle,
        &stop_flag,
        &capture_wake,
        None,
        STREAM_READY_TIMEOUT,
        "capture",
    )
}

fn drain_queue_into_accum(
    queue: &mut PeerAudioQueue,
    target_gain: f32,
    accum: &mut [f32; FRAME_SAMPLES_10MS],
) -> bool {
    if queue.samples.is_empty() {
        return false;
    }
    let start_gain = queue.current_gain;
    let clamped_target = clamp_peer_gain(target_gain);
    let step = (clamped_target - start_gain) / FRAME_SAMPLES_10MS as f32;
    let mut drained = 0usize;
    for (i, slot) in accum.iter_mut().enumerate() {
        let Some(sample) = queue.samples.pop_front() else {
            break;
        };
        let gain = start_gain + step * (i as f32);
        *slot += (f32::from(sample) / 32_768.0) * gain;
        drained += 1;
    }
    queue.current_gain = if drained == FRAME_SAMPLES_10MS {
        clamped_target
    } else {
        start_gain + step * (drained as f32)
    };
    drained > 0
}

pub(super) fn mix_playout_frame_10ms(
    audio_state: &Arc<SharedAudioState>,
    scratch: &mut PlayoutMixerScratch,
) -> bool {
    let deafened = audio_state.deafened();
    let target_master_gain = audio_state.master_output_volume();
    scratch.accum.fill(0.0);

    let has_any_audio = if let Ok(mut guard) = audio_state.rx_mixer.lock() {
        let mixer = &mut *guard;
        let voice_volumes = &mixer.peer_volumes;
        let screen_volumes = &mixer.screen_volumes;
        let mut any = false;

        for ((peer_id, _sid), queue) in mixer.voice_queues.iter_mut() {
            let gain = voice_volumes.get(peer_id).copied().unwrap_or(1.0);
            if drain_queue_into_accum(queue, gain, &mut scratch.accum) {
                any = true;
            }
        }

        for ((peer_id, _sid), queue) in mixer.screen_audio_queues.iter_mut() {
            let gain = screen_volumes.get(peer_id).copied().unwrap_or(1.0);
            if drain_queue_into_accum(queue, gain, &mut scratch.accum) {
                any = true;
            }
        }
        if any {
            mixer.adaptive_buffer.on_active_playout_tick();
        }
        any
    } else {
        false
    };

    if !has_any_audio {
        return false;
    }

    if deafened {
        scratch.mixed_10ms.fill(0);
        scratch.current_master_gain = target_master_gain;
        scratch.limiter.reset();
    } else {
        let start_master = scratch.current_master_gain;
        let master_step = (target_master_gain - start_master) / FRAME_SAMPLES_10MS as f32;
        for i in 0..FRAME_SAMPLES_10MS {
            let master_g = start_master + master_step * (i as f32);
            let scaled = scratch.accum[i] * master_g;
            let limited = scratch.limiter.process_sample(scaled);
            scratch.mixed_10ms[i] = f32_norm_to_i16(limited);
        }
        scratch.current_master_gain = target_master_gain;

        if let Ok(mut apm) = audio_state.apm.lock() {
            let _ =
                apm.process_reverse_stream(&mut scratch.mixed_10ms, TARGET_SAMPLE_RATE as i32, 1);
        }
    }

    #[cfg(test)]
    if let Ok(mut mixer) = audio_state.rx_mixer.lock() {
        mixer.last_mixed_playout_frame = Some(scratch.mixed_10ms.to_vec());
    }

    true
}

pub(super) fn spawn_audio_playout_thread(
    device_id: Option<DeviceId>,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
    stop_flag: Arc<AtomicBool>,
    activate_flag: Arc<AtomicBool>,
    output_space_wake: Arc<AudioWakeSignal>,
) -> Result<JoinHandle<()>, String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let wake_for_thread = Arc::clone(&output_space_wake);
    let rx_wake_for_err = Arc::clone(&audio_state.rx_wake);
    let handle = thread::Builder::new()
        .name("rudis-worker-audio-out".to_string())
        .spawn(move || {
            let mut scratch = PlayoutMixerScratch::new(audio_state.master_output_volume());

            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_OUTPUT_ID) {
                let _ = ready_tx.send(Ok(()));
                if !wait_for_activation(&activate_flag, &stop_for_thread, &wake_for_thread, || {}) {
                    return;
                }
                while !stop_for_thread.load(Ordering::Acquire) {
                    let _ = mix_playout_frame_10ms(&audio_state, &mut scratch);
                    AudioIoMetrics::store_opt_ms(&audio_metrics.playout_queue_ms_bits, 0.0);
                    audio_state.set_playout_queued_ms(0.0);
                    let _ = wake_for_thread.wait_timeout(Duration::from_millis(10));
                }
                return;
            }

            let mut stream = match AudioOutputStream::open_with_wake(
                device_id.as_deref(),
                Some(Arc::clone(&wake_for_thread)),
                Some(Arc::clone(&audio_metrics)),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            if !wait_for_activation(&activate_flag, &stop_for_thread, &wake_for_thread, || {}) {
                drop(stream);
                return;
            }

            if let Ok(mut mixer) = audio_state.rx_mixer.lock() {
                mixer.adaptive_buffer.reset();
            }
            let mut observed_underruns = audio_metrics
                .playout_underrun_events
                .load(Ordering::Relaxed);

            while !stop_for_thread.load(Ordering::Acquire) {
                if stream.is_failed() {
                    drop(stream);
                    let Some(recovered) = reopen_failed_audio_stream(
                        "playout",
                        device_id.as_deref(),
                        &stop_for_thread,
                        &wake_for_thread,
                        |dev| {
                            AudioOutputStream::open_with_wake(
                                dev,
                                Some(Arc::clone(&wake_for_thread)),
                                Some(Arc::clone(&audio_metrics)),
                            )
                        },
                    ) else {
                        return;
                    };
                    stream = recovered;
                    if let Ok(mut mixer) = audio_state.rx_mixer.lock() {
                        mixer.adaptive_buffer.reset();
                    }
                    observed_underruns = audio_metrics
                        .playout_underrun_events
                        .load(Ordering::Relaxed);
                    continue;
                }

                let q_ms = stream.queued_ms();
                audio_state.set_playout_queued_ms(q_ms);
                if let Some(cb_ms) = stream.observed_callback_ms() {
                    audio_state.set_hw_cb_ms(cb_ms);
                }

                let current_underruns = audio_metrics
                    .playout_underrun_events
                    .load(Ordering::Relaxed);
                let new_underruns = current_underruns.saturating_sub(observed_underruns);
                observed_underruns = current_underruns;
                if new_underruns > 0
                    && let Ok(mut mixer) = audio_state.rx_mixer.lock()
                {
                    mixer
                        .adaptive_buffer
                        .record_underruns(Instant::now(), new_underruns);
                }

                if stream.is_queue_full() {
                    let _ = stream.wait_for_output_space(Duration::from_millis(10));
                    continue;
                }

                if !mix_playout_frame_10ms(&audio_state, &mut scratch) {
                    let _ = audio_state.rx_wake.wait_timeout(Duration::from_millis(15));
                    continue;
                }

                stream.push_48k_mono(&scratch.mixed_10ms);
            }
            drop(stream);
        })
        .map_err(|err| format!("failed to spawn audio playout thread: {err}"))?;

    await_audio_thread_ready(
        ready_rx,
        handle,
        &stop_flag,
        &output_space_wake,
        Some(&rx_wake_for_err),
        STREAM_READY_TIMEOUT,
        "playout",
    )
}

pub(super) async fn open_initial_playout_thread(
    audio_out: Option<DeviceId>,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
) -> (
    Arc<AtomicBool>,
    Arc<AudioWakeSignal>,
    Option<JoinHandle<()>>,
) {
    let playout_stop_flag = Arc::new(AtomicBool::new(false));
    let playout_output_wake = Arc::new(AudioWakeSignal::new());
    let playout_stop_for_open = Arc::clone(&playout_stop_flag);
    let playout_wake_for_open = Arc::clone(&playout_output_wake);
    let playout_thread = match tokio::task::spawn_blocking(move || {
        spawn_audio_playout_thread(
            audio_out,
            audio_state,
            audio_metrics,
            playout_stop_for_open,
            Arc::new(AtomicBool::new(true)),
            playout_wake_for_open,
        )
    })
    .await
    {
        Ok(Ok(handle)) => Some(handle),
        Ok(Err(err)) => {
            tracing::warn!("initial audio playout stream unavailable: {err}");
            None
        }
        Err(err) => {
            tracing::warn!("initial audio playout task panicked: {err}");
            None
        }
    };
    (playout_stop_flag, playout_output_wake, playout_thread)
}

pub(super) async fn pump_remote_audio_stream(
    peer_id: Uuid,
    track_sid: TrackSid,
    mut stream: NativeAudioStream,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
    is_screen_audio: bool,
    cancelled: Arc<AtomicBool>,
) {
    let mut last_level_emit: Option<Instant> = None;
    let mut peak_rms = 0.0_f32;
    let mut last_emitted_active = false;
    let queue_key = (peer_id, track_sid);

    while let Some(frame) = stream.next().await {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let samples = frame.data.as_ref();
        if !is_screen_audio {
            let (rms, _) = compute_rms_and_db(samples);
            peak_rms = peak_rms.max(rms);
            let now = Instant::now();
            let onset = !last_emitted_active && rms >= 0.05;
            let interval_due = last_level_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
            if onset || interval_due {
                emit_event(&WorkerEvent::RemoteAudioLevel {
                    user_id: peer_id,
                    level: peak_rms,
                });
                last_level_emit = Some(now);
                last_emitted_active = onset || peak_rms >= 0.01;
                peak_rms = 0.0;
            }
        }
        let pushed = if let Ok(mut mixer) = audio_state.rx_mixer.lock() {
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            let target_buffer_samples = mixer.adaptive_buffer.target_samples();
            let init_gain = if is_screen_audio {
                mixer.screen_volumes.get(&peer_id).copied().unwrap_or(1.0)
            } else {
                mixer.peer_volumes.get(&peer_id).copied().unwrap_or(1.0)
            };
            let queue = if is_screen_audio {
                mixer
                    .screen_audio_queues
                    .entry(queue_key.clone())
                    .or_insert_with(|| PeerAudioQueue::with_gain(init_gain))
            } else {
                mixer
                    .voice_queues
                    .entry(queue_key.clone())
                    .or_insert_with(|| PeerAudioQueue::with_gain(init_gain))
            };
            let res = push_bounded_soft_drop(
                &mut queue.samples,
                samples,
                1,
                target_buffer_samples,
                MAX_MIXER_BUFFER_SAMPLES,
                CROSSFADE_FRAMES_48K,
            );
            if res.overflowed {
                audio_metrics
                    .mixer_overflow_events
                    .fetch_add(1, Ordering::Relaxed);
                audio_metrics
                    .mixer_dropped_samples
                    .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
            }
            !samples.is_empty()
        } else {
            false
        };
        if pushed {
            audio_state.rx_wake.notify_blocking();
        }
    }
    if !is_screen_audio && !cancelled.load(Ordering::Acquire) {
        emit_event(&WorkerEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.0,
        });
    }
}

impl ActiveCall {
    pub(super) fn begin_audio_capture_switch(
        &mut self,
        device_id: Option<DeviceId>,
        switch_tx: mpsc::UnboundedSender<AudioSwitchOutcome>,
    ) {
        if self.disconnected {
            let _ = self.capture_switch.cancel_pending();
            self.audio_in = device_id.clone();
            emit_event(&WorkerEvent::AudioInputSwitched { device_id });
            return;
        }
        let Some(audio_source) = self.audio_source.clone() else {
            let _ = self.capture_switch.cancel_pending();
            self.audio_in = device_id.clone();
            emit_event(&WorkerEvent::AudioInputSwitched { device_id });
            return;
        };
        let (generation, stop_flag, activate_flag, wake) =
            self.capture_switch.start(device_id.clone());
        let stop_for_task = Arc::clone(&stop_flag);
        let activate_for_task = Arc::clone(&activate_flag);
        let wake_for_task = Arc::clone(&wake);
        let audio_state = Arc::clone(&self.audio_state);
        let audio_metrics = Arc::clone(&self.audio_metrics);
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_capture_thread(
                    device_id.clone(),
                    audio_source,
                    audio_state,
                    audio_metrics,
                    AudioThreadControl {
                        stop_flag: Arc::clone(&stop_for_task),
                        activate_flag: Arc::clone(&activate_for_task),
                        wake: Arc::clone(&wake_for_task),
                    },
                    rt_handle,
                )
            };
            let _ = switch_tx.send(AudioSwitchOutcome {
                kind: AudioSwitchKind::Input,
                generation,
                device_id,
                stop_flag: stop_for_task,
                activate_flag: activate_for_task,
                wake: wake_for_task,
                rx_wake: None,
                result,
            });
        });
    }

    pub(super) fn begin_audio_playout_switch(
        &mut self,
        device_id: Option<DeviceId>,
        switch_tx: mpsc::UnboundedSender<AudioSwitchOutcome>,
    ) {
        if self.disconnected {
            let _ = self.playout_switch.cancel_pending();
            self.audio_out = device_id.clone();
            emit_event(&WorkerEvent::AudioOutputSwitched { device_id });
            return;
        }
        let (generation, stop_flag, activate_flag, wake) =
            self.playout_switch.start(device_id.clone());
        let stop_for_task = Arc::clone(&stop_flag);
        let activate_for_task = Arc::clone(&activate_flag);
        let wake_for_task = Arc::clone(&wake);
        let audio_state = Arc::clone(&self.audio_state);
        let rx_wake = Arc::clone(&audio_state.rx_wake);
        let audio_metrics = Arc::clone(&self.audio_metrics);
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_playout_thread(
                    device_id.clone(),
                    audio_state,
                    audio_metrics,
                    Arc::clone(&stop_for_task),
                    Arc::clone(&activate_for_task),
                    Arc::clone(&wake_for_task),
                )
            };
            let _ = switch_tx.send(AudioSwitchOutcome {
                kind: AudioSwitchKind::Output,
                generation,
                device_id,
                stop_flag: stop_for_task,
                activate_flag: activate_for_task,
                wake: wake_for_task,
                rx_wake: Some(rx_wake),
                result,
            });
        });
    }

    pub(super) async fn complete_audio_switch(&mut self, outcome: AudioSwitchOutcome) {
        match outcome.kind {
            AudioSwitchKind::Input => {
                if self.disconnected
                    || self.audio_source.is_none()
                    || !self.capture_switch.accept(
                        outcome.generation,
                        &outcome.stop_flag,
                        &outcome.wake,
                    )
                {
                    discard_audio_switch_outcome(outcome);
                    return;
                }
                match outcome.result {
                    Ok(new_thread) => {
                        self.capture_stop_flag.store(true, Ordering::Release);
                        self.capture_wake.notify_blocking();
                        if let Some(old_handle) = self.capture_thread.take() {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = old_handle.join();
                            })
                            .await;
                        }
                        outcome.activate_flag.store(true, Ordering::Release);
                        outcome.wake.notify_blocking();
                        self.audio_in = outcome.device_id.clone();
                        self.capture_stop_flag = outcome.stop_flag;
                        self.capture_wake = outcome.wake;
                        self.capture_thread = Some(new_thread);
                        emit_event(&WorkerEvent::AudioInputSwitched {
                            device_id: outcome.device_id,
                        });
                    }
                    Err(msg) => {
                        emit_event(&WorkerEvent::Error {
                            message: format!("failed to switch audio input: {msg}"),
                        });
                    }
                }
            }
            AudioSwitchKind::Output => {
                if self.disconnected
                    || !self.playout_switch.accept(
                        outcome.generation,
                        &outcome.stop_flag,
                        &outcome.wake,
                    )
                {
                    discard_audio_switch_outcome(outcome);
                    return;
                }
                match outcome.result {
                    Ok(new_thread) => {
                        self.playout_stop_flag.store(true, Ordering::Release);
                        self.playout_output_wake.notify_blocking();
                        self.audio_state.rx_wake.notify_blocking();
                        if let Some(old_handle) = self.playout_thread.take() {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = old_handle.join();
                            })
                            .await;
                        }
                        outcome.activate_flag.store(true, Ordering::Release);
                        outcome.wake.notify_blocking();
                        self.audio_out = outcome.device_id.clone();
                        self.playout_stop_flag = outcome.stop_flag;
                        self.playout_output_wake = outcome.wake;
                        self.playout_thread = Some(new_thread);
                        emit_event(&WorkerEvent::AudioOutputSwitched {
                            device_id: outcome.device_id,
                        });
                    }
                    Err(msg) => {
                        emit_event(&WorkerEvent::Error {
                            message: format!("failed to switch audio output: {msg}"),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NATIVE_AUDIO_SOURCE_QUEUE_MS;
    use livekit::webrtc::audio_source::AudioSourceOptions;
    use rudis_core::traits::VoiceMode;
    use rudis_rtc::audio::NoiseSuppressionMode;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    #[test]
    fn audio_switch_tracker_cancels_stale_generation_and_accepts_latest() {
        let mut tracker = AudioSwitchTracker::default();
        let (g1, stop1, act1, _w1) = tracker.start(Some("dev-1".to_string()));
        let (g2, stop2, act2, w2) = tracker.start(Some("dev-2".to_string()));
        assert_ne!(g1, g2);
        assert!(
            stop1.load(Ordering::Acquire),
            "superseded switch must be signalled to stop"
        );
        assert!(!act1.load(Ordering::Acquire));
        assert!(!stop2.load(Ordering::Acquire));
        assert!(!act2.load(Ordering::Acquire));

        let late_stop = Arc::new(AtomicBool::new(false));
        let late_wake = AudioWakeSignal::new();
        assert!(!tracker.accept(g1, &late_stop, &late_wake));
        assert!(late_stop.load(Ordering::Acquire));

        assert!(tracker.accept(g2, &stop2, &w2));
        assert!(!stop2.load(Ordering::Acquire));
        assert_eq!(tracker.cancel_pending(), None);
    }

    #[test]
    fn non_blocking_switch_does_not_delay_mute_or_leave_commands() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<&'static str>();
            let (switch_tx, mut switch_rx) = mpsc::unbounded_channel::<u64>();
            let mut tracker = AudioSwitchTracker::default();

            // Simulate a slow blocking audio switch gated on a channel so the test does not
            // depend on wall-clock timing on loaded CI runners.
            let (switch_started_tx, switch_started_rx) = std::sync::mpsc::channel::<()>();
            let (switch_release_tx, switch_release_rx) = std::sync::mpsc::channel::<()>();
            let (switch_gen, stop_flag, _activate_flag, wake) =
                tracker.start(Some("slow-dev".to_string()));
            let sw_tx = switch_tx.clone();
            let switch_task = tokio::task::spawn_blocking(move || {
                let _ = switch_started_tx.send(());
                let _ = switch_release_rx.recv_timeout(Duration::from_secs(5));
                let _ = sw_tx.send(switch_gen);
            });
            switch_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("blocking audio switch task started");

            cmd_tx.send("SetMicMuted").expect("send mute");
            cmd_tx.send("Leave").expect("send leave");

            let mut handled = Vec::new();
            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        handled.push(cmd);
                        if cmd == "Leave" {
                            let pending = tracker.cancel_pending();
                            assert_eq!(pending, Some(Some("slow-dev".to_string())));
                            break;
                        }
                    }
                    Some(done_gen) = switch_rx.recv() => {
                        let _ = tracker.accept(done_gen, &stop_flag, &wake);
                    }
                }
            }
            assert_eq!(handled, vec!["SetMicMuted", "Leave"]);
            assert!(
                switch_rx.try_recv().is_err(),
                "SetMicMuted/Leave must complete before the slow blocking audio switch finishes"
            );
            assert!(
                stop_flag.load(Ordering::Acquire),
                "Leave must cancel in-flight audio switch"
            );
            let _ = switch_release_tx.send(());
            let _ = switch_task.await;
        });
    }

    #[test]
    fn capture_thread_waits_for_activation_and_cancelled_generation_never_publishes() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        assert_eq!(NATIVE_AUDIO_SOURCE_QUEUE_MS, 0);
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );

        // 1. Stale generation: thread reaches READY, waits unactivated, then is stopped without
        //    activation — it must exit without publishing a single frame.
        let stop_stale = Arc::new(AtomicBool::new(false));
        let activate_stale = Arc::new(AtomicBool::new(false));
        let wake_stale = Arc::new(AudioWakeSignal::new());
        let stale_handle = spawn_audio_capture_thread(
            Some(SYNTHETIC_AUDIO_INPUT_ID.to_string()),
            audio_source.clone(),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            AudioThreadControl {
                stop_flag: Arc::clone(&stop_stale),
                activate_flag: Arc::clone(&activate_stale),
                wake: Arc::clone(&wake_stale),
            },
            rt.handle().clone(),
        )
        .expect("spawn stale synthetic capture");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            audio_state.capture_frames_published.load(Ordering::Acquire),
            0,
            "unactivated capture thread must not publish frames"
        );
        stop_stale.store(true, Ordering::Release);
        wake_stale.notify_blocking();
        stale_handle.join().expect("join stale capture thread");
        assert_eq!(
            audio_state.capture_frames_published.load(Ordering::Acquire),
            0,
            "cancelled capture thread must exit without touching NativeAudioSource"
        );

        // 2. Accepted generation: remains silent until activate=true, then publishes frames.
        let stop_active = Arc::new(AtomicBool::new(false));
        let activate_active = Arc::new(AtomicBool::new(false));
        let wake_active = Arc::new(AudioWakeSignal::new());
        let active_handle = spawn_audio_capture_thread(
            Some(SYNTHETIC_AUDIO_INPUT_ID.to_string()),
            audio_source,
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            AudioThreadControl {
                stop_flag: Arc::clone(&stop_active),
                activate_flag: Arc::clone(&activate_active),
                wake: Arc::clone(&wake_active),
            },
            rt.handle().clone(),
        )
        .expect("spawn active synthetic capture");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            audio_state.capture_frames_published.load(Ordering::Acquire),
            0
        );

        activate_active.store(true, Ordering::Release);
        wake_active.notify_blocking();
        thread::sleep(Duration::from_millis(50));
        assert!(
            audio_state.capture_frames_published.load(Ordering::Acquire) > 0,
            "activated capture thread must publish frames"
        );
        stop_active.store(true, Ordering::Release);
        wake_active.notify_blocking();
        active_handle.join().expect("join active capture thread");
    }

    #[test]
    fn playout_thread_waits_for_activation_and_cancelled_generation_never_drains_queues() {
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let peer_id = Uuid::new_v4();
        let voice_sid = livekit::id::TrackSid::try_from("TR_VOICE1".to_string()).unwrap();
        let voice_key = (peer_id, voice_sid);
        let initial_samples = FRAME_SAMPLES_10MS * 4;
        audio_state.rx_mixer.lock().unwrap().voice_queues.insert(
            voice_key.clone(),
            PeerAudioQueue::from_samples(VecDeque::from(vec![123_i16; initial_samples])),
        );

        // 1. Stale generation: must not consume voice_queues before activation or on cancel.
        let stop_stale = Arc::new(AtomicBool::new(false));
        let activate_stale = Arc::new(AtomicBool::new(false));
        let wake_stale = Arc::new(AudioWakeSignal::new());
        let stale_handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_stale),
            Arc::clone(&activate_stale),
            Arc::clone(&wake_stale),
        )
        .expect("spawn stale synthetic playout");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            audio_state.rx_mixer.lock().unwrap().voice_queues[&voice_key]
                .samples
                .len(),
            initial_samples,
            "unactivated playout thread must not drain voice_queues"
        );
        stop_stale.store(true, Ordering::Release);
        wake_stale.notify_blocking();
        stale_handle.join().expect("join stale playout thread");
        assert_eq!(
            audio_state.rx_mixer.lock().unwrap().voice_queues[&voice_key]
                .samples
                .len(),
            initial_samples,
            "cancelled playout thread must exit without draining voice_queues"
        );

        // 2. Accepted generation: waits until activate=true, then drains voice_queues.
        let stop_active = Arc::new(AtomicBool::new(false));
        let activate_active = Arc::new(AtomicBool::new(false));
        let wake_active = Arc::new(AudioWakeSignal::new());
        let active_handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_active),
            Arc::clone(&activate_active),
            Arc::clone(&wake_active),
        )
        .expect("spawn active synthetic playout");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            audio_state.rx_mixer.lock().unwrap().voice_queues[&voice_key]
                .samples
                .len(),
            initial_samples
        );

        activate_active.store(true, Ordering::Release);
        wake_active.notify_blocking();
        thread::sleep(Duration::from_millis(60));
        assert!(
            audio_state.rx_mixer.lock().unwrap().voice_queues[&voice_key]
                .samples
                .len()
                < initial_samples,
            "activated playout thread must drain voice_queues"
        );
        stop_active.store(true, Ordering::Release);
        wake_active.notify_blocking();
        active_handle.join().expect("join active playout thread");
    }

    #[test]
    fn audio_io_mixes_voice_and_screen_audio_with_independent_volumes_and_deafen() {
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let peer_id = Uuid::new_v4();
        let voice_key = (
            peer_id,
            livekit::id::TrackSid::try_from("TR_VOICE_MIX".to_string()).unwrap(),
        );
        let screen_key = (
            peer_id,
            livekit::id::TrackSid::try_from("TR_SCREEN_MIX".to_string()).unwrap(),
        );

        {
            let mut mixer = audio_state.rx_mixer.lock().unwrap();
            mixer.peer_volumes.insert(peer_id, 0.5);
            mixer.screen_volumes.insert(peer_id, 1.5);
            mixer.voice_queues.insert(
                voice_key.clone(),
                PeerAudioQueue {
                    samples: VecDeque::from(vec![2_000_i16; FRAME_SAMPLES_10MS * 3]),
                    current_gain: 0.5,
                },
            );
            mixer.screen_audio_queues.insert(
                screen_key.clone(),
                PeerAudioQueue {
                    samples: VecDeque::from(vec![4_000_i16; FRAME_SAMPLES_10MS * 3]),
                    current_gain: 1.5,
                },
            );
        }

        // Verify SYNTHETIC_AUDIO_OUTPUT_ID drains BOTH voice_queues and screen_audio_queues
        // and applies independent volumes (2000*0.5 + 4000*1.5 = 7000 before APM reverse).
        let stop = Arc::new(AtomicBool::new(false));
        let activate = Arc::new(AtomicBool::new(true));
        let wake = Arc::new(AudioWakeSignal::new());
        let handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop),
            Arc::clone(&activate),
            Arc::clone(&wake),
        )
        .expect("spawn synthetic playout");

        thread::sleep(Duration::from_millis(60));
        stop.store(true, Ordering::Release);
        wake.notify_blocking();
        handle.join().expect("join synthetic playout");

        {
            let mixer = audio_state.rx_mixer.lock().unwrap();
            assert!(
                mixer.voice_queues[&voice_key].samples.len() < FRAME_SAMPLES_10MS * 3,
                "voice_queues must be drained in synthetic output"
            );
            assert!(
                mixer.screen_audio_queues[&screen_key].samples.len() < FRAME_SAMPLES_10MS * 3,
                "screen_audio_queues must be drained in synthetic output"
            );
            let frame = mixer
                .last_mixed_playout_frame
                .as_ref()
                .expect("expected mixed frame");
            assert_eq!(frame.len(), FRAME_SAMPLES_10MS);
            assert!(
                frame.iter().any(|&s| s > 5_000),
                "expected combined voice (0.5x) + screen (1.5x) signal, got peak {}",
                frame.iter().copied().max().unwrap_or(0)
            );
        }

        // Now verify deafened=true mutes BOTH voice and screen audio to all zeros.
        audio_state.set_deafened(true);
        {
            let mut mixer = audio_state.rx_mixer.lock().unwrap();
            mixer.last_mixed_playout_frame = None;
            mixer.voice_queues.insert(
                voice_key.clone(),
                PeerAudioQueue::from_samples(VecDeque::from(vec![3_000_i16; FRAME_SAMPLES_10MS])),
            );
            mixer.screen_audio_queues.insert(
                screen_key.clone(),
                PeerAudioQueue::from_samples(VecDeque::from(vec![5_000_i16; FRAME_SAMPLES_10MS])),
            );
        }
        let mut scratch = PlayoutMixerScratch::new(1.0);
        assert!(mix_playout_frame_10ms(&audio_state, &mut scratch));
        assert!(
            scratch.mixed_10ms.iter().all(|&s| s == 0),
            "deafened=true must mute both voice and screen audio"
        );
    }

    #[test]
    fn capture_starts_gated_when_joined_in_push_to_talk_mode() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::PushToTalk { active: false },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        // Loud 440 Hz tone on the very first capture frame must be zeroed while PTT is inactive.
        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            SYNTHETIC_TONE_AMPLITUDE,
            &mut frame,
        );
        assert!(frame.iter().any(|&s| s != 0));
        process_and_publish_capture_frame(
            &mut frame,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(
            frame.iter().all(|&s| s == 0),
            "initial capture frame must be gated silent in PushToTalk(active: false)"
        );

        // Once PTT becomes active, loud capture audio is transmitted.
        audio_state
            .voice_gate
            .lock()
            .unwrap()
            .set_mode(VoiceMode::PushToTalk { active: true });
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            SYNTHETIC_TONE_AMPLITUDE,
            &mut frame,
        );
        process_and_publish_capture_frame(
            &mut frame,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(
            frame.iter().any(|&s| s != 0),
            "capture frame must transmit once PushToTalk becomes active"
        );
    }

    #[test]
    fn native_audio_source_zero_queue_fast_path_accepts_10ms_frame() {
        assert_eq!(NATIVE_AUDIO_SOURCE_QUEUE_MS, 0);
        assert_eq!(crate::TARGET_CAPTURE_PENDING_SAMPLES, FRAME_SAMPLES_10MS);
        assert_eq!(MAX_CAPTURE_PENDING_SAMPLES, FRAME_SAMPLES_10MS * 4);
        assert_eq!(crate::NATIVE_AUDIO_STREAM_QUEUE_FRAMES, 2);
        assert_eq!(TARGET_MIXER_BUFFER_SAMPLES, FRAME_SAMPLES_10MS * 2);
        assert_eq!(MAX_MIXER_BUFFER_SAMPLES, FRAME_SAMPLES_10MS * 5);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let pcm = [0_i16; FRAME_SAMPLES_10MS];
        let frame = AudioFrame {
            data: Cow::Borrowed(&pcm),
            sample_rate: TARGET_SAMPLE_RATE,
            num_channels: 1,
            samples_per_channel: FRAME_SAMPLES_10MS as u32,
        };
        rt.block_on(source.capture_frame(&frame))
            .expect("zero-queue NativeAudioSource must accept synchronous 10 ms frame");
    }

    #[test]
    fn vad_threshold_is_invariant_to_input_gain() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );

        // Case 1: Quiet signal (~ -45 dBFS, below -42 dBFS) with input_gain = 2.0.
        // If gain ran before VAD it would be ~ -39 dBFS and falsely open; must stay closed.
        let state_quiet = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            2.0,
            1.0,
            true,
        ));
        state_quiet.set_voice_processing(VoiceProcessingConfig {
            noise_mode: NoiseSuppressionMode::Off,
            agc_enabled: false,
        });
        let mut loop_quiet = CaptureLoopState::new(&state_quiet);
        let mut phase = 0.0_f64;
        let mut quiet_frame = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            0.008,
            &mut quiet_frame,
        );
        process_and_publish_capture_frame(
            &mut quiet_frame,
            &state_quiet,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_quiet,
        );
        assert!(
            quiet_frame.iter().all(|&s| s == 0),
            "quiet signal below VAD threshold must stay closed even with input_gain = 2.0"
        );

        // Case 2: Loud signal (~ -31 dBFS, above -42 dBFS) with input_gain = 0.25.
        // If gain ran before VAD it would be ~ -43 dBFS and falsely close; must open.
        let state_loud = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            0.25,
            1.0,
            true,
        ));
        state_loud.set_voice_processing(VoiceProcessingConfig {
            noise_mode: NoiseSuppressionMode::Off,
            agc_enabled: false,
        });
        let mut loop_loud = CaptureLoopState::new(&state_loud);
        let mut loud_frame = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            0.04,
            &mut loud_frame,
        );
        process_and_publish_capture_frame(
            &mut loud_frame,
            &state_loud,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_loud,
        );
        assert!(
            loud_frame.iter().any(|&s| s != 0),
            "loud signal above VAD threshold must open even with input_gain = 0.25"
        );
    }

    #[test]
    fn master_output_volume_is_applied_before_peak_limiter() {
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            0.5,
            true,
        ));
        let peer_a = Uuid::new_v4();
        let peer_b = Uuid::new_v4();
        let key_a = (peer_a, TrackSid::try_from("TR_PEER_A".to_string()).unwrap());
        let key_b = (peer_b, TrackSid::try_from("TR_PEER_B".to_string()).unwrap());

        // Two peers each at 22_000 (~0.6714) sum to ~1.3428 (> 1.34).
        // With master_output_volume = 0.5 applied BEFORE PeakLimiter, post-master level is ~0.6714
        // (< 0.95 ceiling), so PeakLimiter stays transparent (gain == 1.0) and peak is ~22_000.
        {
            let mut mixer = audio_state.rx_mixer.lock().unwrap();
            mixer.voice_queues.insert(
                key_a,
                PeerAudioQueue::from_samples(VecDeque::from(vec![22_000_i16; FRAME_SAMPLES_10MS])),
            );
            mixer.voice_queues.insert(
                key_b,
                PeerAudioQueue::from_samples(VecDeque::from(vec![22_000_i16; FRAME_SAMPLES_10MS])),
            );
        }

        let mut scratch = PlayoutMixerScratch::new(0.5);
        assert!(mix_playout_frame_10ms(&audio_state, &mut scratch));
        assert!(
            (scratch.limiter.current_gain() - 1.0).abs() < 1e-6,
            "PeakLimiter must not engage when post-master sum is below ceiling, got gain {}",
            scratch.limiter.current_gain()
        );
        let peak = scratch.mixed_10ms.iter().copied().max().unwrap_or(0);
        assert!(
            (21_500..=22_500).contains(&peak),
            "expected clean ~22000 peak with master_output_volume=0.5 before limiter, got {peak}"
        );
    }

    #[test]
    fn dynamic_aec_delay_tracks_ema_clamp_and_5ms_hysteresis() {
        let mut tracker = AecDelayTracker::new(40);
        assert_eq!(tracker.applied_delay_ms(), 40);

        // Small shift (42 ms vs 40 ms -> 2 ms < 5 ms hysteresis) must never trigger an update.
        for _ in 0..50 {
            assert_eq!(tracker.update(20.0, 10.0, 8.0), None);
        }
        assert_eq!(tracker.applied_delay_ms(), 40);

        // Larger shift to 110 ms (60 + 20 + 20*1.5) moves gradually via EMA and steps by >= 5 ms.
        let mut prev = tracker.applied_delay_ms();
        let mut updates = Vec::new();
        for _ in 0..80 {
            if let Some(d) = tracker.update(60.0, 20.0, 20.0) {
                assert!((d - prev).abs() >= AEC_DELAY_HYSTERESIS_MS);
                prev = d;
                updates.push(d);
            }
        }
        assert!(
            updates.len() >= 2,
            "EMA should step gradually rather than jumping in one frame: {updates:?}"
        );
        assert!(
            (tracker.applied_delay_ms() - 110).abs() < AEC_DELAY_HYSTERESIS_MS,
            "expected convergence near 110 ms, got {}",
            tracker.applied_delay_ms()
        );

        // Upper clamp at 250 ms (hysteresis may stop within < 5 ms of the bound, never above it).
        for _ in 0..120 {
            if let Some(d) = tracker.update(500.0, 500.0, 100.0) {
                assert!(d <= AEC_DELAY_MAX_MS);
            }
        }
        assert!(
            tracker.applied_delay_ms() <= AEC_DELAY_MAX_MS
                && (AEC_DELAY_MAX_MS - tracker.applied_delay_ms()) < AEC_DELAY_HYSTERESIS_MS,
            "expected upper clamp within hysteresis of {AEC_DELAY_MAX_MS} ms, got {}",
            tracker.applied_delay_ms()
        );

        // Lower clamp at 10 ms (hysteresis may stop within < 5 ms of the bound, never below it).
        for _ in 0..120 {
            if let Some(d) = tracker.update(0.0, 0.0, 0.0) {
                assert!(d >= AEC_DELAY_MIN_MS);
            }
        }
        assert!(
            tracker.applied_delay_ms() >= AEC_DELAY_MIN_MS
                && (tracker.applied_delay_ms() - AEC_DELAY_MIN_MS) < AEC_DELAY_HYSTERESIS_MS,
            "expected lower clamp within hysteresis of {AEC_DELAY_MIN_MS} ms, got {}",
            tracker.applied_delay_ms()
        );
    }

    #[test]
    fn shared_audio_state_ai_noise_suppression_initial_and_live_toggle() {
        use rudis_rtc::audio::NoiseSuppressionMode;

        let state_on = SharedAudioState::new(VoiceMode::default(), false, false, 1.0, 1.0, true);
        assert_eq!(
            state_on.voice_processing().noise_mode,
            NoiseSuppressionMode::FastEnhancer
        );

        let state_off = SharedAudioState::new(VoiceMode::default(), false, false, 1.0, 1.0, false);
        assert_eq!(
            state_off.voice_processing().noise_mode,
            NoiseSuppressionMode::WebRtcClean
        );

        state_on.set_ai_noise_suppression(false);
        assert_eq!(
            state_on.voice_processing().noise_mode,
            NoiseSuppressionMode::WebRtcClean
        );

        state_on.set_ai_noise_suppression(true);
        assert_eq!(
            state_on.voice_processing().noise_mode,
            NoiseSuppressionMode::FastEnhancer
        );
    }

    #[test]
    fn capture_loop_state_initializes_apm_without_frame0_churn_and_prepares_enhancer() {
        use rudis_rtc::audio::fast_enhancer_available;

        // With `ai_noise_suppression = false`, SharedAudioState already configures APM with
        // WebRTC NS enabled so CaptureLoopState matches immediately without reconfig.
        let state_off = SharedAudioState::new(VoiceMode::default(), false, false, 1.0, 1.0, false);
        assert!(state_off.apm_applied_ns());
        let loop_off = CaptureLoopState::new(&state_off);
        assert!(loop_off.last_effective_apm_ns);
        assert!(state_off.apm_applied_ns());

        // With `ai_noise_suppression = true`, CaptureLoopState::new eagerly prepares FastEnhancer
        // and aligns APM NS with actual host availability before frame 0.
        let state_on = SharedAudioState::new(VoiceMode::default(), false, false, 1.0, 1.0, true);
        let loop_on = CaptureLoopState::new(&state_on);
        let expected_apm_ns = !fast_enhancer_available();
        assert_eq!(loop_on.last_effective_apm_ns, expected_apm_ns);
        assert_eq!(state_on.apm_applied_ns(), expected_apm_ns);
    }

    #[test]
    fn force_ptt_release_and_mute_cut_capture_frame_with_zero_leakage() {
        let state = SharedAudioState::new(
            VoiceMode::PushToTalk { active: true },
            false,
            false,
            1.0,
            1.0,
            false,
        );
        let mut loop_state = CaptureLoopState::new(&state);

        // Open the envelope fully over one 10 ms frame (attack is 6 ms = 288 samples).
        let mut open_frame = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(&mut open_frame, true, false, false, 1.0, &mut loop_state);
        assert_eq!(loop_state.gate_envelope.current_gain(), 1.0);
        assert!(open_frame.iter().any(|&s| s != 0));

        // 1. ForcePttRelease -> 0 samples of leakage and envelope snapped to silent.
        {
            let mut vg = state.voice_gate.lock().expect("voice_gate lock");
            vg.force_release();
            let out = vg.evaluate(&[12_000_i16; FRAME_SAMPLES_10MS], Instant::now());
            let cut = vg.take_force_cut();
            assert!(!out.transmitting);
            assert!(cut);
            let mut cut_frame = [12_000_i16; FRAME_SAMPLES_10MS];
            apply_capture_gate_and_gain(
                &mut cut_frame,
                out.transmitting,
                false,
                cut,
                1.0,
                &mut loop_state,
            );
            assert!(
                cut_frame.iter().all(|&s| s == 0),
                "ForcePttRelease leaked non-zero audio samples"
            );
            assert!(loop_state.gate_envelope.is_silent());
        }

        // 2. Re-open, then explicit Mute -> 0 samples of leakage and envelope snapped to silent.
        let mut reopen = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(&mut reopen, true, false, false, 1.0, &mut loop_state);
        assert_eq!(loop_state.gate_envelope.current_gain(), 1.0);

        state.set_mic_muted(true);
        let mut muted_frame = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(
            &mut muted_frame,
            true,
            state.mic_muted() || state.deafened(),
            false,
            1.0,
            &mut loop_state,
        );
        assert!(
            muted_frame.iter().all(|&s| s == 0),
            "Mute leaked non-zero audio samples"
        );
        assert!(loop_state.gate_envelope.is_silent());

        // 3. Re-open, then Deafen -> 0 samples of leakage and envelope snapped to silent.
        state.set_mic_muted(false);
        let mut reopen2 = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(&mut reopen2, true, false, false, 1.0, &mut loop_state);
        assert_eq!(loop_state.gate_envelope.current_gain(), 1.0);

        state.set_deafened(true);
        let mut deafened_frame = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(
            &mut deafened_frame,
            true,
            state.mic_muted() || state.deafened(),
            false,
            1.0,
            &mut loop_state,
        );
        assert!(
            deafened_frame.iter().all(|&s| s == 0),
            "Deafen leaked non-zero audio samples"
        );
        assert!(loop_state.gate_envelope.is_silent());

        // 4. Normal VAD / non-emergency close preserves smooth 35 ms fade-out.
        state.set_deafened(false);
        state.set_mic_muted(false);
        let mut reopen3 = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(&mut reopen3, true, false, false, 1.0, &mut loop_state);
        assert_eq!(loop_state.gate_envelope.current_gain(), 1.0);

        let mut vad_fade = [12_000_i16; FRAME_SAMPLES_10MS];
        apply_capture_gate_and_gain(&mut vad_fade, false, false, false, 1.0, &mut loop_state);
        assert!(
            vad_fade[0] > vad_fade[FRAME_SAMPLES_10MS - 1] && vad_fade[FRAME_SAMPLES_10MS - 1] > 0,
            "normal VAD close should smoothly fade out rather than hard-cut"
        );
    }

    #[test]
    fn timed_out_audio_stream_open_reaps_thread_via_spawn_blocking() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            for label in ["capture", "playout"] {
                let before = TIMED_OUT_REAPER_JOINED_COUNT.load(Ordering::Acquire);
                let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
                let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
                let stop_flag = Arc::new(AtomicBool::new(false));
                let primary_wake = Arc::new(AudioWakeSignal::new());
                let secondary_wake = (label == "playout").then(|| Arc::new(AudioWakeSignal::new()));
                let saw_stop = Arc::new(AtomicBool::new(false));
                let exited = Arc::new(AtomicBool::new(false));

                let stop_for_thread = Arc::clone(&stop_flag);
                let saw_stop_for_thread = Arc::clone(&saw_stop);
                let exited_for_thread = Arc::clone(&exited);
                let handle = thread::Builder::new()
                    .name(format!("rudis-test-blocking-{label}-open"))
                    .spawn(move || {
                        let _ = unblock_rx.recv_timeout(Duration::from_secs(5));
                        let _ = ready_tx.send(Ok(()));
                        if stop_for_thread.load(Ordering::Acquire) {
                            saw_stop_for_thread.store(true, Ordering::Release);
                        }
                        exited_for_thread.store(true, Ordering::Release);
                    })
                    .expect("spawn blocking opener test thread");

                let res = await_audio_thread_ready(
                    ready_rx,
                    handle,
                    &stop_flag,
                    &primary_wake,
                    secondary_wake.as_deref(),
                    Duration::from_millis(30),
                    label,
                );
                assert_eq!(
                    res.expect_err("blocking opener must time out"),
                    format!("timed out waiting for audio {label} stream READY")
                );
                assert!(
                    stop_flag.load(Ordering::Acquire),
                    "timeout must set stop_flag so late opener exits immediately"
                );

                // Release the blocked opener and verify the spawn_blocking reaper joins it.
                unblock_tx.send(()).expect("unblock opener thread");
                let deadline = Instant::now() + Duration::from_secs(2);
                while TIMED_OUT_REAPER_JOINED_COUNT.load(Ordering::Acquire) <= before {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for spawn_blocking reaper to join {label} thread"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(
                    exited.load(Ordering::Acquire),
                    "reaped {label} thread must have finished executing"
                );
                assert!(
                    saw_stop.load(Ordering::Acquire),
                    "reaped {label} thread must observe stop_flag after unblock"
                );
            }
        });
    }

    #[test]
    fn desktop_muted_and_ptt_released_skip_fe_keep_aec_and_emit_zero_mic_level_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        // Process active loud frames past STFT warmup so a non-zero LocalMicLevel is emitted
        // and `last_emitted_zero` becomes false before muting.
        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];
        for _ in 0..4 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            loop_state.last_level_emit = None;
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
        }
        assert!(loop_state.noise_suppressor.fe_calls() >= 4);
        assert_eq!(loop_state.apm_process_calls, 4);
        assert!(!loop_state.last_emitted_zero);

        // Mute mic: FE must be skipped, APM (AEC + HPF, effective_apm_ns = false) must keep running,
        // and LocalMicLevel { level: 0.0 } must be emitted exactly once.
        audio_state.set_mic_muted(true);
        let fe_before_mute = loop_state.noise_suppressor.fe_calls();
        let apm_before_mute = loop_state.apm_process_calls;
        let emits_before_mute = loop_state.emitted_mic_levels.len();
        for _ in 0..10 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before_mute,
            "mic_muted must skip FastEnhancer-M"
        );
        assert_eq!(
            loop_state.apm_process_calls,
            apm_before_mute + 10,
            "mic_muted must keep WebRTC APM (AEC) running"
        );
        assert!(!loop_state.last_effective_apm_ns);
        assert_eq!(
            &loop_state.emitted_mic_levels[emits_before_mute..],
            &[0.0],
            "mic_muted must emit LocalMicLevel 0.0 exactly once"
        );

        // Unmute and switch to released PTT (after PTT_HOLD_MS): FE skipped, APM keeps running.
        audio_state.set_mic_muted(false);
        {
            let mut vg = audio_state.voice_gate.lock().unwrap();
            vg.set_mode(VoiceMode::PushToTalk { active: false });
            vg.reset();
        }
        let fe_before_ptt = loop_state.noise_suppressor.fe_calls();
        let apm_before_ptt = loop_state.apm_process_calls;
        let emits_before_ptt = loop_state.emitted_mic_levels.len();
        for _ in 0..5 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before_ptt,
            "released PTT after hold must skip FastEnhancer-M"
        );
        assert_eq!(
            loop_state.apm_process_calls,
            apm_before_ptt + 5,
            "released PTT after hold must keep WebRTC APM (AEC) running"
        );
        assert_eq!(
            loop_state.emitted_mic_levels.len(),
            emits_before_ptt,
            "already-zero mic level must not re-emit on released PTT"
        );
    }

    #[test]
    fn desktop_deafened_skips_both_fe_and_apm() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];
        for _ in 0..4 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            loop_state.last_level_emit = None;
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
        }
        assert!(!loop_state.last_emitted_zero);

        audio_state.set_deafened(true);
        let fe_before = loop_state.noise_suppressor.fe_calls();
        let apm_before = loop_state.apm_process_calls;
        let emits_before = loop_state.emitted_mic_levels.len();
        for _ in 0..10 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before,
            "deafened must skip FastEnhancer-M"
        );
        assert_eq!(
            loop_state.apm_process_calls, apm_before,
            "deafened must skip WebRTC APM"
        );
        assert_eq!(
            &loop_state.emitted_mic_levels[emits_before..],
            &[0.0],
            "deafened must emit LocalMicLevel 0.0 exactly once"
        );
    }

    #[test]
    fn vad_minus42_dbfs_threshold_unaffected_by_minus60_silence_bypass() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        // 1) Drive deep silence (-65 dBFS) past 500 ms hold + 3 drain frames:
        //    FE stops being called, APM (AEC) continues running, output is zero.
        for _ in 0..55 {
            let mut quiet = [18_i16; FRAME_SAMPLES_10MS];
            process_and_publish_capture_frame(
                &mut quiet,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(quiet.iter().all(|&s| s == 0));
        }
        let fe_after_enter_bypass = loop_state.noise_suppressor.fe_calls();
        let apm_after_enter_bypass = loop_state.apm_process_calls;
        for _ in 0..10 {
            let mut quiet = [18_i16; FRAME_SAMPLES_10MS];
            process_and_publish_capture_frame(
                &mut quiet,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(quiet.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_after_enter_bypass,
            "deep silence (-65 dBFS) must bypass FastEnhancer-M"
        );
        assert_eq!(
            loop_state.apm_process_calls,
            apm_after_enter_bypass + 10,
            "deep silence must keep WebRTC APM (AEC) running"
        );

        // 2) Signal at ~ -48 dBFS (above -60 dBFS bypass, below -42 dBFS VAD):
        //    wakes FE, but VAD (-42 dBFS) must remain closed.
        let mut phase = 0.0_f64;
        let mut sub_vad = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            0.0056,
            &mut sub_vad,
        );
        process_and_publish_capture_frame(
            &mut sub_vad,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(
            loop_state.noise_suppressor.fe_calls() > fe_after_enter_bypass,
            "-48 dBFS signal must wake FastEnhancer-M from -60 dBFS silence bypass"
        );
        assert!(
            sub_vad.iter().all(|&s| s == 0),
            "-48 dBFS signal must stay gated closed by -42 dBFS VAD threshold"
        );

        // 3) Speech at ~ -20 dBFS (well above -42 dBFS VAD): must open and transmit non-zero audio.
        let mut transmitted = false;
        for _ in 0..4 {
            let mut loud = [0_i16; FRAME_SAMPLES_10MS];
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.15,
                &mut loud,
            );
            process_and_publish_capture_frame(
                &mut loud,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            if loud.iter().any(|&s| s != 0) {
                transmitted = true;
            }
        }
        assert!(
            transmitted,
            "speech above -42 dBFS must open VAD and transmit audio"
        );
    }

    #[test]
    fn vad_silence_bypass_engages_after_1500ms_and_wakes_with_preroll() {
        assert!((vad_silence_bypass_threshold_db(-40.0) - (-52.0)).abs() < 1e-6);
        assert!((vad_silence_bypass_threshold_db(-45.0) - (-55.0)).abs() < 1e-6);
        assert!((vad_silence_bypass_threshold_db(-30.0) - (-52.0)).abs() < 1e-6);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -40.0,
            },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        // ~ -54 dBFS tone (RMS = 0.0028 / sqrt(2) ~= -54.07 dBFS):
        // above -60 dBFS deep-silence bypass, below min(-52, -40 - 10) = -52 dBFS.
        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];

        // 1) First 150 frames (< 1.5 s before frame 150 completes): VAD-aware bypass must NOT engage.
        for _ in 0..VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.0028,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            u64::from(VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES),
            "closed VAD < 1.5 s must keep running FastEnhancer-M on -54 dBFS noise"
        );

        // 2) After >= 1.5 s of closed VAD: -54 dBFS noise must bypass FastEnhancer-M while
        //    keeping WebRTC APM (AEC) running.
        let fe_before_bypass = loop_state.noise_suppressor.fe_calls();
        let apm_before_bypass = loop_state.apm_process_calls;
        for _ in 0..10 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.0028,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before_bypass,
            "closed VAD >= 1.5 s with -54 dBFS noise must bypass FastEnhancer-M"
        );
        assert_eq!(
            loop_state.apm_process_calls,
            apm_before_bypass + 10,
            "VAD-aware silence bypass must keep WebRTC APM (AEC) running"
        );

        // 3) Speech onset (~ -20 dBFS): must immediately wake FastEnhancer-M with 20 ms
        //    (2 frames) pre-roll warmup + current frame (3 FE calls on wake) and transmit.
        let mut speech = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            0.15,
            &mut speech,
        );
        process_and_publish_capture_frame(
            &mut speech,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before_bypass + (VAD_SILENCE_BYPASS_PREROLL_FRAMES as u64) + 1,
            "waking from VAD-aware silence bypass must run 20 ms pre-roll warmup + current frame"
        );
        let mut transmitted = speech.iter().any(|&s| s != 0);
        for _ in 0..3 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.15,
                &mut speech,
            );
            process_and_publish_capture_frame(
                &mut speech,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            if speech.iter().any(|&s| s != 0) {
                transmitted = true;
            }
        }
        assert!(
            transmitted,
            "speech above -40 dBFS must open VAD and transmit audio after wake"
        );
    }

    #[test]
    fn vad_silence_bypass_respects_threshold_and_ptt_mode() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -40.0,
            },
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);

        // 1) Loud room noise at ~ -45 dBFS (RMS = 0.008 / sqrt(2) ~= -44.95 dBFS):
        //    below -40 dBFS VAD, but above min(-52, -40 - 10) = -52 dBFS -> must NOT bypass.
        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];
        let frames = VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES + 20;
        for _ in 0..frames {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.008,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            u64::from(frames),
            "-45 dBFS noise above min(-52, -50) must not trigger VAD-aware silence bypass"
        );

        // 2) Active PushToTalk with -54 dBFS noise: must preserve strictly -60 dBFS behavior.
        if let Ok(mut vg) = audio_state.voice_gate.lock() {
            vg.set_mode(VoiceMode::PushToTalk { active: true });
        }
        let fe_before_ptt = loop_state.noise_suppressor.fe_calls();
        for _ in 0..frames {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.0028,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
        }
        assert_eq!(
            loop_state.noise_suppressor.fe_calls(),
            fe_before_ptt + u64::from(frames),
            "active PTT must not trigger VAD-aware silence bypass on -54 dBFS noise"
        );
    }

    #[test]
    fn vad_silence_bypass_jitter_around_minus52_dbfs_does_not_reenter_during_hold() {
        let voice_mode = Some(VoiceMode::Vad {
            threshold_db: -40.0,
        });
        let threshold_db = vad_silence_bypass_threshold_db(-40.0);
        assert!((threshold_db - (-52.0)).abs() < 1e-6);

        let below_frame = [81_i16; FRAME_SAMPLES_10MS]; // ~ -52.14 dBFS
        let above_frame = [83_i16; FRAME_SAMPLES_10MS]; // ~ -51.93 dBFS
        let (_, below_db) = compute_rms_and_db(&below_frame);
        let (_, above_db) = compute_rms_and_db(&above_frame);
        assert!(
            below_db < threshold_db && below_db > -52.5,
            "expected ~ -52.1 dBFS, got {below_db:.2}"
        );
        assert!(
            above_db > threshold_db && above_db < -51.5,
            "expected ~ -51.9 dBFS, got {above_db:.2}"
        );

        let mut bypass = VadSilenceBypassState::new();
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);

        // 1) Drive VAD closed for 1.5 s with below-threshold noise, then enter bypass for 2 frames.
        for _ in 0..VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES {
            let mut frame = below_frame;
            bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
            bypass.record_gate_outcome(voice_mode, false);
        }
        let fe_before_bypass = suppressor.fe_calls();
        for _ in 0..2 {
            let mut frame = below_frame;
            bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
            bypass.record_gate_outcome(voice_mode, false);
        }
        assert!(bypass.bypassed, "expected VAD silence bypass to be engaged");
        assert_eq!(suppressor.fe_calls(), fe_before_bypass);

        // 2) Wake on a -51.9 dBFS frame: warms up 2 pre-roll frames + current frame (3 FE calls).
        let mut wake_frame = above_frame;
        bypass.process_frame(&mut wake_frame, voice_mode, &mut suppressor);
        bypass.record_gate_outcome(voice_mode, false);
        assert!(!bypass.bypassed);
        assert_eq!(
            suppressor.fe_calls(),
            fe_before_bypass + (VAD_SILENCE_BYPASS_PREROLL_FRAMES as u64) + 1
        );

        // 3) Alternate -52.1 / -51.9 dBFS past hold and min-closed windows:
        //    must not re-enter bypass or trigger 3x FastEnhancer call spikes.
        for step in 0..(VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES + VAD_SILENCE_BYPASS_HOLD_FRAMES) {
            let fe_before = suppressor.fe_calls();
            let mut frame = if step % 2 == 0 {
                below_frame
            } else {
                above_frame
            };
            bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
            bypass.record_gate_outcome(voice_mode, false);
            assert!(
                !bypass.bypassed,
                "jitter around -52 dBFS must not re-enter bypass at step {step}"
            );
            assert_eq!(
                suppressor.fe_calls() - fe_before,
                1,
                "jitter around -52 dBFS must invoke FastEnhancer once per frame at step {step}"
            );
        }

        // 4) Even continuous -52.1 dBFS after wake must stay active during the hold window.
        let mut wake_again = above_frame;
        bypass.process_frame(&mut wake_again, voice_mode, &mut suppressor);
        bypass.record_gate_outcome(voice_mode, false);
        for step in 0..VAD_SILENCE_BYPASS_HOLD_FRAMES {
            let fe_before = suppressor.fe_calls();
            let mut frame = below_frame;
            bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
            bypass.record_gate_outcome(voice_mode, false);
            assert!(
                !bypass.bypassed,
                "must stay active during hold period after wake (step {step})"
            );
            assert_eq!(suppressor.fe_calls() - fe_before, 1);
        }
    }

    #[test]
    fn vad_silence_bypass_wake_with_single_deep_silence_preroll_warms_exact_one_frame() {
        let voice_mode = Some(VoiceMode::Vad {
            threshold_db: -40.0,
        });
        let deep_silence = [18_i16; FRAME_SAMPLES_10MS]; // ~ -65.2 dBFS (< -60 dBFS)
        let wake_speech = [4000_i16; FRAME_SAMPLES_10MS]; // ~ -18.3 dBFS
        let (_, deep_db) = compute_rms_and_db(&deep_silence);
        assert!(deep_db < -60.0, "expected < -60 dBFS, got {deep_db:.2}");

        let mut bypass = VadSilenceBypassState::new();
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);

        // 1) Run 1.5 s of < -60 dBFS deep silence so internal FastEnhancer silence bypass
        //    enters SilencePhase::Bypassed and VAD closed_frames reaches min threshold.
        for _ in 0..VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES {
            let mut frame = deep_silence;
            bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
            bypass.record_gate_outcome(voice_mode, false);
        }
        assert!(!bypass.bypassed);
        let fe_after_internal_bypass = suppressor.fe_calls();
        assert!(
            fe_after_internal_bypass < u64::from(VAD_SILENCE_BYPASS_MIN_CLOSED_FRAMES),
            "internal -60 dBFS silence bypass should have engaged during 1.5 s of deep silence"
        );

        // 2) Single deep-silence frame enters VAD-aware bypass with preroll_len == 1.
        let mut bypassed_frame = deep_silence;
        bypass.process_frame(&mut bypassed_frame, voice_mode, &mut suppressor);
        bypass.record_gate_outcome(voice_mode, false);
        assert!(bypass.bypassed);
        assert_eq!(bypass.preroll_len, 1);
        assert!(bypassed_frame.iter().all(|&s| s == 0));
        assert_eq!(suppressor.fe_calls(), fe_after_internal_bypass);

        // 3) Wake immediately on speech: must unconditionally warm up ONLY the 1 accumulated
        //    < -60 dBFS pre-roll frame via process_10ms (exiting internal SilencePhase::Bypassed)
        //    plus the current frame = exactly 2 FastEnhancer calls.
        let mut frame = wake_speech;
        bypass.process_frame(&mut frame, voice_mode, &mut suppressor);
        bypass.record_gate_outcome(voice_mode, true);
        assert!(!bypass.bypassed);
        assert_eq!(bypass.preroll_len, 0);
        assert_eq!(
            suppressor.fe_calls(),
            fe_after_internal_bypass + 2,
            "wake with preroll_len == 1 must run exactly 1 pre-roll frame + 1 current frame"
        );
    }

    #[test]
    fn desktop_mic_muted_and_ptt_preserve_apm_ns_in_webrtc_clean_mode() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        // `ai_noise_suppression = false` -> `NoiseSuppressionMode::WebRtcClean`,
        // where `vp.effective_apm_noise_suppression() == true`.
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::Vad {
                threshold_db: -42.0,
            },
            false,
            false,
            1.0,
            1.0,
            false,
        ));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            TARGET_SAMPLE_RATE,
            1,
            NATIVE_AUDIO_SOURCE_QUEUE_MS,
        );
        let mut loop_state = CaptureLoopState::new(&audio_state);
        assert!(
            loop_state.last_effective_apm_ns,
            "WebRtcClean must start with effective_apm_ns = true"
        );
        assert!(audio_state.apm_applied_ns());

        let mut phase = 0.0_f64;
        let mut frame = [0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            0.25,
            &mut frame,
        );
        process_and_publish_capture_frame(
            &mut frame,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(loop_state.last_effective_apm_ns);
        assert!(audio_state.apm_applied_ns());

        // Mute mic: Fast-path B must keep `effective_apm_ns == true` so WebRTC APM is not
        // recreated (preserving AEC state) on mute/unmute.
        audio_state.set_mic_muted(true);
        for _ in 0..3 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert!(
            loop_state.last_effective_apm_ns,
            "mic_muted in WebRtcClean must not flip effective_apm_ns to false (recreating APM)"
        );
        assert!(audio_state.apm_applied_ns());

        // Released PTT after hold must likewise preserve `effective_apm_ns == true`.
        audio_state.set_mic_muted(false);
        {
            let mut vg = audio_state.voice_gate.lock().unwrap();
            vg.set_mode(VoiceMode::PushToTalk { active: false });
            vg.reset();
        }
        for _ in 0..3 {
            fill_synthetic_tone_pcm(
                &mut phase,
                SYNTHETIC_TONE_FREQ_HZ,
                TARGET_SAMPLE_RATE,
                0.25,
                &mut frame,
            );
            process_and_publish_capture_frame(
                &mut frame,
                &audio_state,
                &audio_metrics,
                &audio_source,
                rt.handle(),
                &mut loop_state,
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert!(
            loop_state.last_effective_apm_ns,
            "released PTT in WebRtcClean must not flip effective_apm_ns to false (recreating APM)"
        );
        assert!(audio_state.apm_applied_ns());
    }

    #[test]
    fn stream_recovery_backoff_and_default_device_fallback() {
        assert_eq!(stream_recovery_backoff(0), Duration::from_millis(200));
        assert_eq!(stream_recovery_backoff(1), Duration::from_millis(500));
        assert_eq!(stream_recovery_backoff(2), Duration::from_millis(1000));
        assert_eq!(stream_recovery_backoff(3), Duration::from_millis(2000));
        assert_eq!(stream_recovery_backoff(10), Duration::from_millis(2000));

        let stop_flag = AtomicBool::new(false);
        let mut waits = Vec::new();
        let mut attempted_devices = Vec::new();

        let recovered = reopen_failed_audio_stream_with_wait(
            "capture",
            Some("usb-mic-1"),
            &stop_flag,
            |d| {
                waits.push(d);
                true
            },
            |dev| {
                attempted_devices.push(dev.map(str::to_owned));
                if attempted_devices.len() < 3 {
                    Err("device disconnected")
                } else {
                    Ok("recovered-stream")
                }
            },
        );

        assert_eq!(recovered, Some("recovered-stream"));
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(200),
                Duration::from_millis(500),
                Duration::from_millis(1000),
            ]
        );
        assert_eq!(
            attempted_devices,
            vec![Some("usb-mic-1".to_string()), None, None]
        );

        let stop_during_wait = AtomicBool::new(false);
        let mut attempts_after_stop = 0usize;
        let cancelled = reopen_failed_audio_stream_with_wait(
            "playout",
            Some("usb-headset"),
            &stop_during_wait,
            |_| {
                stop_during_wait.store(true, Ordering::Release);
                false
            },
            |_| -> Result<(), &str> {
                attempts_after_stop += 1;
                Ok(())
            },
        );
        assert!(cancelled.is_none());
        assert_eq!(attempts_after_stop, 0);
    }

    #[test]
    fn adaptive_mixer_buffer_starts_at_20ms_and_ignores_rare_underruns() {
        let mut buf = AdaptiveMixerBuffer::new();
        assert_eq!(buf.target_frames(), 2);
        assert_eq!(buf.target_samples(), TARGET_MIXER_BUFFER_SAMPLES);
        assert_eq!(buf.target_samples(), FRAME_SAMPLES_10MS * 2);

        let t0 = Instant::now();
        assert!(!buf.record_underrun(t0));
        assert!(!buf.record_underrun(t0 + Duration::from_secs(1)));
        assert_eq!(buf.target_frames(), 2);

        // Once the first two underruns age out of the 5 s window, another 1-2 rare underruns
        // still must not trigger a step-up.
        assert!(!buf.record_underrun(t0 + Duration::from_millis(6_100)));
        assert!(!buf.record_underrun(t0 + Duration::from_secs(7)));
        assert_eq!(buf.target_frames(), 2);
        assert_eq!(buf.target_samples(), FRAME_SAMPLES_10MS * 2);
    }

    #[test]
    fn adaptive_mixer_buffer_steps_up_20_to_30_to_40ms_with_cooldown_and_cap() {
        let mut buf = AdaptiveMixerBuffer::new();
        let t0 = Instant::now();

        // First burst of 3 underruns within 5 s: 20 ms -> 30 ms.
        assert!(!buf.record_underrun(t0));
        assert!(!buf.record_underrun(t0 + Duration::from_millis(500)));
        assert!(buf.record_underrun(t0 + Duration::from_secs(1)));
        assert_eq!(buf.target_frames(), 3);
        assert_eq!(buf.target_samples(), FRAME_SAMPLES_10MS * 3);

        // Another burst inside the cooldown window must not jump immediately to 40 ms.
        assert!(!buf.record_underrun(t0 + Duration::from_millis(1_500)));
        assert!(!buf.record_underrun(t0 + Duration::from_secs(2)));
        assert!(!buf.record_underrun(t0 + Duration::from_millis(2_500)));
        assert_eq!(buf.target_frames(), 3);

        // After cooldown elapses and the suppressed burst ages out of the 5 s window,
        // a new burst steps up: 30 ms -> 40 ms.
        let t_after_cooldown = t0 + Duration::from_secs(8);
        assert!(!buf.record_underrun(t_after_cooldown));
        assert!(!buf.record_underrun(t_after_cooldown + Duration::from_millis(300)));
        assert!(buf.record_underrun(t_after_cooldown + Duration::from_millis(600)));
        assert_eq!(buf.target_frames(), 4);
        assert_eq!(buf.target_samples(), FRAME_SAMPLES_10MS * 4);
        assert!(buf.target_samples() <= MAX_MIXER_BUFFER_SAMPLES);

        // Further underruns after cooldown must respect the 40 ms ceiling.
        let t_capped = t_after_cooldown + Duration::from_secs(6);
        assert!(!buf.record_underruns(t_capped, 5));
        assert_eq!(buf.target_frames(), 4);
        assert_eq!(buf.target_samples(), FRAME_SAMPLES_10MS * 4);
    }

    #[test]
    fn adaptive_mixer_buffer_steps_down_40_to_30_to_20ms_after_clean_playout() {
        let mut buf = AdaptiveMixerBuffer::new();
        let t0 = Instant::now();

        // Raise to 40 ms (4 frames).
        assert!(buf.record_underruns(t0, 3));
        assert_eq!(buf.target_frames(), 3);
        assert!(buf.record_underruns(t0 + Duration::from_secs(5), 3));
        assert_eq!(buf.target_frames(), 4);

        // 29.99 s of clean ticks is not enough; an underrun resets the clean counter.
        for _ in 0..(ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS - 1) {
            assert!(!buf.on_active_playout_tick());
        }
        assert_eq!(buf.target_frames(), 4);
        assert!(!buf.record_underrun(t0 + Duration::from_secs(35)));

        // Full 30 s of clean active ticks steps down: 40 ms -> 30 ms.
        for _ in 0..(ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS - 1) {
            assert!(!buf.on_active_playout_tick());
        }
        assert!(buf.on_active_playout_tick());
        assert_eq!(buf.target_frames(), 3);

        // Another 30 s of clean active ticks steps down: 30 ms -> 20 ms.
        for _ in 0..(ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS - 1) {
            assert!(!buf.on_active_playout_tick());
        }
        assert!(buf.on_active_playout_tick());
        assert_eq!(buf.target_frames(), 2);

        // Stays clamped at 20 ms floor.
        for _ in 0..ADAPTIVE_MIXER_CLEAN_STEP_DOWN_TICKS {
            assert!(!buf.on_active_playout_tick());
        }
        assert_eq!(buf.target_frames(), 2);
    }

    #[test]
    fn adaptive_mixer_buffer_reset_restores_20ms_and_clears_history() {
        let mut buf = AdaptiveMixerBuffer::new();
        let t0 = Instant::now();

        assert!(buf.record_underruns(t0, 3));
        assert!(buf.record_underruns(t0 + Duration::from_secs(5), 3));
        assert_eq!(buf.target_frames(), 4);

        // Add partial underrun history before reset.
        assert!(!buf.record_underrun(t0 + Duration::from_secs(6)));
        assert!(!buf.record_underrun(t0 + Duration::from_secs(7)));

        buf.reset();
        assert_eq!(buf.target_frames(), 2);
        assert_eq!(buf.target_samples(), TARGET_MIXER_BUFFER_SAMPLES);

        // One underrun right after reset must not combine with pre-reset history.
        assert!(!buf.record_underrun(t0 + Duration::from_secs(8)));
        assert_eq!(buf.target_frames(), 2);
    }
}
