//! Voice noise suppression configuration and built-in FastEnhancer-M neural denoiser.
//!
//! `FastEnhancer-M` (`faster-enhancer.c`) is compiled and linked only when
//! `feature = "worker"` and `cfg(has_fast_enhancer)` are both active. Lightweight builds
//! (`--no-default-features --features screen-capture`) and targets without a supported C
//! toolchain compile cleanly and transparently fall back to WebRTC APM noise suppression.

use super::FRAME_SAMPLES_10MS;

#[cfg(all(feature = "worker", has_fast_enhancer))]
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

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
    #[cfg(all(feature = "worker", has_fast_enhancer))]
    {
        !FE_INIT_FAILED.load(Ordering::Acquire)
    }
    #[cfg(not(all(feature = "worker", has_fast_enhancer)))]
    {
        false
    }
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
mod ffi {
    use core::ffi::{c_int, c_void};

    pub(super) const FE_FRAME_SIZE: usize = 320;

    #[repr(C, align(64))]
    pub(super) struct AlignedWeights<const N: usize>(pub(super) [u8; N]);

    const FE_WEIGHTS_Q8_LEN: usize =
        include_bytes!("../../vendor/faster-enhancer/weights/fe.q8").len();
    pub(super) static FE_WEIGHTS_Q8: AlignedWeights<FE_WEIGHTS_Q8_LEN> = AlignedWeights(
        *include_bytes!("../../vendor/faster-enhancer/weights/fe.q8"),
    );

