//! Voice noise suppression configuration and built-in FastEnhancer-M neural denoiser.
//!
//! `FastEnhancer-M` (`faster-enhancer.c`) is compiled and linked when
//! `feature = "fast-enhancer"` and `cfg(has_fast_enhancer)` are both active. Lightweight builds
//! (`--no-default-features`) and targets without a supported C toolchain compile cleanly and
//! transparently fall back to WebRTC APM noise suppression.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
use std::sync::{Mutex, TryLockError, atomic::AtomicBool};
#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
use std::time::{Duration, Instant};

use crate::FRAME_SAMPLES_10MS;

/// Maximum number of samples accepted by [`VoiceNoiseSuppressor::process_samples`].
pub const MAX_PROCESS_SAMPLES: usize = 4800;

/// Error returned by [`VoiceNoiseSuppressor::process_samples`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenoiseError {
    /// Sample buffer length was outside `1..=MAX_PROCESS_SAMPLES`.
    InvalidFrameLen,
}

impl fmt::Display for DenoiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFrameLen => {
                write!(
                    f,
                    "sample slice length must be within 1..={MAX_PROCESS_SAMPLES}"
                )
            }
        }
    }
}

impl std::error::Error for DenoiseError {}

/// Outcome of a non-blocking [`FeEngineSlot::try_process_samples`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeProcessOutcome {
    /// Samples were processed by FastEnhancer-M.
    Processed,
    /// Global FastEnhancer slot was locked by another thread; samples left untouched.
    BusyPassthrough,
    /// FastEnhancer exceeded the real-time frame budget for 5 consecutive frames.
    FallbackToWebRtcNs,
    /// FastEnhancer is not compiled in or failed CPU initialization; samples left untouched.
    Unavailable,
}

/// Silence RMS threshold (dBFS) below which [`VoiceNoiseSuppressor::process_10ms_with_silence_bypass`]
/// counts consecutive silent frames before bypassing `FastEnhancer-M`.
pub const SILENCE_BYPASS_THRESHOLD_DB: f32 = -60.0;
/// Number of consecutive 10 ms silent frames (500 ms) before draining and bypassing `FastEnhancer-M`.
pub const SILENCE_HOLD_FRAMES: u32 = 50;
/// Number of silent drain frames (30 ms) run through `FastEnhancer-M` to flush STFT/GRU state cleanly.
pub const SILENCE_DRAIN_FRAMES: u8 = 3;
/// Number of 10 ms frames (20 ms) kept in the circular pre-roll buffer to warm STFT/GRU on wake.
pub const SILENCE_PREROLL_FRAMES: usize = 2;

/// Outcome of [`VoiceNoiseSuppressor::process_10ms_with_silence_bypass`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenoiseFrameOutcome {
    /// Frame was processed normally (or neural mode is disabled).
    Processed,
    /// Deep silence bypassed `FastEnhancer-M` and zeroed the frame after draining.
    BypassedSilence,
    /// Transitional silent drain frame run through `FastEnhancer-M` to flush STFT/GRU state.
    DrainFrame,
}

/// Noise suppression backend / profile for microphone capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NoiseSuppressionMode {
    /// No noise suppression (WebRTC APM high-pass filter remains enabled).
    Off,
    /// WebRTC APM noise suppression + high-pass filter (0 ms extra latency).
    WebRtcClean,
    /// Built-in FastEnhancer-M neural denoiser + WebRTC APM high-pass filter (~14.7 ms latency).
    ///
    /// Automatically falls back to `WebRtcClean` when FastEnhancer is not compiled in or
    /// fails CPU feature initialization (e.g. x86_64 host without AVX2/FMA3/F16C).
    #[default]
    FastEnhancer,
}

impl NoiseSuppressionMode {
    /// All supported noise suppression modes in discriminant order.
    pub const ALL: [Self; 3] = [Self::Off, Self::WebRtcClean, Self::FastEnhancer];

    /// Encodes mode as a compact `u8` discriminant (`0..=2`).
    #[inline]
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::WebRtcClean => 1,
            Self::FastEnhancer => 2,
        }
    }

    /// Decodes a `u8` discriminant (`0..=2`), returning `None` for unknown values.
    #[inline]
    #[must_use]
    pub const fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Off),
            1 => Some(Self::WebRtcClean),
            2 => Some(Self::FastEnhancer),
            _ => None,
        }
    }

    /// Static (configured) WebRTC APM noise suppression flag for this mode.
    #[inline]
    #[must_use]
    pub const fn apm_noise_suppression(self) -> bool {
        matches!(self, Self::WebRtcClean)
    }

    /// Effective WebRTC APM noise suppression flag, accounting for FastEnhancer fallback
    /// when the neural backend is unavailable at compile time or failed CPU init at runtime.
    #[inline]
    #[must_use]
    pub fn effective_apm_noise_suppression(self) -> bool {
        match self {
            Self::Off => false,
            Self::WebRtcClean => true,
            Self::FastEnhancer => !fast_enhancer_available(),
        }
    }

    /// Whether WebRTC APM's high-pass filter should be enabled.
    #[inline]
    #[must_use]
    pub const fn apm_high_pass_filter(self) -> bool {
        match self {
            Self::Off | Self::WebRtcClean | Self::FastEnhancer => true,
        }
    }

    /// Whether this mode requests the neural FastEnhancer stage after WebRTC APM.
    #[inline]
    #[must_use]
    pub const fn uses_neural(self) -> bool {
        matches!(self, Self::FastEnhancer)
    }
}

const PACKED_MODE_MASK: u32 = 0x07;
const PACKED_AGC_BIT: u32 = 1 << 8;
const PACKED_VALID_MASK: u32 = PACKED_MODE_MASK | PACKED_AGC_BIT;

/// Compact voice-processing configuration suitable for lock-free `AtomicU32` storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceProcessingConfig {
    pub noise_mode: NoiseSuppressionMode,
    pub agc_enabled: bool,
}

impl VoiceProcessingConfig {
    /// Packs configuration into a `u32` for lock-free atomic sharing.
    #[inline]
    #[must_use]
    pub const fn pack_u32(self) -> u32 {
        let mode = self.noise_mode.to_u8() as u32;
        let agc = if self.agc_enabled { PACKED_AGC_BIT } else { 0 };
        mode | agc
    }

    /// Unpacks configuration from a `u32`, falling back to `Self::default()` if unknown/garbage
    /// bits or an invalid mode discriminant are present.
    #[inline]
    #[must_use]
    pub const fn unpack_u32(packed: u32) -> Self {
        if (packed & !PACKED_VALID_MASK) != 0 {
            return Self {
                noise_mode: NoiseSuppressionMode::FastEnhancer,
                agc_enabled: false,
            };
        }
        let Some(noise_mode) = NoiseSuppressionMode::from_u8((packed & PACKED_MODE_MASK) as u8)
        else {
            return Self {
                noise_mode: NoiseSuppressionMode::FastEnhancer,
                agc_enabled: false,
            };
        };
        Self {
            noise_mode,
            agc_enabled: (packed & PACKED_AGC_BIT) != 0,
        }
    }

    /// Static WebRTC APM noise suppression flag for the configured mode.
    #[inline]
    #[must_use]
    pub const fn apm_noise_suppression(self) -> bool {
        self.noise_mode.apm_noise_suppression()
    }

