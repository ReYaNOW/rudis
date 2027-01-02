//! Low-bandwidth / CPU-optimized FastEnhancer-M audio helper for Android capture pipeline.
//!
//! Kept in a dedicated module so `media.rs` stays under the 1500-line file size invariant.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rudis_denoise::denoise::DenoiseFrameOutcome;
use rudis_denoise::{FE_SLOT, FRAME_SAMPLES_10MS, FeProcessOutcome, TARGET_SAMPLE_RATE};

use super::{AudioPipelineInner, SLOW_FRAME_BUDGET, SLOW_FRAME_FALLBACK_STREAK};

pub(super) fn run_fast_enhancer_with_silence_bypass(
    inner: &mut AudioPipelineInner,
    call_session_id: u64,
    frames: usize,
    sample_rate: u32,
    bands: usize,
    desired_webrtc_ns: &AtomicBool,
) {
    if !inner.ai_noise_suppression {
        desired_webrtc_ns.store(false, Ordering::Release);
        return;
    }
    if sample_rate != TARGET_SAMPLE_RATE || bands != 1 || inner.fe_fallback_active {
        desired_webrtc_ns.store(true, Ordering::Release);
        return;
    }

    let started = Instant::now();
    let outcome = if frames > 0 && frames.is_multiple_of(FRAME_SAMPLES_10MS) {
        let mut ran_fe = false;
        let mut last_outcome = FeProcessOutcome::Processed;
        for chunk in inner.mono_i16[..frames].chunks_exact_mut(FRAME_SAMPLES_10MS) {
            if let Ok(frame_arr) = <&mut [i16; FRAME_SAMPLES_10MS]>::try_from(chunk) {
                let frame_outcome = inner
                    .noise_suppressor
                    .process_10ms_with_silence_bypass(frame_arr);
                if frame_outcome != DenoiseFrameOutcome::BypassedSilence {
                    ran_fe = true;
                    if let Some(fe_out) = inner.noise_suppressor.last_fe_outcome() {
                        last_outcome = fe_out;
                    }
                }
            }
        }
        if !ran_fe {
            desired_webrtc_ns.store(false, Ordering::Release);
            return;
        }
        last_outcome
    } else {
        FE_SLOT.try_process_samples(call_session_id, &mut inner.mono_i16[..frames])
    };

    let elapsed = inner.effective_fe_duration(started.elapsed());
    let budget_units = u32::try_from(frames.div_ceil(320).max(1)).unwrap_or(u32::MAX);
    let frame_budget = SLOW_FRAME_BUDGET.saturating_mul(budget_units);

    match outcome {
        FeProcessOutcome::Processed => {
            if elapsed > frame_budget {
                inner.slow_frame_streak = inner.slow_frame_streak.saturating_add(1);
                if inner.slow_frame_streak >= SLOW_FRAME_FALLBACK_STREAK {
                    inner.fe_fallback_active = true;
                    desired_webrtc_ns.store(true, Ordering::Release);
                }
            } else {
                inner.slow_frame_streak = 0;
                desired_webrtc_ns.store(false, Ordering::Release);
            }
        }
        FeProcessOutcome::BusyPassthrough => {}
        FeProcessOutcome::FallbackToWebRtcNs | FeProcessOutcome::Unavailable => {
            inner.fe_fallback_active = true;
            desired_webrtc_ns.store(true, Ordering::Release);
        }
    }
}