    unsafe extern "C" {
        pub(super) fn fe_init(weights_blob: *const c_void, weights_size: c_int) -> c_int;
        pub(super) fn fe_run(input: *const f32, output: *mut f32);
        pub(super) fn fe_reset();
    }
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
static FE_INIT_FAILED: AtomicBool = AtomicBool::new(false);

#[cfg(all(feature = "worker", has_fast_enhancer))]
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(all(feature = "worker", has_fast_enhancer))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FeInitState {
    Uninit,
    Ready,
    Failed,
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
struct FeGlobal {
    state: FeInitState,
    active_owner_id: u64,
    #[cfg(test)]
    reset_count: u64,
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
impl FeGlobal {
    const fn new() -> Self {
        Self {
            state: FeInitState::Uninit,
            active_owner_id: 0,
            #[cfg(test)]
            reset_count: 0,
        }
    }

    fn ensure_initialized(&mut self) -> bool {
        match self.state {
            FeInitState::Ready => true,
            FeInitState::Failed => false,
            FeInitState::Uninit => {
                let Ok(size) = core::ffi::c_int::try_from(ffi::FE_WEIGHTS_Q8.0.len()) else {
                    self.state = FeInitState::Failed;
                    FE_INIT_FAILED.store(true, Ordering::Release);
                    return false;
                };
                // SAFETY: `FE_WEIGHTS_Q8` is a `'static` 64-byte-aligned byte array valid for
                // the process lifetime, and `FE_GLOBAL` serializes all `fe_*` C calls.
                let rc = unsafe { ffi::fe_init(ffi::FE_WEIGHTS_Q8.0.as_ptr().cast(), size) };
                if rc == 0 {
                    self.state = FeInitState::Ready;
                    true
                } else {
                    tracing::warn!(
                        rc,
                        "FastEnhancer-M initialization failed; falling back to WebRTC APM noise suppression"
                    );
                    self.state = FeInitState::Failed;
                    FE_INIT_FAILED.store(true, Ordering::Release);
                    false
                }
            }
        }
    }

    fn claim_owner(&mut self, owner_id: u64) -> bool {
        if !self.ensure_initialized() {
            return false;
        }
        if self.active_owner_id != owner_id {
            if self.active_owner_id != 0 {
                // SAFETY: protected by global `FE_GLOBAL` mutex; engine is initialized.
                unsafe {
                    ffi::fe_reset();
                }
                #[cfg(test)]
                {
                    self.reset_count += 1;
                }
            }
            self.active_owner_id = owner_id;
        }
        true
    }

    fn reset_if_owner(&mut self, owner_id: u64) {
        if self.state == FeInitState::Ready && self.active_owner_id == owner_id {
            // SAFETY: protected by `FE_GLOBAL` mutex; engine is initialized.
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

#[cfg(all(feature = "worker", has_fast_enhancer))]
static FE_GLOBAL: Mutex<FeGlobal> = Mutex::new(FeGlobal::new());

#[cfg(all(feature = "worker", has_fast_enhancer))]
const ADAPTER_BUF_CAP: usize = 640; // lcm-safe capacity for 480 <-> 320 framing
#[cfg(all(feature = "worker", has_fast_enhancer))]
const ADAPTER_PREFILL_SAMPLES: usize = 160; // 480 - 320

#[cfg(all(feature = "worker", has_fast_enhancer))]
#[inline]
fn f32_norm_to_i16(val: f32) -> i16 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
struct FastEnhancerAdapter {
    owner_id: u64,
    in_buf: [f32; ADAPTER_BUF_CAP],
    in_len: usize,
    out_buf: [f32; ADAPTER_BUF_CAP],
    out_len: usize,
}

#[cfg(all(feature = "worker", has_fast_enhancer))]
impl FastEnhancerAdapter {
    fn new() -> Self {
        Self {
            owner_id: NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed),
            in_buf: [0.0; ADAPTER_BUF_CAP],
            in_len: 0,
            out_buf: [0.0; ADAPTER_BUF_CAP],
            out_len: ADAPTER_PREFILL_SAMPLES,
        }
    }

    fn prepare(&self) -> bool {
        let mut global = match FE_GLOBAL.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        global.ensure_initialized()
    }

    fn reset(&mut self) {
        self.in_buf.fill(0.0);
        self.in_len = 0;
        self.out_buf.fill(0.0);
        self.out_len = ADAPTER_PREFILL_SAMPLES;
        let mut global = match FE_GLOBAL.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        global.reset_if_owner(self.owner_id);
    }

    fn process_10ms(&mut self, frame: &mut [i16; FRAME_SAMPLES_10MS]) {
        let mut global = match FE_GLOBAL.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !global.claim_owner(self.owner_id) {
            return;
        }

        // Guard invariant: `in_len` is always 0 or 160 before a 480-sample push.
        if self.in_len + FRAME_SAMPLES_10MS > ADAPTER_BUF_CAP {
            self.in_len = 0;
            self.out_buf.fill(0.0);
            self.out_len = ADAPTER_PREFILL_SAMPLES;
        }

        for (&sample, slot) in frame
            .iter()
            .zip(self.in_buf[self.in_len..self.in_len + FRAME_SAMPLES_10MS].iter_mut())
        {
            *slot = f32::from(sample) / 32768.0;
        }
        self.in_len += FRAME_SAMPLES_10MS;

        let mut consumed = 0usize;
        while self.in_len - consumed >= ffi::FE_FRAME_SIZE {
            if self.out_len + ffi::FE_FRAME_SIZE > ADAPTER_BUF_CAP {
                break;
            }
            let in_ptr = self.in_buf[consumed..consumed + ffi::FE_FRAME_SIZE].as_ptr();
            let out_ptr =
                self.out_buf[self.out_len..self.out_len + ffi::FE_FRAME_SIZE].as_mut_ptr();
            // SAFETY: `FE_GLOBAL` is held, engine is initialized, and both slices have
            // length `FE_FRAME_SIZE` (320) and do not overlap.
            unsafe {
                ffi::fe_run(in_ptr, out_ptr);
            }
            consumed += ffi::FE_FRAME_SIZE;
            self.out_len += ffi::FE_FRAME_SIZE;
        }

        if consumed > 0 {
            let remaining = self.in_len - consumed;
            self.in_buf.copy_within(consumed..self.in_len, 0);
            self.in_len = remaining;
        }

        if self.out_len >= FRAME_SAMPLES_10MS {
            for (dst, &src) in frame
                .iter_mut()
                .zip(self.out_buf[..FRAME_SAMPLES_10MS].iter())
            {
                *dst = f32_norm_to_i16(src);
            }
            let remaining = self.out_len - FRAME_SAMPLES_10MS;
            self.out_buf
                .copy_within(FRAME_SAMPLES_10MS..self.out_len, 0);
            self.out_len = remaining;
        }
    }
}

/// Stateful 10 ms voice noise suppressor supporting `FastEnhancer-M`
/// (under `feature = "worker"` and `cfg(has_fast_enhancer)`).
///
/// Outside `worker` / `has_fast_enhancer`, this type remains available as a zero-overhead
/// no-op so callers do not need feature-gated plumbing.
pub struct VoiceNoiseSuppressor {
    mode: NoiseSuppressionMode,
    #[cfg(all(feature = "worker", has_fast_enhancer))]
    adapter: FastEnhancerAdapter,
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
            #[cfg(all(feature = "worker", has_fast_enhancer))]
            adapter: FastEnhancerAdapter::new(),
        }
    }

    /// Returns the currently active noise suppression mode.
    #[inline]
    #[must_use]
    pub fn mode(&self) -> NoiseSuppressionMode {
        self.mode
    }

    /// Switches noise suppression mode, resetting streaming state on mode change.
    pub fn set_mode(&mut self, mode: NoiseSuppressionMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.reset();
    }

    /// Resets internal denoiser and framing adapter state.
    pub fn reset(&mut self) {
        #[cfg(all(feature = "worker", has_fast_enhancer))]
        self.adapter.reset();
    }

    /// Eagerly initializes and warms up the global neural engine (when in neural mode) before
    /// the first audio frame arrives so warmup does not stall the capture path and
    /// [`fast_enhancer_available`] reflects actual CPU support before frame 0.
    ///
    /// Does not claim global engine ownership or reset another active adapter's streaming state;
    /// ownership transfer happens only when [`Self::process_10ms`] runs.
    ///
    /// Returns `true` if neural denoising is active and ready.
    pub fn prepare(&mut self) -> bool {
        #[cfg(all(feature = "worker", has_fast_enhancer))]
        {
            if !self.mode.uses_neural() {
                return false;
            }
            self.adapter.prepare()
        }
        #[cfg(not(all(feature = "worker", has_fast_enhancer)))]
        {
            false
        }
    }

    /// Processes a single 10 ms (480-sample @ 48 kHz) mono `i16` frame in-place.
    ///
    /// Non-neural modes (or builds/CPUs without FastEnhancer support) leave `frame` untouched.
    pub fn process_10ms(&mut self, frame: &mut [i16; FRAME_SAMPLES_10MS]) {
        #[cfg(all(feature = "worker", has_fast_enhancer))]
        {
            if !self.mode.uses_neural() {
                return;
            }
            self.adapter.process_10ms(frame);
        }
        #[cfg(not(all(feature = "worker", has_fast_enhancer)))]
        {
            let _ = frame;
        }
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

        // Invalid mode discriminants (3..=7) and garbage upper/reserved bits fall back to default.
        let default_cfg = VoiceProcessingConfig::default();
        for garbage in [3_u32, 4, 5, 6, 7, 1 << 3, 1 << 9, 0xFFFF_0001, u32::MAX] {
            assert_eq!(
                VoiceProcessingConfig::unpack_u32(garbage),
                default_cfg,
                "garbage={garbage:#x}"
            );
        }
    }

    #[cfg(all(feature = "worker", has_fast_enhancer))]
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

    #[cfg(all(feature = "worker", has_fast_enhancer))]
    #[test]
    fn fe_weights_q8_is_64_byte_aligned() {
        assert!(!ffi::FE_WEIGHTS_Q8.0.is_empty());
        assert_eq!(
            (ffi::FE_WEIGHTS_Q8.0.as_ptr() as usize) % 64,
            0,
            "FE_WEIGHTS_Q8 must be 64-byte aligned for C FFI zero-copy float* casts"
        );
    }

    #[cfg(all(feature = "worker", has_fast_enhancer))]
    static FE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(all(feature = "worker", has_fast_enhancer))]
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

        // 60 frames (600 ms): first 40 frames stationary noise, last 20 frames noise + 300 Hz tone.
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

            // Measure stationary noise reduction after the ~15 ms STFT/model warm-up.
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
            // Without AVX2/FMA/F16C, FastEnhancer must fall back cleanly to WebRTC APM NS
            // and leave the frame untouched as a no-op.
            assert!((avg_out - avg_in).abs() < 1e-6);
        }
    }