    /// Effective WebRTC APM noise suppression flag, enabling APM NS as fallback if
    /// FastEnhancer is unavailable.
    #[inline]
    #[must_use]
    pub fn effective_apm_noise_suppression(self) -> bool {
        self.noise_mode.effective_apm_noise_suppression()
    }

    /// Whether WebRTC APM high-pass filter should be enabled.
    #[inline]
    #[must_use]
    pub const fn apm_high_pass_filter(self) -> bool {
        self.noise_mode.apm_high_pass_filter()
    }

    /// Whether neural post-processing is requested.
    #[inline]
    #[must_use]
    pub const fn uses_neural(self) -> bool {
        self.noise_mode.uses_neural()
    }
}

/// Returns `true` if FastEnhancer is compiled in and has not failed runtime CPU initialization.
#[inline]
#[must_use]
pub fn fast_enhancer_available() -> bool {
    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    {
        !FE_INIT_FAILED.load(Ordering::Acquire)
    }
    #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
    {
        false
    }
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
mod ffi {
    use core::ffi::{c_int, c_void};

    pub(super) const FE_FRAME_SIZE: usize = 320;

    #[repr(C, align(64))]
    pub(super) struct AlignedWeights<const N: usize>(pub(super) [u8; N]);

    const FE_WEIGHTS_Q8_LEN: usize =
        include_bytes!("../vendor/faster-enhancer/weights/fe.q8").len();
    pub(super) static FE_WEIGHTS_Q8: AlignedWeights<FE_WEIGHTS_Q8_LEN> =
        AlignedWeights(*include_bytes!("../vendor/faster-enhancer/weights/fe.q8"));

    unsafe extern "C" {
        pub(super) fn fe_init(weights_blob: *const c_void, weights_size: c_int) -> c_int;
        pub(super) fn fe_free();
        pub(super) fn fe_run(input: *const f32, output: *mut f32);
        pub(super) fn fe_reset();
    }
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
static FE_INIT_FAILED: AtomicBool = AtomicBool::new(false);

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
const ADAPTER_PREFILL_10MS: usize = 160;
#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
const ADAPTER_PREFILL_ARBITRARY: usize = 320;
#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
const ADAPTER_BUF_CAP: usize = 5120; // 320 + 4800
#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
const SLOW_FRAME_BUDGET: Duration = Duration::from_millis(8);
#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
const SLOW_FRAME_FALLBACK_STREAK: u8 = 5;

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
#[inline]
fn f32_norm_to_i16(val: f32) -> i16 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeInitState {
    Uninit,
    Ready,
    Failed,
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
struct FastEnhancerAdapter {
    in_buf: [f32; ADAPTER_BUF_CAP],
    in_len: usize,
    out_buf: [f32; ADAPTER_BUF_CAP],
    out_len: usize,
    prefill: usize,
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
impl FastEnhancerAdapter {
    const fn new(prefill: usize) -> Self {
        Self {
            in_buf: [0.0; ADAPTER_BUF_CAP],
            in_len: 0,
            out_buf: [0.0; ADAPTER_BUF_CAP],
            out_len: prefill,
            prefill,
        }
    }

    fn reset(&mut self, prefill: usize) {
        self.in_buf.fill(0.0);
        self.in_len = 0;
        self.out_buf.fill(0.0);
        self.out_len = prefill;
        self.prefill = prefill;
    }

    /// Runs framing + `fe_run` on `samples` (caller MUST hold `FE_SLOT` mutex and ensure
    /// the C engine is initialized and `1 <= samples.len() <= MAX_PROCESS_SAMPLES`).
    ///
    /// Returns the number of `fe_run` frames executed during this call.
    fn process_in_place(&mut self, samples: &mut [i16], prefill: usize) -> usize {
        if self.prefill != prefill || self.in_len + samples.len() > ADAPTER_BUF_CAP {
            self.reset(prefill);
        }

        let n = samples.len();
        for (&sample, slot) in samples
            .iter()
            .zip(self.in_buf[self.in_len..self.in_len + n].iter_mut())
        {
            *slot = f32::from(sample) / 32_768.0;
        }
        self.in_len += n;

        let mut consumed = 0usize;
        let mut frames_run = 0usize;
        while self.in_len - consumed >= ffi::FE_FRAME_SIZE {
            if self.out_len + ffi::FE_FRAME_SIZE > ADAPTER_BUF_CAP {
                break;
            }
            let in_ptr = self.in_buf[consumed..consumed + ffi::FE_FRAME_SIZE].as_ptr();
            let out_ptr =
                self.out_buf[self.out_len..self.out_len + ffi::FE_FRAME_SIZE].as_mut_ptr();
            // SAFETY: `FE_SLOT` mutex is held, engine is initialized, and both slices have
            // length `FE_FRAME_SIZE` (320) and do not overlap.
            unsafe {
                ffi::fe_run(in_ptr, out_ptr);
            }
            consumed += ffi::FE_FRAME_SIZE;
            self.out_len += ffi::FE_FRAME_SIZE;
            frames_run += 1;
        }

        if consumed > 0 {
            let remaining = self.in_len - consumed;
            self.in_buf.copy_within(consumed..self.in_len, 0);
            self.in_len = remaining;
        }

        if self.out_len >= n {
            for (dst, &src) in samples.iter_mut().zip(self.out_buf[..n].iter()) {
                *dst = f32_norm_to_i16(src);
            }
            let remaining = self.out_len - n;
            self.out_buf.copy_within(n..self.out_len, 0);
            self.out_len = remaining;
        }

        frames_run
    }
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
struct FeInner {
    state: FeInitState,
    active_session_id: Option<u64>,
    slow_frame_streak: u8,
    adapter: FastEnhancerAdapter,
    #[cfg(test)]
    reset_count: u64,
    #[cfg(test)]
    init_count: u64,
    #[cfg(test)]
    free_count: u64,
    #[cfg(test)]
    simulated_frame_duration: Option<Duration>,
}

#[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
impl FeInner {
    const fn new() -> Self {
        Self {
            state: FeInitState::Uninit,
            active_session_id: None,
            slow_frame_streak: 0,
            adapter: FastEnhancerAdapter::new(ADAPTER_PREFILL_10MS),
            #[cfg(test)]
            reset_count: 0,
            #[cfg(test)]
            init_count: 0,
            #[cfg(test)]
            free_count: 0,
            #[cfg(test)]
            simulated_frame_duration: None,
        }
    }

    fn ensure_initialized(&mut self) -> bool {
        match self.state {
            FeInitState::Ready => true,
            FeInitState::Failed => false,
            FeInitState::Uninit => {
                let Ok(size) = core::ffi::c_int::try_from(ffi::FE_WEIGHTS_Q8.0.len()) else {
                    tracing::warn!(
                        len = ffi::FE_WEIGHTS_Q8.0.len(),
                        "FastEnhancer-M weights length overflows c_int; falling back to WebRTC APM"
                    );
                    self.state = FeInitState::Failed;
                    FE_INIT_FAILED.store(true, Ordering::Release);
                    return false;
                };
                // SAFETY: `FE_WEIGHTS_Q8` is a `'static` 64-byte-aligned byte array valid for
                // the process lifetime, and `FE_SLOT` serializes all `fe_*` C calls.
                let rc = unsafe { ffi::fe_init(ffi::FE_WEIGHTS_Q8.0.as_ptr().cast(), size) };
                if rc == 0 {
                    self.state = FeInitState::Ready;
                    FE_INIT_FAILED.store(false, Ordering::Release);
                    #[cfg(test)]
                    {
                        self.init_count += 1;
                    }
                    true
                } else {
                    tracing::warn!(
                        rc,
                        "FastEnhancer-M fe_init failed; falling back to WebRTC APM noise suppression"
                    );
                    self.state = FeInitState::Failed;
                    FE_INIT_FAILED.store(true, Ordering::Release);
                    false
                }
            }
        }
    }

    fn claim_session(&mut self, session_id: u64, prefill: usize) -> bool {
        if !self.ensure_initialized() {
            return false;
        }
        if self.active_session_id != Some(session_id) {
            if self.active_session_id.is_some() {
                // SAFETY: protected by `FE_SLOT` mutex; engine is initialized.
                unsafe {
                    ffi::fe_reset();
                }
                #[cfg(test)]
                {
                    self.reset_count += 1;
                }
            }
            self.adapter.reset(prefill);
            self.slow_frame_streak = 0;
            self.active_session_id = Some(session_id);
        }
        true
    }

    fn reset_if_session(&mut self, session_id: u64) {
        if self.active_session_id == Some(session_id) {
            self.adapter.reset(self.adapter.prefill);
            self.slow_frame_streak = 0;
            if self.state == FeInitState::Ready {
                // SAFETY: protected by `FE_SLOT` mutex; engine is initialized.
                unsafe {
                    ffi::fe_reset();
                }
                #[cfg(test)]
                {
                    self.reset_count += 1;
                }
            }
        }
    }

    fn free_engine(&mut self) {
        if self.state == FeInitState::Ready {
            // SAFETY: protected by `FE_SLOT` mutex; no concurrent `fe_run`.
            unsafe {
                ffi::fe_free();
            }
            #[cfg(test)]
            {
                self.free_count += 1;
            }
        }
        if self.state != FeInitState::Failed {
            self.state = FeInitState::Uninit;
        }
        self.active_session_id = None;
        self.slow_frame_streak = 0;
        self.adapter.reset(ADAPTER_PREFILL_10MS);
    }

    fn process_with_prefill(
        &mut self,
        session_id: u64,
        samples: &mut [i16],
        prefill: usize,
        enable_slow_fallback: bool,
    ) -> FeProcessOutcome {
        if !self.claim_session(session_id, prefill) {
            return FeProcessOutcome::Unavailable;
        }
        if !enable_slow_fallback {
            let _ = self.adapter.process_in_place(samples, prefill);
            return FeProcessOutcome::Processed;
        }
        if self.slow_frame_streak >= SLOW_FRAME_FALLBACK_STREAK {
            return FeProcessOutcome::FallbackToWebRtcNs;
        }

        let started = Instant::now();
        let frames_run = self.adapter.process_in_place(samples, prefill);
        let elapsed = {
            #[cfg(test)]
            {
                self.simulated_frame_duration
                    .unwrap_or_else(|| started.elapsed())
            }
            #[cfg(not(test))]
            {
                started.elapsed()
            }
        };

        if frames_run > 0 {
            let budget =
                SLOW_FRAME_BUDGET.saturating_mul(u32::try_from(frames_run).unwrap_or(u32::MAX));
            if elapsed > budget {
                self.slow_frame_streak = self.slow_frame_streak.saturating_add(1);
                if self.slow_frame_streak >= SLOW_FRAME_FALLBACK_STREAK {
                    return FeProcessOutcome::FallbackToWebRtcNs;
                }
            } else {
                self.slow_frame_streak = 0;
            }
        }

        FeProcessOutcome::Processed
    }
}

/// Global singleton slot guarding the non-reentrant FastEnhancer-M C engine.
///
/// Audio real-time threads call [`Self::try_process_samples`] (or [`Self::try_process_10ms`]),
/// which uses non-blocking `try_lock()` and returns [`FeProcessOutcome::BusyPassthrough`]
/// instead of stalling the RT audio callback.
pub struct FeEngineSlot {
    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    inner: Mutex<FeInner>,
}

/// Global singleton instance shared by desktop [`VoiceNoiseSuppressor`] and Android JNI audio.
pub static FE_SLOT: FeEngineSlot = FeEngineSlot {
    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    inner: Mutex::new(FeInner::new()),
};

impl FeEngineSlot {
    /// Non-blocking processing of an arbitrary 48 kHz mono `i16` chunk (`1..=4800` samples)
    /// using `ADAPTER_PREFILL_ARBITRARY = 320`.
    pub fn try_process_samples(&self, session_id: u64, samples: &mut [i16]) -> FeProcessOutcome {
        if samples.is_empty() || samples.len() > MAX_PROCESS_SAMPLES {
            return FeProcessOutcome::Unavailable;
        }
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            self.try_process_inner(session_id, samples, ADAPTER_PREFILL_ARBITRARY, true)
        }
        #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
        {
            let _ = (session_id, samples);
            FeProcessOutcome::Unavailable
        }
    }

    /// Non-blocking processing of a desktop 10 ms (480-sample @ 48 kHz) frame using
    /// `ADAPTER_PREFILL_10MS = 160` (no extra desktop latency).
    pub fn try_process_10ms(
        &self,
        session_id: u64,
        frame: &mut [i16; FRAME_SAMPLES_10MS],
    ) -> FeProcessOutcome {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            self.try_process_inner(session_id, frame, ADAPTER_PREFILL_10MS, false)
        }
        #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
        {
            let _ = (session_id, frame);
            FeProcessOutcome::Unavailable
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    fn try_process_inner(
        &self,
        session_id: u64,
        samples: &mut [i16],
        prefill: usize,
        enable_slow_fallback: bool,
    ) -> FeProcessOutcome {
        let mut inner = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return FeProcessOutcome::BusyPassthrough,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        inner.process_with_prefill(session_id, samples, prefill, enable_slow_fallback)
    }

    /// Resets streaming state and adapter buffers if `session_id` currently owns the engine.
    pub fn reset_for_session(&self, session_id: u64) {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            let mut inner = match self.inner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            inner.reset_if_session(session_id);
        }
        #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
        {
            let _ = session_id;
        }
    }

    /// Non-blocking reset of streaming state and adapter buffers if `session_id` currently owns
    /// the engine. Returns `false` if the slot lock is contended (`WouldBlock`), allowing real-time
    /// audio threads to retry on a subsequent muted frame without blocking.
    pub fn try_reset_for_session(&self, session_id: u64) -> bool {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            let mut inner = match self.inner.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::WouldBlock) => return false,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            };
            inner.reset_if_session(session_id);
            true
        }
        #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
        {
            let _ = session_id;
            true
        }
    }

    /// Releases native FastEnhancer-M buffers via `fe_free()` if the slot is not currently held
    /// by an active audio callback. Safe to call repeatedly; subsequent processing lazily
    /// re-initializes via `fe_init()`.
    pub fn free_if_idle(&self) {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            let mut inner = match self.inner.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::WouldBlock) => return,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            };
            inner.free_engine();
        }
    }

    /// Eagerly initializes the global neural engine without claiming session ownership or
    /// resetting an active session's streaming state.
    pub fn prepare(&self) -> bool {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        {
            let mut inner = match self.inner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            inner.ensure_initialized()
        }
        #[cfg(not(all(feature = "fast-enhancer", has_fast_enhancer)))]
        {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SilencePhase {
    Active { silent_streak: u32 },
    Draining { remaining: u8 },
    Bypassed,
}

struct SilenceBypassState {
    phase: SilencePhase,
    preroll: [[i16; FRAME_SAMPLES_10MS]; SILENCE_PREROLL_FRAMES],
    preroll_write_idx: usize,
    preroll_len: usize,
}

impl SilenceBypassState {
    const fn new() -> Self {
        Self {
            phase: SilencePhase::Active { silent_streak: 0 },
            preroll: [[0; FRAME_SAMPLES_10MS]; SILENCE_PREROLL_FRAMES],
            preroll_write_idx: 0,
            preroll_len: 0,
        }
    }

    fn reset(&mut self) {
        self.phase = SilencePhase::Active { silent_streak: 0 };
        self.preroll_write_idx = 0;
        self.preroll_len = 0;
    }

    fn push_preroll(&mut self, frame: &[i16; FRAME_SAMPLES_10MS]) {
        self.preroll[self.preroll_write_idx] = *frame;
        self.preroll_write_idx = (self.preroll_write_idx + 1) % SILENCE_PREROLL_FRAMES;
        if self.preroll_len < SILENCE_PREROLL_FRAMES {
            self.preroll_len += 1;
        }
    }

    fn take_preroll_pair(&mut self) -> [[i16; FRAME_SAMPLES_10MS]; SILENCE_PREROLL_FRAMES] {
        let pair = match self.preroll_len {
            0 => [[0; FRAME_SAMPLES_10MS]; SILENCE_PREROLL_FRAMES],
            1 => {
                let latest_idx =
                    (self.preroll_write_idx + SILENCE_PREROLL_FRAMES - 1) % SILENCE_PREROLL_FRAMES;
                [[0; FRAME_SAMPLES_10MS], self.preroll[latest_idx]]
            }
            _ => {
                let oldest_idx = self.preroll_write_idx;
                let newest_idx = (self.preroll_write_idx + 1) % SILENCE_PREROLL_FRAMES;
                [self.preroll[oldest_idx], self.preroll[newest_idx]]
            }
        };
        self.preroll_write_idx = 0;
        self.preroll_len = 0;
        pair
    }
}

/// Stateful voice noise suppressor supporting `FastEnhancer-M`
/// (under `feature = "fast-enhancer"` and `cfg(has_fast_enhancer)`).
///
/// Outside `fast-enhancer` / `has_fast_enhancer`, this type remains available as a zero-overhead
/// no-op so callers do not need feature-gated plumbing.
pub struct VoiceNoiseSuppressor {
    mode: NoiseSuppressionMode,
    session_id: u64,
    silence_bypass: SilenceBypassState,
    fe_calls: u64,
    muted_reset_done: bool,
    last_fe_outcome: Option<FeProcessOutcome>,
}

impl Default for VoiceNoiseSuppressor {
    fn default() -> Self {
        Self::new(NoiseSuppressionMode::default())
    }
}

impl VoiceNoiseSuppressor {
    /// Creates a new noise suppressor in `mode`.
    ///
    /// The underlying FastEnhancer-M C engine is initialized lazily on the first processed
    /// frame to preserve minimal idle RSS before a call starts.
    #[must_use]
    pub fn new(mode: NoiseSuppressionMode) -> Self {
        Self {
            mode,
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            silence_bypass: SilenceBypassState::new(),
            fe_calls: 0,
            muted_reset_done: true,
            last_fe_outcome: None,
        }
    }

    /// Returns the currently active noise suppression mode.
    #[inline]
    #[must_use]
    pub fn mode(&self) -> NoiseSuppressionMode {
        self.mode
    }

    /// Returns the unique session identifier associated with this suppressor instance.
    #[inline]
    #[must_use]
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Total number of `FE_SLOT` processing invocations performed by this suppressor.
    #[inline]
    #[must_use]
    pub fn fe_calls(&self) -> u64 {
        self.fe_calls
    }

    /// Outcome of the most recent `FE_SLOT` invocation, if any.
    #[inline]
    #[must_use]
    pub fn last_fe_outcome(&self) -> Option<FeProcessOutcome> {
        self.last_fe_outcome
    }

    /// Switches noise suppression mode, resetting streaming state on mode change.
    pub fn set_mode(&mut self, mode: NoiseSuppressionMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.reset();
    }

    /// Resets internal denoiser, silence-bypass state, and framing adapter for this session.
    pub fn reset(&mut self) {
        self.silence_bypass.reset();
        self.muted_reset_done = true;
        FE_SLOT.reset_for_session(self.session_id);
    }

    /// Idempotent, strictly non-blocking mute/PTT-inactive reset: clears silence-bypass state
    /// and attempts to reset `FE_SLOT` via `try_lock()` once per active->muted transition.
    /// If `FE_SLOT` is currently contended, leaves `muted_reset_done = false` so the reset
    /// completes on a subsequent muted frame without blocking real-time audio threads.
    pub fn reset_for_muted(&mut self) {
        self.silence_bypass.reset();
        if !self.muted_reset_done && FE_SLOT.try_reset_for_session(self.session_id) {
            self.muted_reset_done = true;
        }
    }

    /// Eagerly initializes and warms up the global neural engine (when in neural mode) before
    /// the first audio frame arrives so warmup does not stall the capture path and
    /// [`fast_enhancer_available`] reflects actual CPU support before frame 0.
    ///
    /// Does not claim global engine ownership or reset another active session's streaming state;
    /// ownership transfer happens only when processing runs.
    ///
    /// Returns `true` if neural denoising is active and ready.
    pub fn prepare(&mut self) -> bool {
        if !self.mode.uses_neural() {
            return false;
        }
        FE_SLOT.prepare()
    }

    fn invoke_fe_10ms(&mut self, frame: &mut [i16; FRAME_SAMPLES_10MS]) -> FeProcessOutcome {
        self.muted_reset_done = false;
        self.fe_calls = self.fe_calls.saturating_add(1);
        let outcome = FE_SLOT.try_process_10ms(self.session_id, frame);
        self.last_fe_outcome = Some(outcome);
        outcome
    }

    /// Processes a single 10 ms (480-sample @ 48 kHz) mono `i16` frame in-place using
    /// `ADAPTER_PREFILL_10MS = 160` (minimal desktop latency).
    ///
    /// Unconditionally runs the neural engine (resetting any internal silence-bypass state back
    /// to `Active` so callers can force pre-roll warmup even on `< -60 dBFS` frames).
    /// Non-neural modes (or builds/CPUs without FastEnhancer support) leave `frame` untouched.
    pub fn process_10ms(&mut self, frame: &mut [i16; FRAME_SAMPLES_10MS]) {
        if !self.mode.uses_neural() {
            return;
        }
        self.silence_bypass.reset();
        let _ = self.invoke_fe_10ms(frame);
    }

    /// Processes a 10 ms (480-sample @ 48 kHz) mono `i16` frame with deep-silence bypass
    /// (`< -60 dBFS` for 500 ms -> 3 drain frames -> bypass with 20 ms pre-roll warmup on wake).
    pub fn process_10ms_with_silence_bypass(
        &mut self,
        frame: &mut [i16; FRAME_SAMPLES_10MS],
    ) -> DenoiseFrameOutcome {
        if !self.mode.uses_neural() {
            return DenoiseFrameOutcome::Processed;
        }
        let (_, db) = crate::gate::compute_rms_and_db(frame);
        let is_silent = db < SILENCE_BYPASS_THRESHOLD_DB;

        match self.silence_bypass.phase {
            SilencePhase::Active { silent_streak } => {
                if !is_silent {
                    self.silence_bypass.phase = SilencePhase::Active { silent_streak: 0 };
                    let _ = self.invoke_fe_10ms(frame);
                    DenoiseFrameOutcome::Processed
                } else if silent_streak < SILENCE_HOLD_FRAMES {
                    self.silence_bypass.phase = SilencePhase::Active {
                        silent_streak: silent_streak.saturating_add(1),
                    };
                    let _ = self.invoke_fe_10ms(frame);
                    DenoiseFrameOutcome::Processed
                } else {
                    self.silence_bypass.push_preroll(frame);
                    self.silence_bypass.phase = SilencePhase::Draining {
                        remaining: SILENCE_DRAIN_FRAMES.saturating_sub(1),
                    };
                    let _ = self.invoke_fe_10ms(frame);
                    DenoiseFrameOutcome::DrainFrame
                }
            }
            SilencePhase::Draining { remaining } => {
                if !is_silent {
                    self.silence_bypass.reset();
                    let _ = self.invoke_fe_10ms(frame);
                    DenoiseFrameOutcome::Processed
                } else {
                    self.silence_bypass.push_preroll(frame);
                    let _ = self.invoke_fe_10ms(frame);
                    if remaining <= 1 {
                        self.silence_bypass.phase = SilencePhase::Bypassed;
                    } else {
                        self.silence_bypass.phase = SilencePhase::Draining {
                            remaining: remaining - 1,
                        };
                    }
                    DenoiseFrameOutcome::DrainFrame
                }
            }
            SilencePhase::Bypassed => {
                if is_silent {
                    self.silence_bypass.push_preroll(frame);
                    frame.fill(0);
                    DenoiseFrameOutcome::BypassedSilence
                } else {
                    let mut preroll = self.silence_bypass.take_preroll_pair();
                    for pre_frame in &mut preroll {
                        let _ = self.invoke_fe_10ms(pre_frame);
                    }
                    self.silence_bypass.phase = SilencePhase::Active { silent_streak: 0 };
                    let _ = self.invoke_fe_10ms(frame);
                    DenoiseFrameOutcome::Processed
                }
            }
        }
    }

    /// Processes an arbitrary 48 kHz mono `i16` chunk (`1 <= samples.len() <= 4800`) in-place
    /// using `ADAPTER_PREFILL_ARBITRARY = 320`.
    pub fn process_samples(&mut self, samples: &mut [i16]) -> Result<(), DenoiseError> {
        if samples.is_empty() || samples.len() > MAX_PROCESS_SAMPLES {
            return Err(DenoiseError::InvalidFrameLen);
        }
        if self.mode.uses_neural() {
            self.muted_reset_done = false;
            self.fe_calls = self.fe_calls.saturating_add(1);
            let outcome = FE_SLOT.try_process_samples(self.session_id, samples);
            self.last_fe_outcome = Some(outcome);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_suppression_mode_apm_flags_all_modes() {
        let cases = [
            (NoiseSuppressionMode::Off, false, true, false),
            (NoiseSuppressionMode::WebRtcClean, true, true, false),
            (NoiseSuppressionMode::FastEnhancer, false, true, true),
        ];
        for (mode, apm_ns, apm_hpf, uses_neural) in cases {
            assert_eq!(mode.apm_noise_suppression(), apm_ns, "mode={mode:?}");
            assert_eq!(mode.apm_high_pass_filter(), apm_hpf, "mode={mode:?}");
            assert_eq!(mode.uses_neural(), uses_neural, "mode={mode:?}");
        }
        assert_eq!(
            NoiseSuppressionMode::default(),
            NoiseSuppressionMode::FastEnhancer
        );
        assert_eq!(
            VoiceProcessingConfig::default(),
            VoiceProcessingConfig {
                noise_mode: NoiseSuppressionMode::FastEnhancer,
                agc_enabled: false,
            }
        );
        assert_eq!(
            NoiseSuppressionMode::FastEnhancer.effective_apm_noise_suppression(),
            !fast_enhancer_available()
        );
    }

    #[test]
    fn voice_processing_config_u32_roundtrip_and_garbage_fallback() {
        for mode in NoiseSuppressionMode::ALL {
            for agc in [false, true] {
                let cfg = VoiceProcessingConfig {
                    noise_mode: mode,
                    agc_enabled: agc,
                };
                let packed = cfg.pack_u32();
                let unpacked = VoiceProcessingConfig::unpack_u32(packed);
                assert_eq!(unpacked, cfg);
                assert_eq!(
                    unpacked.apm_noise_suppression(),
                    mode.apm_noise_suppression()
                );
                assert_eq!(
                    unpacked.effective_apm_noise_suppression(),
                    mode.effective_apm_noise_suppression()
                );
                assert_eq!(unpacked.apm_high_pass_filter(), mode.apm_high_pass_filter());
                assert_eq!(unpacked.uses_neural(), mode.uses_neural());
            }
        }

        let default_cfg = VoiceProcessingConfig::default();
        for garbage in [3_u32, 4, 5, 6, 7, 1 << 3, 1 << 9, 0xFFFF_0001, u32::MAX] {
            assert_eq!(
                VoiceProcessingConfig::unpack_u32(garbage),
                default_cfg,
                "garbage={garbage:#x}"
            );
        }
    }

    #[test]
    fn test_process_samples_rejects_empty_and_oversized() {
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        let mut empty = [];
        assert_eq!(
            suppressor.process_samples(&mut empty),
            Err(DenoiseError::InvalidFrameLen)
        );
        let mut oversized = vec![100_i16; MAX_PROCESS_SAMPLES + 1];
        assert_eq!(
            suppressor.process_samples(&mut oversized),
            Err(DenoiseError::InvalidFrameLen)
        );
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    fn host_supports_fast_enhancer() -> bool {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
                && std::arch::is_x86_feature_detected!("f16c")
        }
        #[cfg(target_arch = "aarch64")]
        {
            true
        }
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
        {
            false
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    static FE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn fe_weights_q8_is_64_byte_aligned() {
        assert!(!ffi::FE_WEIGHTS_Q8.0.is_empty());
        assert_eq!(
            (ffi::FE_WEIGHTS_Q8.0.as_ptr() as usize) % 64,
            0,
            "FE_WEIGHTS_Q8 must be 64-byte aligned for C FFI zero-copy float* casts"
        );
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_process_samples_arbitrary_chunk_sizes() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        assert_eq!(suppressor.prepare(), supported);

        let two_pi_f = 2.0 * std::f64::consts::PI * 300.0 / 48_000.0;
        let mut phase = 0.0_f64;

        for &chunk_len in &[160_usize, 320, 480, 960, 4800] {
            suppressor.reset();
            let mut total_samples = 0_usize;
            let mut saw_nonzero_after_prefill = false;
            while total_samples < 4800 + chunk_len {
                let mut buf = vec![0_i16; chunk_len];
                for s in &mut buf {
                    phase += two_pi_f;
                    *s = (phase.sin() * 8000.0) as i16;
                }
                let res = suppressor.process_samples(&mut buf);
                assert_eq!(res, Ok(()));
                assert_eq!(buf.len(), chunk_len);
                total_samples += chunk_len;
                // Wait past 320-sample prefill + 704-sample STFT alignment delay.
                if total_samples > 1600 && buf.iter().any(|&s| s != 0) {
                    saw_nonzero_after_prefill = true;
                }
            }
            assert!(
                saw_nonzero_after_prefill,
                "expected non-zero output after prefill for chunk_len={chunk_len}"
            );
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_try_lock_busy_returns_passthrough() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let holder = std::thread::spawn(move || {
            let _guard = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });

        locked_rx.recv().expect("holder should acquire FE_SLOT");

        let original = [1234_i16; 320];
        let mut buf = original;
        let outcome = FE_SLOT.try_process_samples(9001, &mut buf);
        assert_eq!(outcome, FeProcessOutcome::BusyPassthrough);
        assert_eq!(buf, original, "buffer must be untouched on BusyPassthrough");

        let _ = release_tx.send(());
        holder.join().expect("holder thread should join");
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_reset_on_session_change() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();

        let session_a = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let session_b = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);

        let mut buf = [500_i16; 160];
        let out_a = FE_SLOT.try_process_samples(session_a, &mut buf);
        if !supported {
            assert_eq!(out_a, FeProcessOutcome::Unavailable);
            return;
        }
        assert_eq!(out_a, FeProcessOutcome::Processed);

        let (resets_before, in_len_after_a) = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.active_session_id, Some(session_a));
            (inner.reset_count, inner.adapter.in_len)
        };
        assert_eq!(in_len_after_a, 160);

        let mut buf_b = [700_i16; 320];
        let out_b = FE_SLOT.try_process_samples(session_b, &mut buf_b);
        assert_eq!(out_b, FeProcessOutcome::Processed);

        let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(inner.active_session_id, Some(session_b));
        assert_eq!(inner.reset_count, resets_before + 1);
        // Because adapter was reset on session change, 320 samples produce 0 leftover in_len.
        assert_eq!(inner.adapter.in_len, 0);
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_fallback_after_five_slow_frames() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        let session = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);

        {
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = Some(Duration::from_millis(9));
        }

        let mut buf = [400_i16; 320];
        if !supported {
            assert_eq!(
                FE_SLOT.try_process_samples(session, &mut buf),
                FeProcessOutcome::Unavailable
            );
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = None;
            return;
        }

        for i in 0..4 {
            assert_eq!(
                FE_SLOT.try_process_samples(session, &mut buf),
                FeProcessOutcome::Processed,
                "frame {i} should still return Processed before 5th slow frame"
            );
        }
        assert_eq!(
            FE_SLOT.try_process_samples(session, &mut buf),
            FeProcessOutcome::FallbackToWebRtcNs,
            "5th consecutive slow frame must trigger FallbackToWebRtcNs"
        );
        // Sticky until reset or session change.
        assert_eq!(
            FE_SLOT.try_process_samples(session, &mut buf),
            FeProcessOutcome::FallbackToWebRtcNs
        );

        {
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = None;
        }
        FE_SLOT.reset_for_session(session);
        assert_eq!(
            FE_SLOT.try_process_samples(session, &mut buf),
            FeProcessOutcome::Processed
        );
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_free_and_reinit() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        let session = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);

        let mut buf = [600_i16; 320];
        let first = FE_SLOT.try_process_samples(session, &mut buf);
        if !supported {
            assert_eq!(first, FeProcessOutcome::Unavailable);
            return;
        }
        assert_eq!(first, FeProcessOutcome::Processed);

        let (inits_before, frees_before) = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.state, FeInitState::Ready);
            (inner.init_count, inner.free_count)
        };

        FE_SLOT.free_if_idle();
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.state, FeInitState::Uninit);
            assert_eq!(inner.free_count, frees_before + 1);
            assert_eq!(inner.active_session_id, None);
        }

        let second = FE_SLOT.try_process_samples(session, &mut buf);
        assert_eq!(second, FeProcessOutcome::Processed);
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.state, FeInitState::Ready);
            assert_eq!(inner.init_count, inits_before + 1);
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn fast_enhancer_reduces_stationary_noise_and_preserves_stability() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn frame_rms(frame: &[i16; FRAME_SAMPLES_10MS]) -> f64 {
            let sum_sq: f64 = frame
                .iter()
                .map(|&s| {
                    let v = f64::from(s);
                    v * v
                })
                .sum();
            (sum_sq / frame.len() as f64).sqrt()
        }

        let supported = host_supports_fast_enhancer();
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        let ready = suppressor.prepare();
        assert_eq!(ready, supported);
        assert_eq!(fast_enhancer_available(), supported);
        assert_eq!(
            NoiseSuppressionMode::FastEnhancer.effective_apm_noise_suppression(),
            !supported
        );

        let mut lcg: u64 = 0x1234_5678_9ABC_DEF0;
        let mut phase = 0.0_f64;
        let two_pi_f = 2.0 * std::f64::consts::PI * 300.0 / 48_000.0;

        let mut in_noise_rms_acc = 0.0_f64;
        let mut out_noise_rms_acc = 0.0_f64;
        let mut noise_measured = 0_usize;

        for idx in 0..60 {
            let mut frame = [0_i16; FRAME_SAMPLES_10MS];
            for slot in &mut frame {
                lcg = lcg
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let centered = ((lcg >> 33) as i32) - (1 << 30);
                let noise = (centered as f64 / f64::from(1 << 30)) * 1200.0;
                let tone = if idx >= 40 {
                    phase += two_pi_f;
                    phase.sin() * 6000.0
                } else {
                    0.0
                };
                *slot = (noise + tone).clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            }
            let in_rms = frame_rms(&frame);
            suppressor.process_10ms(&mut frame);

            assert!(
                frame.iter().all(|&s| s > i16::MIN && s < i16::MAX),
                "unexpected hard clipping at frame {idx}"
            );

            if (10..40).contains(&idx) {
                in_noise_rms_acc += in_rms;
                out_noise_rms_acc += frame_rms(&frame);
                noise_measured += 1;
            }
        }

        let avg_in = in_noise_rms_acc / noise_measured as f64;
        let avg_out = out_noise_rms_acc / noise_measured as f64;
        if supported {
            assert!(
                avg_out < avg_in * 0.4,
                "FastEnhancer-M did not reduce stationary noise enough: in={avg_in:.1}, out={avg_out:.1}"
            );
        } else {
            assert!((avg_out - avg_in).abs() < 1e-6);
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn prepare_from_second_adapter_preserves_active_owner_and_state() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();

        let mut adapter_a = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        assert_eq!(adapter_a.prepare(), supported);
        assert_eq!(fast_enhancer_available(), supported);

        let mut frame = [600_i16; FRAME_SAMPLES_10MS];
        for _ in 0..5 {
            adapter_a.process_10ms(&mut frame);
        }

        let (owner_after_a, resets_before_b_prepare) = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.active_session_id, inner.reset_count)
        };
        if supported {
            assert_eq!(owner_after_a, Some(adapter_a.session_id()));
        } else {
            assert_eq!(owner_after_a, None);
        }

        let mut adapter_b = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        assert_eq!(adapter_b.prepare(), supported);
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.active_session_id, owner_after_a);
            assert_eq!(inner.reset_count, resets_before_b_prepare);
        }

        adapter_a.process_10ms(&mut frame);
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.active_session_id, owner_after_a);
            assert_eq!(inner.reset_count, resets_before_b_prepare);
        }

        adapter_b.process_10ms(&mut frame);
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            if supported {
                assert_eq!(inner.active_session_id, Some(adapter_b.session_id()));
                assert_eq!(inner.reset_count, resets_before_b_prepare + 1);
            } else {
                assert_eq!(inner.active_session_id, None);
                assert_eq!(inner.reset_count, resets_before_b_prepare);
            }
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    struct SimulatedDurationGuard;

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    impl Drop for SimulatedDurationGuard {
        fn drop(&mut self) {
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = None;
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_process_10ms_does_not_latch_slow_fallback() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        if !supported {
            let mut frame = [1200_i16; FRAME_SAMPLES_10MS];
            assert_eq!(
                FE_SLOT.try_process_10ms(suppressor.session_id(), &mut frame),
                FeProcessOutcome::Unavailable
            );
            return;
        }

        let _sim_guard = SimulatedDurationGuard;
        {
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = Some(Duration::from_millis(9));
        }

        for _ in 0..5 {
            let mut frame = [1200_i16; FRAME_SAMPLES_10MS];
            suppressor.process_10ms(&mut frame);
        }

        let original = [1200_i16; FRAME_SAMPLES_10MS];
        let mut frame = original;
        suppressor.process_10ms(&mut frame);
        assert_ne!(
            frame, original,
            "process_10ms must keep processing frames even after 5+ slow frames"
        );

        let mut frame2 = original;
        assert_eq!(
            FE_SLOT.try_process_10ms(suppressor.session_id(), &mut frame2),
            FeProcessOutcome::Processed
        );
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_slow_budget_scales_with_frames_run() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        if !supported {
            return;
        }

        let _sim_guard = SimulatedDurationGuard;

        // 160-sample chunks alternate 0 fe_run (fast) and 1 fe_run (slow > 8ms).
        // Zero-run chunks must not reset slow_frame_streak, so the 5th fe_run triggers fallback.
        let session_small = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let mut slow_runs = 0_usize;
        let mut reached_fallback = false;
        for chunk_idx in 0..10 {
            let is_fe_run_chunk = chunk_idx % 2 == 1;
            {
                let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.simulated_frame_duration = Some(if is_fe_run_chunk {
                    Duration::from_millis(9)
                } else {
                    Duration::from_micros(50)
                });
            }
            let mut buf = [400_i16; 160];
            let outcome = FE_SLOT.try_process_samples(session_small, &mut buf);
            if is_fe_run_chunk {
                slow_runs += 1;
                if slow_runs < 5 {
                    assert_eq!(
                        outcome,
                        FeProcessOutcome::Processed,
                        "160-sample slow fe_run #{slow_runs} should not fallback early"
                    );
                } else {
                    assert_eq!(
                        outcome,
                        FeProcessOutcome::FallbackToWebRtcNs,
                        "160-sample chunks must reach FallbackToWebRtcNs on 5th slow fe_run"
                    );
                    reached_fallback = true;
                }
            } else {
                assert_eq!(outcome, FeProcessOutcome::Processed);
            }
        }
        assert!(reached_fallback);

        // 4800-sample chunks run 15x fe_run; 15ms total (1ms/frame) is well within 15 * 8ms.
        let session_large = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.simulated_frame_duration = Some(Duration::from_millis(15));
        }
        let mut buf_large = [500_i16; MAX_PROCESS_SAMPLES];
        for idx in 0..6 {
            assert_eq!(
                FE_SLOT.try_process_samples(session_large, &mut buf_large),
                FeProcessOutcome::Processed,
                "4800-sample chunk #{idx} at 15ms total (1ms/frame) must not false-trigger fallback"
            );
        }
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn test_fe_slot_session_id_zero_triggers_reset() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let supported = host_supports_fast_enhancer();
        if !supported {
            return;
        }

        FE_SLOT.free_if_idle();

        let mut buf_160 = [500_i16; 160];
        assert_eq!(
            FE_SLOT.try_process_samples(0, &mut buf_160),
            FeProcessOutcome::Processed
        );
        let resets_after_0 = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.adapter.in_len, 160);
            inner.reset_count
        };

        // Transition 0 -> 1 must call fe_reset() and clear adapter buffer.
        let mut buf_320 = [700_i16; 320];
        assert_eq!(
            FE_SLOT.try_process_samples(1, &mut buf_320),
            FeProcessOutcome::Processed
        );
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                inner.reset_count,
                resets_after_0 + 1,
                "transition session_id 0 -> 1 must call fe_reset()"
            );
            assert_eq!(inner.adapter.in_len, 0);
        }

        // Transition 1 -> 0 must call fe_reset().
        assert_eq!(
            FE_SLOT.try_process_samples(0, &mut buf_160),
            FeProcessOutcome::Processed
        );
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                inner.reset_count,
                resets_after_0 + 2,
                "transition session_id 1 -> 0 must call fe_reset()"
            );
            assert_eq!(inner.adapter.in_len, 160);
        }

        // Transition 0 -> 2 must call fe_reset().
        assert_eq!(
            FE_SLOT.try_process_samples(2, &mut buf_320),
            FeProcessOutcome::Processed
        );
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                inner.reset_count,
                resets_after_0 + 3,
                "transition session_id 0 -> 2 must call fe_reset()"
            );
            assert_eq!(inner.adapter.in_len, 0);
        }
    }

    #[test]
    fn silence_below_minus60_dbfs_for_500ms_bypasses_fast_enhancer_after_drain() {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        let _ = suppressor.prepare();

        // -65 dBFS quiet floor (amplitude ~18 -> ~-65.2 dBFS).
        let quiet = [18_i16; FRAME_SAMPLES_10MS];
        for i in 0..50 {
            let mut frame = quiet;
            assert_eq!(
                suppressor.process_10ms_with_silence_bypass(&mut frame),
                DenoiseFrameOutcome::Processed,
                "frame {i} within 500 ms silence hold must still be Processed"
            );
        }
        for i in 0..3 {
            let mut frame = quiet;
            assert_eq!(
                suppressor.process_10ms_with_silence_bypass(&mut frame),
                DenoiseFrameOutcome::DrainFrame,
                "drain frame {i} must return DrainFrame"
            );
        }

        let calls_after_drain = suppressor.fe_calls();
        for i in 0..30 {
            let mut frame = if i % 2 == 0 {
                quiet
            } else {
                [0_i16; FRAME_SAMPLES_10MS]
            };
            assert_eq!(
                suppressor.process_10ms_with_silence_bypass(&mut frame),
                DenoiseFrameOutcome::BypassedSilence,
                "silent frame {i} after drain must bypass FastEnhancer"
            );
            assert!(frame.iter().all(|&s| s == 0));
        }
        assert_eq!(
            suppressor.fe_calls(),
            calls_after_drain,
            "FE_SLOT must not be called during BypassedSilence"
        );

        // Extreme amplitudes (i16::MIN / i16::MAX) must wake cleanly without overflow.
        let mut extreme = [i16::MIN; FRAME_SAMPLES_10MS];
        extreme[1] = i16::MAX;
        assert_eq!(
            suppressor.process_10ms_with_silence_bypass(&mut extreme),
            DenoiseFrameOutcome::Processed
        );

        // Repeated mute/unmute resets must be idempotent and leave bypass state active.
        suppressor.reset_for_muted();
        suppressor.reset_for_muted();
        let mut after_mute = quiet;
        assert_eq!(
            suppressor.process_10ms_with_silence_bypass(&mut after_mute),
            DenoiseFrameOutcome::Processed
        );
    }

    #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
    #[test]
    fn reset_for_muted_is_non_blocking_when_fe_slot_busy_and_retries_after_unlock() {
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        let supported = suppressor.prepare();

        // Process an active frame so this suppressor owns `FE_SLOT` and `muted_reset_done` is false.
        let mut active = [4000_i16; FRAME_SAMPLES_10MS];
        let _ = suppressor.process_10ms_with_silence_bypass(&mut active);
        assert!(
            !suppressor.muted_reset_done,
            "active processing must clear muted_reset_done"
        );

        let reset_before = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.reset_count
        };

        // Hold `FE_SLOT.inner` and invoke `reset_for_muted()` from another thread with a timeout
        // so a blocking `Mutex::lock()` fails cleanly instead of hanging the test runner.
        let guard = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !FE_SLOT.try_reset_for_session(suppressor.session_id()),
            "try_reset_for_session must return false while FE_SLOT is contended"
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            suppressor.reset_for_muted();
            let _ = done_tx.send(suppressor);
        });

        let recv = done_rx.recv_timeout(std::time::Duration::from_millis(200));
        let non_blocking = recv.is_ok();
        drop(guard);

        let mut suppressor = match recv {
            Ok(s) => s,
            Err(_) => done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("worker thread should unblock after FE_SLOT release"),
        };
        worker.join().expect("worker thread should join");

        assert!(
            non_blocking,
            "reset_for_muted must not block while FE_SLOT is held"
        );
        assert!(
            !suppressor.muted_reset_done,
            "muted_reset_done must remain false when FE_SLOT is busy so reset retries on next muted frame"
        );
        {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                inner.reset_count, reset_before,
                "FE_SLOT must not be reset while contended"
            );
        }

        // Now that FE_SLOT is free, reset_for_muted must complete the reset and become idempotent.
        suppressor.reset_for_muted();
        assert!(
            suppressor.muted_reset_done,
            "muted_reset_done must become true once FE_SLOT reset succeeds"
        );
        let reset_after_first = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.reset_count
        };
        if supported {
            assert_eq!(
                reset_after_first,
                reset_before + 1,
                "FE_SLOT must reset once on first uncontended muted frame"
            );
        }

        // Subsequent muted frame must be a no-op (idempotent).
        suppressor.reset_for_muted();
        let reset_after_second = {
            let inner = FE_SLOT.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.reset_count
        };
        assert_eq!(
            reset_after_second, reset_after_first,
            "subsequent reset_for_muted must not re-reset FE_SLOT"
        );
    }

    #[test]
    fn speech_onset_warms_stft_with_20ms_preroll_without_clipping_or_zero_onset() {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        let supported = suppressor.prepare();

        // Enter BypassedSilence and fill the 2-frame (20 ms) pre-roll ring buffer.
        for _ in 0..60 {
            let mut frame = [10_i16; FRAME_SAMPLES_10MS];
            let _ = suppressor.process_10ms_with_silence_bypass(&mut frame);
        }
        let calls_before_wake = suppressor.fe_calls();

        // Speech onset (>= -60 dBFS): 300 Hz tone at amplitude 8000 (~-15 dBFS).
        let two_pi_f = 2.0 * std::f64::consts::PI * 300.0 / 48_000.0;
        let mut phase = 0.0_f64;
        let mut saw_nonzero = false;
        for idx in 0..6 {
            let mut frame = [0_i16; FRAME_SAMPLES_10MS];
            for s in &mut frame {
                phase += two_pi_f;
                *s = (phase.sin() * 8000.0) as i16;
            }
            let outcome = suppressor.process_10ms_with_silence_bypass(&mut frame);
            assert_eq!(outcome, DenoiseFrameOutcome::Processed);
            if idx == 0 {
                assert_eq!(
                    suppressor.fe_calls(),
                    calls_before_wake + 3,
                    "wake frame must run 2 pre-roll frames + 1 current frame"
                );
            }
            assert!(
                frame.iter().all(|&s| s > i16::MIN && s < i16::MAX),
                "speech onset frame {idx} must not clip"
            );
            if idx <= 2 && frame.iter().any(|&s| s.abs() > 200) {
                saw_nonzero = true;
            }
        }
        if supported {
            assert!(
                saw_nonzero,
                "speech onset after 20 ms pre-roll must preserve non-zero energy"
            );
        }

        // Short burst (< 10 ms) inside a frame wakes cleanly.
        for _ in 0..60 {
            let mut frame = [0_i16; FRAME_SAMPLES_10MS];
            let _ = suppressor.process_10ms_with_silence_bypass(&mut frame);
        }
        let calls_before_burst = suppressor.fe_calls();
        let mut burst = [0_i16; FRAME_SAMPLES_10MS];
        for s in burst.iter_mut().take(48) {
            *s = 6000;
        }
        assert_eq!(
            suppressor.process_10ms_with_silence_bypass(&mut burst),
            DenoiseFrameOutcome::Processed
        );
        assert_eq!(suppressor.fe_calls(), calls_before_burst + 3);
    }

    #[test]
    #[ignore = "SIMD release micro-benchmark: run with --release -- --ignored --nocapture"]
    fn bench_fast_enhancer_simd_and_fastpaths() {
        #[cfg(all(feature = "fast-enhancer", has_fast_enhancer))]
        let _test_guard = FE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        assert!(
            suppressor.prepare(),
            "FastEnhancer-M must be available for SIMD benchmark"
        );

        let two_pi_f = 2.0 * std::f64::consts::PI * 300.0 / 48_000.0;
        let mut speech_template = [0_i16; FRAME_SAMPLES_10MS];
        for (i, s) in speech_template.iter_mut().enumerate() {
            *s = ((i as f64 * two_pi_f).sin() * 8000.0) as i16;
        }
        let silence_template = [12_i16; FRAME_SAMPLES_10MS]; // ~-68 dBFS

        // Warmup.
        for _ in 0..20 {
            let mut f = speech_template;
            let _ = suppressor.process_10ms_with_silence_bypass(&mut f);
        }

        const ITERS: usize = 500;
        let t_speech = std::time::Instant::now();
        for _ in 0..ITERS {
            let mut f = speech_template;
            let out = suppressor.process_10ms_with_silence_bypass(&mut f);
            std::hint::black_box((out, f[0]));
        }
        let speech_us = t_speech.elapsed().as_secs_f64() * 1e6 / ITERS as f64;

        // Drive into BypassedSilence.
        for _ in 0..60 {
            let mut f = silence_template;
            let _ = suppressor.process_10ms_with_silence_bypass(&mut f);
        }
        let calls_before_silence = suppressor.fe_calls();
        let t_silence = std::time::Instant::now();
        for _ in 0..ITERS {
            let mut f = silence_template;
            let out = suppressor.process_10ms_with_silence_bypass(&mut f);
            std::hint::black_box((out, f[0]));
        }
        let silence_us = t_silence.elapsed().as_secs_f64() * 1e6 / ITERS as f64;
        assert_eq!(suppressor.fe_calls(), calls_before_silence);

        // Muted fast-path.
        let calls_before_muted = suppressor.fe_calls();
        let t_muted = std::time::Instant::now();
        for _ in 0..ITERS {
            let mut f = speech_template;
            suppressor.reset_for_muted();
            f.fill(0);
            std::hint::black_box(f[0]);
        }
        let muted_us = t_muted.elapsed().as_secs_f64() * 1e6 / ITERS as f64;
        assert_eq!(suppressor.fe_calls(), calls_before_muted);

        println!(
            "B3_BENCH: speech={speech_us:.2} us/frame | silence={silence_us:.2} us/frame | muted={muted_us:.2} us/frame"
        );
        assert!(
            speech_us < 2000.0,
            "speech frame {speech_us:.2} us exceeds 2000 us SIMD release budget"
        );
        assert!(silence_us < speech_us);
        assert!(muted_us < speech_us);
    }
}
