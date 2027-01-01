//! Re-exports of voice noise suppression configuration and FastEnhancer-M neural denoiser
//! from the pure DSP crate [`rudis_denoise`].

pub use rudis_denoise::denoise::{
    DenoiseError, FE_SLOT, FeEngineSlot, FeProcessOutcome, MAX_PROCESS_SAMPLES,
    NoiseSuppressionMode, VoiceNoiseSuppressor, VoiceProcessingConfig, fast_enhancer_available,
};