    #[cfg(all(feature = "worker", has_fast_enhancer))]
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
            let global = FE_GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
            (global.active_owner_id, global.reset_count)
        };
        if supported {
            assert_eq!(owner_after_a, adapter_a.adapter.owner_id);
        } else {
            assert_eq!(owner_after_a, 0);
        }

        // Simulate a failed microphone switch: a second adapter calls `prepare()` without
        // ever processing a frame. It must NOT steal ownership or reset the active engine.
        let mut adapter_b = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
        assert_eq!(adapter_b.prepare(), supported);
        {
            let global = FE_GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(global.active_owner_id, owner_after_a);
            assert_eq!(global.reset_count, resets_before_b_prepare);
        }

        // Adapter A continues processing without triggering a return-of-ownership reset.
        adapter_a.process_10ms(&mut frame);
        {
            let global = FE_GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(global.active_owner_id, owner_after_a);
            assert_eq!(global.reset_count, resets_before_b_prepare);
        }

        // Once adapter B actually processes a frame, ownership transfers and engine resets.
        adapter_b.process_10ms(&mut frame);
        {
            let global = FE_GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
            if supported {
                assert_eq!(global.active_owner_id, adapter_b.adapter.owner_id);
                assert_eq!(global.reset_count, resets_before_b_prepare + 1);
            } else {
                assert_eq!(global.active_owner_id, 0);
                assert_eq!(global.reset_count, resets_before_b_prepare);
            }
        }
    }
}
