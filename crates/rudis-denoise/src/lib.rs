//! Pure Rust DSP primitives, VAD/PTT gate, and FastEnhancer-M neural denoiser.

pub mod denoise;
pub mod dsp;
pub mod gate;

/// Canonical internal audio sample rate (48 kHz, matching Opus / WebRTC APM / FastEnhancer-M).
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Number of samples in a 10 ms mono frame at 48 kHz.
pub const FRAME_SAMPLES_10MS: usize = 480;

pub use self::denoise::{
    DenoiseError, FE_SLOT, FeEngineSlot, FeProcessOutcome, MAX_PROCESS_SAMPLES,
    NoiseSuppressionMode, VoiceNoiseSuppressor, VoiceProcessingConfig, fast_enhancer_available,
};
pub use self::dsp::{
    GATE_ATTACK_MS, GATE_MUTE_RELEASE_MS, GATE_VAD_RELEASE_MS, GateEnvelopeTarget,
    PEAK_LIMITER_CEILING, PEAK_LIMITER_HOLD_MS, PEAK_LIMITER_RELEASE_MS, PeakLimiter,
    SmoothGateEnvelope, soft_clip,
};
pub use self::gate::{
    GateMode, PTT_HOLD_MS, VAD_HOLD_MS, VoiceGate, VoiceGateOutput, compute_rms_and_db,
};
