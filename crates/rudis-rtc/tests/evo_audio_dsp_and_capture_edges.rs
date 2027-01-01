use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

use rudis_core::traits::{VideoSlot, VoiceMode};
use rudis_rtc::audio::{
    FRAME_SAMPLES_10MS, GateEnvelopeTarget, PEAK_LIMITER_CEILING, PTT_HOLD_MS, PeakLimiter,
    PlayoutDriftController, SmoothGateEnvelope, StatefulMonoResampler, TARGET_SAMPLE_RATE,
    VAD_HOLD_MS, VoiceGate, apply_peer_gain_i16, apply_ramped_combined_gain_i16,
    apply_ramped_gain_i16, clamp_peer_gain, compute_rms_and_db, fill_synthetic_tone_pcm,
    mix_streams_48k, resample_f32_to_mono_48k, resample_mono_48k_to_f32, soft_clip,
    validate_audio_gain,
};
use rudis_rtc::ipc::{
    DEFAULT_SHM_SLOT_CAPACITY, IpcError, MAX_SHM_SLOT_CAPACITY, MAX_SHM_SLOT_COUNT,
    SHM_HEADER_SIZE, SHM_MAGIC, SHM_SLOT_HEADER_SIZE, SHM_VERSION, SLOT_KIND_LOCAL, ShmVideoRing,
};
use uuid::Uuid;

fn temp_shm_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("rudis-evo-{tag}-{}.shm", Uuid::new_v4()))
}

fn adversarial_f32_samples() -> Vec<f32> {
    vec![
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        1e-40_f32,
        -1e-40_f32,
        f32::MIN_POSITIVE / 1024.0,
        10.0,
        -10.0,
        0.0,
        -0.0,
        0.5,
        -0.5,
        10.0,
    ]
}

#[test]
fn audio_dsp_primitives_reject_nan_inf_subnormal_clipping_empty_and_odd_lengths() {
    let adversarial = adversarial_f32_samples();
    assert_eq!(adversarial.len() % 2, 1, "base buffer should have odd len");

    // 1. StatefulMonoResampler across unity, upsample, downsample, zero-rate, and odd slices.
    for (src_rate, dst_rate) in [
        (TARGET_SAMPLE_RATE, TARGET_SAMPLE_RATE),
        (44_100, TARGET_SAMPLE_RATE),
        (TARGET_SAMPLE_RATE, 16_000),
        (8_000, TARGET_SAMPLE_RATE),
        (0, TARGET_SAMPLE_RATE),
        (TARGET_SAMPLE_RATE, 0),
    ] {
        let mut resampler = StatefulMonoResampler::new(src_rate, dst_rate);
        for bad_adjust in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, 99.0, 1.0] {
            resampler.set_rate_adjust(bad_adjust);
            assert!(resampler.rate_adjust().is_finite());
            assert!((0.5..=2.0).contains(&resampler.rate_adjust()));
        }

        let mut out = Vec::new();
        resampler.process(&[], &mut out);
        assert!(out.is_empty());

        for len in [1_usize, 3, 7, adversarial.len()] {
            out.clear();
            resampler.process(&adversarial[..len], &mut out);
            assert!(
                out.iter().all(|s| s.is_finite()),
                "non-finite output from StatefulMonoResampler({src_rate}->{dst_rate}, len={len})"
            );
            if src_rate == 0 || dst_rate == 0 {
                assert!(out.is_empty());
            }
        }

        // Slice output API with odd-length output buffer and empty output buffer.
        let mut empty_dst = [];
        assert_eq!(resampler.process_to_slice(&adversarial, &mut empty_dst), 0);
        let mut odd_dst = [f32::NAN; 5];
        let written = resampler.process_to_slice(&adversarial, &mut odd_dst);
        assert!(written <= odd_dst.len());
        assert!(odd_dst[..written].iter().all(|s| s.is_finite()));
    }

    // 2. PeakLimiter on 48 kHz and 0 Hz fallback.
    for sr in [TARGET_SAMPLE_RATE, 0] {
        let mut limiter = PeakLimiter::new(sr);
        let mut empty: [f32; 0] = [];
        limiter.process_in_place(&mut empty);
        assert!(limiter.current_gain().is_finite());

        for len in [1_usize, 3, 7, adversarial.len()] {
            let mut buf = adversarial[..len].to_vec();
            limiter.process_in_place(&mut buf);
            for (idx, &s) in buf.iter().enumerate() {
                assert!(
                    s.is_finite(),
                    "PeakLimiter(sr={sr}) emitted non-finite at {idx}: {s}"
                );
                assert!(
                    s.abs() <= PEAK_LIMITER_CEILING + 1e-4,
                    "PeakLimiter(sr={sr}) exceeded ceiling at {idx}: {s}"
                );
            }
            let gain = limiter.current_gain();
            assert!(gain.is_finite() && gain > 0.0 && gain <= 1.0);
        }
    }

    // 3. SmoothGateEnvelope across all targets, empty/odd slices, and 0 Hz fallback.
    for sr in [TARGET_SAMPLE_RATE, 0] {
        let mut env = SmoothGateEnvelope::new(sr);
        let mut empty: [f32; 0] = [];
        env.apply_in_place(&mut empty, GateEnvelopeTarget::Open);

        for target in [
            GateEnvelopeTarget::Open,
            GateEnvelopeTarget::VadClose,
            GateEnvelopeTarget::MuteClose,
            GateEnvelopeTarget::Open,
        ] {
            let mut buf = adversarial.clone();
            env.apply_in_place(&mut buf, target);
            assert!(
                buf.iter().all(|s| s.is_finite()),
                "SmoothGateEnvelope(sr={sr}, {target:?}) emitted non-finite sample"
            );
            let g = env.current_gain();
            assert!(g.is_finite() && (0.0..=1.0).contains(&g));
        }

        // Closed mute ramp must converge to strict 0.0 with no NaN leakage.
        let mut tail = vec![f32::NAN; 1024];
        env.apply_in_place(&mut tail, GateEnvelopeTarget::MuteClose);
        assert!(tail.iter().all(|s| s.is_finite()));
        assert!(env.is_silent());
        assert_eq!(tail[tail.len() - 1], 0.0);
    }

    // 4. PlayoutDriftController with non-finite and negative inputs.
    for bad_target in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -10.0, 20.0] {
        let mut drift = PlayoutDriftController::new(bad_target);
        drift.set_target_fill_ms(f64::NAN);
        drift.set_target_fill_ms(-5.0);
        for &(fill, dt) in &[
            (f64::NAN, 10.0),
            (10.0, f64::NAN),
            (f64::INFINITY, 10.0),
            (10.0, f64::INFINITY),
            (-1.0, 10.0),
            (10.0, -1.0),
            (0.0, 0.0),
            (500.0, 10.0),
            (0.0, 300.0),
        ] {
            let rate = drift.update(fill, dt);
            assert!(
                rate.is_finite() && (0.998..=1.002).contains(&rate),
                "drift rate out of bounds: {rate}"
            );
        }
    }

    // 5. Scalar DSP helpers on adversarial floats.
    for &x in &adversarial {
        let clipped = soft_clip(x);
        assert!(clipped.is_finite() && (-1.0..=1.0).contains(&clipped));
        let gain = clamp_peer_gain(x);
        assert!(gain.is_finite() && (0.0..=2.0).contains(&gain));
    }
    assert!(validate_audio_gain(f32::NAN, "in").is_err());
    assert!(validate_audio_gain(f32::INFINITY, "in").is_err());
    assert!(validate_audio_gain(f32::NEG_INFINITY, "in").is_err());
    assert!(validate_audio_gain(-0.01, "in").is_err());
    assert!(validate_audio_gain(2.01, "in").is_err());
}

#[test]
fn audio_pcm_resampling_mixing_and_ramping_handle_adversarial_buffers() {
    let adversarial = adversarial_f32_samples();
    let mut pcm_out = Vec::new();

    // Resample f32 -> mono 48k i16 across empty, odd-length, stereo, mono, and zero-arg edges.
    resample_f32_to_mono_48k(&[], TARGET_SAMPLE_RATE, 2, &mut pcm_out);
    assert!(pcm_out.is_empty());
    resample_f32_to_mono_48k(&adversarial, 0, 2, &mut pcm_out);
    assert!(pcm_out.is_empty());
    resample_f32_to_mono_48k(&adversarial, TARGET_SAMPLE_RATE, 0, &mut pcm_out);
    assert!(pcm_out.is_empty());
    // Single sample with 2 channels -> 0 complete frames, no panic.
    resample_f32_to_mono_48k(&adversarial[..1], TARGET_SAMPLE_RATE, 2, &mut pcm_out);
    assert!(pcm_out.is_empty());

    for rate in [TARGET_SAMPLE_RATE, 44_100, 16_000, 96_000] {
        for channels in [1_usize, 2, 3] {
            for len in [1_usize, 3, 5, adversarial.len()] {
                resample_f32_to_mono_48k(&adversarial[..len], rate, channels, &mut pcm_out);
                if len < channels {
                    assert!(pcm_out.is_empty());
                } else {
                    assert!(!pcm_out.is_empty());
                }
            }
        }
    }

    // Resample mono 48k i16 -> interleaved f32 across empty, odd, and extreme i16 values.
    let mut f32_out = Vec::new();
    let extreme_i16 = [i16::MIN, i16::MAX, 0, -1, 1, i16::MIN, i16::MAX];
    resample_mono_48k_to_f32(&[], TARGET_SAMPLE_RATE, 2, &mut f32_out);
    assert!(f32_out.is_empty());
    resample_mono_48k_to_f32(&extreme_i16, 0, 2, &mut f32_out);
    assert!(f32_out.is_empty());
    resample_mono_48k_to_f32(&extreme_i16, TARGET_SAMPLE_RATE, 0, &mut f32_out);
    assert!(f32_out.is_empty());

    for rate in [TARGET_SAMPLE_RATE, 44_100, 16_000] {
        for channels in [1_usize, 2] {
            for len in [1_usize, 3, extreme_i16.len()] {
                resample_mono_48k_to_f32(&extreme_i16[..len], rate, channels, &mut f32_out);
                assert_eq!(f32_out.len() % channels, 0);
                assert!(
                    f32_out
                        .iter()
                        .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
                );
            }
        }
    }

    // Ramped and per-peer gains + mixer with non-finite gains, empty slices, and odd lengths.
    for bad_gain in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -10.0, 10.0] {
        let mut cur = bad_gain;
        let mut empty: [i16; 0] = [];
        apply_ramped_gain_i16(&mut empty, &mut cur, bad_gain);
        assert!(cur.is_finite() && (0.0..=2.0).contains(&cur));

        let mut odd = extreme_i16;
        cur = bad_gain;
        apply_ramped_gain_i16(&mut odd, &mut cur, bad_gain);
        assert!(cur.is_finite() && (0.0..=2.0).contains(&cur));

        let mut combined = extreme_i16;
        let mut c_gain = bad_gain;
        apply_ramped_combined_gain_i16(&mut combined, &mut c_gain, bad_gain);
        assert!(c_gain.is_finite() && (0.0..=4.0).contains(&c_gain));

        apply_peer_gain_i16(&extreme_i16, bad_gain, &mut pcm_out);
        assert_eq!(pcm_out.len(), extreme_i16.len());
    }

    let short: [i16; 3] = [i16::MAX, i16::MIN, 12_345];
    mix_streams_48k(
        &[
            (&extreme_i16, f32::NAN),
            (&short, f32::INFINITY),
            (&[], 1.5),
            (&extreme_i16, 10.0),
        ],
        &mut pcm_out,
    );
    assert_eq!(pcm_out.len(), extreme_i16.len());

    // Synthetic tone generator with non-finite phase/freq/amplitude and odd output buffer.
    let mut phase = f64::NAN;
    let mut tone = [123_i16; 7];
    fill_synthetic_tone_pcm(&mut phase, f64::NAN, TARGET_SAMPLE_RATE, 0.5, &mut tone);
    assert_eq!(tone, [0; 7]);
    fill_synthetic_tone_pcm(&mut phase, 440.0, 0, 0.5, &mut tone);
    assert_eq!(tone, [0; 7]);
    fill_synthetic_tone_pcm(&mut phase, 440.0, TARGET_SAMPLE_RATE, f32::NAN, &mut tone);
    assert_eq!(tone, [0; 7]);
    fill_synthetic_tone_pcm(&mut phase, 440.0, TARGET_SAMPLE_RATE, 10.0, &mut tone);
    assert!(phase.is_finite());
    fill_synthetic_tone_pcm(&mut phase, 440.0, TARGET_SAMPLE_RATE, 0.5, &mut []);
}

#[test]
fn voice_gate_extreme_thresholds_empty_odd_buffers_and_rapid_mode_switching() {
    let silence = [0_i16; FRAME_SAMPLES_10MS];
    let loud = [12_000_i16; FRAME_SAMPLES_10MS];
    let full_scale_odd = [i16::MIN, i16::MAX, i16::MIN];
    let single_loud = [16_000_i16];

    // Check compute_rms_and_db directly on empty and odd buffers.
    for buf in [
        &[][..],
        &[0_i16][..],
        &single_loud[..],
        &full_scale_odd[..],
        &silence[..],
    ] {
        let (rms, db) = compute_rms_and_db(buf);
        assert!(rms.is_finite() && (0.0..=1.0).contains(&rms));
        assert!(db.is_finite() && (-100.0..=0.0).contains(&db));
    }

    // Extreme and non-finite VAD thresholds must sanitize cleanly and never yield NaN.
    for raw_db in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -1000.0,
        1000.0,
        -96.0,
        0.0,
    ] {
        let mut gate = VoiceGate::new(VoiceMode::Vad {
            threshold_db: raw_db,
        });
        let VoiceMode::Vad { threshold_db } = gate.mode() else {
            panic!("expected Vad mode");
        };
        assert!(
            threshold_db.is_finite() && (-96.0..=0.0).contains(&threshold_db),
            "unsanitized threshold {threshold_db} for input {raw_db}"
        );

        for (step, samples) in [
            &[][..],
            &single_loud[..],
            &full_scale_odd[..],
            &silence[..],
            &loud[..],
        ]
        .into_iter()
        .enumerate()
        {
            let out = gate.evaluate_at_ms(samples, (step as u64) * 20);
            assert!(out.rms.is_finite() && (0.0..=1.0).contains(&out.rms));
            assert!(out.db.is_finite() && (-100.0..=0.0).contains(&out.db));
        }
    }

    // Rapid switching between VAD (normal + extreme always-open-like -1000 dB) and PTT (active/inactive).
    let modes = [
        VoiceMode::Vad {
            threshold_db: -42.0,
        },
        VoiceMode::PushToTalk { active: true },
        VoiceMode::PushToTalk { active: false },
        VoiceMode::Vad {
            threshold_db: -1000.0,
        },
        VoiceMode::Vad {
            threshold_db: f32::NAN,
        },
        VoiceMode::Vad {
            threshold_db: 1000.0,
        },
        VoiceMode::PushToTalk { active: true },
        VoiceMode::Vad {
            threshold_db: f32::NEG_INFINITY,
        },
    ];
    let buffers: [&[i16]; 5] = [&[], &silence, &single_loud, &full_scale_odd, &loud];

    let mut gate = VoiceGate::new(VoiceMode::Vad {
        threshold_db: -42.0,
    });
    for i in 0..200_u64 {
        let mode = modes[(i as usize) % modes.len()];
        gate.set_mode(mode);
        let buf = buffers[(i as usize) % buffers.len()];
        let out = gate.evaluate_at_ms(buf, i * 10);
        assert!(out.rms.is_finite() && (0.0..=1.0).contains(&out.rms));
        assert!(out.db.is_finite() && (-100.0..=0.0).contains(&out.db));
        if i % 17 == 0 {
            gate.force_release();
            let _ = gate.take_force_cut();
        }
        if i % 43 == 0 {
            gate.reset();
        }
    }

    // Verify VAD -> PTT(inactive) transition does not leak VAD hold into PTT.
    let mut gate = VoiceGate::new(VoiceMode::Vad {
        threshold_db: -40.0,
    });
    assert!(gate.evaluate_at_ms(&loud, 100).transmitting);
    assert!(
        gate.evaluate_at_ms(&silence, 100 + VAD_HOLD_MS - 1)
            .transmitting
    );
    gate.set_mode(VoiceMode::PushToTalk { active: false });
    assert!(
        !gate
            .evaluate_at_ms(&silence, 100 + VAD_HOLD_MS)
            .transmitting,
        "switching VAD -> inactive PTT must not keep transmitting"
    );

    // Verify PTT active -> inactive holds for PTT_HOLD_MS unless force_release() is invoked.
    gate.set_mode(VoiceMode::PushToTalk { active: true });
    assert!(gate.evaluate_at_ms(&silence, 1_000).transmitting);
    gate.set_mode(VoiceMode::PushToTalk { active: false });
    assert!(
        gate.evaluate_at_ms(&silence, 1_000 + PTT_HOLD_MS - 1)
            .transmitting
    );
    gate.force_release();
    assert!(
        !gate
            .evaluate_at_ms(&silence, 1_000 + PTT_HOLD_MS)
            .transmitting
    );
    assert!(gate.take_force_cut());
}

#[cfg(feature = "screen-capture")]
mod screen_capture_edges {
    use rudis_rtc::screen_capture::{
        downmix_stereo_to_mono_i16, fit_even_dimensions, scale_rgba_fit,
    };

    #[test]
    fn screen_scale_extreme_odd_prime_and_standard_dimensions() {
        type FitEvenCase = (u32, u32, u32, u32, (u32, u32));
        let cases: &[FitEvenCase] = &[
            (1, 1, 1280, 720, (2, 2)),
            (1, 1080, 1920, 1080, (2, 1080)),
            (1, 1080, 1280, 720, (2, 720)),
            (1920, 1, 1920, 1080, (1920, 2)),
            (1920, 1, 1280, 720, (1280, 2)),
            (1366, 768, 1280, 720, (1280, 718)),
            (2560, 1440, 1920, 1080, (1920, 1080)),
            (3840, 2160, 1920, 1080, (1920, 1080)),
            (3, 5, 2, 2, (2, 2)),
            (7, 11, 1281, 721, (6, 10)),
            (13, 17, 11, 13, (8, 12)),
            (997, 503, 640, 360, (640, 322)),
        ];

        let mut dst = Vec::new();
        let pixel = [17_u8, 89, 203, 255];

        for &(src_w, src_h, max_w, max_h, expected) in cases {
            let dims = fit_even_dimensions(src_w, src_h, max_w, max_h);
            assert_eq!(
                dims,
                Some(expected),
                "fit_even_dimensions({src_w}x{src_h} -> {max_w}x{max_h})"
            );
            assert_eq!(expected.0 % 2, 0);
            assert_eq!(expected.1 % 2, 0);
            assert!(expected.0 >= 2 && expected.0 <= max_w);
            assert!(expected.1 >= 2 && expected.1 <= max_h);

            let src_pixels = (src_w as usize) * (src_h as usize);
            let src = pixel.repeat(src_pixels);
            let scaled = scale_rgba_fit(&src, src_w, src_h, max_w, max_h, &mut dst);
            assert_eq!(
                scaled,
                Some(expected),
                "scale_rgba_fit({src_w}x{src_h} -> {max_w}x{max_h})"
            );
            let expected_len = (expected.0 as usize) * (expected.1 as usize) * 4;
            assert_eq!(dst.len(), expected_len);
            assert_eq!(&dst[..4], &pixel);
            let mid =
                ((expected.1 as usize / 2) * (expected.0 as usize) + (expected.0 as usize / 2)) * 4;
            assert_eq!(&dst[mid..mid + 4], &pixel);
            assert_eq!(&dst[expected_len - 4..], &pixel);
        }

        // Invalid dimensions are rejected cleanly without panicking.
        for (src_w, src_h, max_w, max_h) in [
            (0, 0, 1280, 720),
            (0, 720, 1280, 720),
            (1280, 0, 1280, 720),
            (4, 4, 0, 720),
            (4, 4, 1, 720),
            (4, 4, 1280, 1),
            (16_385, 100, 1920, 1080),
            (100, 16_385, 1920, 1080),
            (100, 100, 16_385, 1080),
        ] {
            assert_eq!(fit_even_dimensions(src_w, src_h, max_w, max_h), None);
        }
    }

    #[test]
    fn screen_scale_truncated_and_oversized_input_buffers_never_panic() {
        let sentinel = vec![0xEE_u8; 16];
        let mut dst = sentinel.clone();

        for (src_w, src_h, max_w, max_h) in [
            (1_u32, 1_u32, 2_u32, 2_u32),
            (2, 2, 2, 2),
            (3, 5, 2, 2),
            (13, 17, 10, 10),
            (1366, 768, 1280, 720),
        ] {
            let expected_src = (src_w as usize) * (src_h as usize) * 4;
            let short_lens = [
                0,
                1,
                3.min(expected_src - 1),
                expected_src / 2,
                expected_src - 1,
            ];
            for short_len in short_lens {
                let short_buf = vec![0x42_u8; short_len];
                dst.clone_from(&sentinel);
                assert_eq!(
                    scale_rgba_fit(&short_buf, src_w, src_h, max_w, max_h, &mut dst),
                    None,
                    "truncated buffer ({short_len} < {expected_src}) must return None"
                );
                assert_eq!(
                    dst, sentinel,
                    "failed scale must leave destination untouched"
                );
            }

            // Oversized input with trailing garbage bytes must succeed cleanly.
            let mut oversized = [99_u8, 100, 101, 255].repeat((src_w as usize) * (src_h as usize));
            oversized.extend_from_slice(&[0x00; 17]);
            let out = scale_rgba_fit(&oversized, src_w, src_h, max_w, max_h, &mut dst);
            assert!(out.is_some());
            assert_eq!(&dst[..4], &[99, 100, 101, 255]);
        }

        // Stereo-to-mono i16 downmix with empty, odd-length, and extreme i16::MIN/MAX pairs.
        let mut mono = Vec::new();
        downmix_stereo_to_mono_i16(&[], &mut mono);
        assert!(mono.is_empty());

        downmix_stereo_to_mono_i16(&[i16::MIN], &mut mono);
        assert!(mono.is_empty());

        downmix_stereo_to_mono_i16(
            &[
                i16::MIN,
                i16::MIN,
                i16::MAX,
                i16::MAX,
                i16::MIN,
                i16::MAX,
                42,
            ],
            &mut mono,
        );
        assert_eq!(mono, vec![i16::MIN, i16::MAX, 0]);
    }
}

#[test]
fn shm_video_ring_wraparound_stress_and_dynamic_resolution_switches() {
    let path = temp_shm_path("wrap-res-switch");
    // 3 slots with full 1080p capacity: forces rapid wraparound while testing live 720p/1080p/480p switches.
    let mut reader = ShmVideoRing::create(path.clone(), 3, DEFAULT_SHM_SLOT_CAPACITY)
        .expect("create 3-slot 1080p shm ring");
    let mut writer = ShmVideoRing::open(&path).expect("open shm ring");

    // 1. Live resolution switches: 720p -> 1080p -> 480p -> odd 3x5 (60 B) -> 1x1 (4 B).
    let res_sequence: &[(u32, u32, u8)] = &[
        (1280, 720, 0x11),
        (1920, 1080, 0x22),
        (640, 480, 0x33),
        (3, 5, 0x44),
        (1, 1, 0x55),
        (1280, 720, 0x66),
    ];
    let mut last_seq = 0_u64;
    for &(w, h, fill) in res_sequence {
        let len = (w as usize) * (h as usize) * 4;
        let payload = vec![fill; len];
        let written_seq = writer
            .write_frame(VideoSlot::LocalScreen, w, h, &payload)
            .expect("write dynamic resolution frame");
        assert!(written_seq > last_seq);

        let mut got = Vec::new();
        let count = reader
            .read_new_frames(|meta, bytes| {
                got.push((
                    meta.slot,
                    meta.seq,
                    meta.width,
                    meta.height,
                    bytes.len(),
                    bytes[0],
                    bytes[bytes.len() / 2],
                    bytes[bytes.len() - 1],
                ));
            })
            .expect("read dynamic resolution frame");
        assert_eq!(count, 1);
        assert_eq!(
            got,
            vec![(
                VideoSlot::LocalScreen,
                written_seq,
                w,
                h,
                len,
                fill,
                fill,
                fill,
            )]
        );
        last_seq = written_seq;
    }

    // 2. Stress 150 overwrites across 3 slots (50 full ring wraps) with interleaved slots.
    let peer_a = Uuid::new_v4();
    let peer_b = Uuid::new_v4();
    let slots = [
        VideoSlot::LocalPreview,
        VideoSlot::LocalScreen,
        VideoSlot::Remote(peer_a),
        VideoSlot::RemoteScreen(peer_b),
    ];
    let mut max_seen_seq = std::collections::HashMap::<VideoSlot, u64>::new();
    let mut total_delivered = 0_usize;

    for i in 0..150_u32 {
        let slot = slots[(i as usize) % slots.len()];
        let (w, h) = match i % 4 {
            0 => (2, 2),
            1 => (3, 3),
            2 => (4, 2),
            _ => (1, 5),
        };
        let tag = (i % 251) as u8;
        let payload = vec![tag; (w as usize) * (h as usize) * 4];
        writer
            .write_frame(slot, w, h, &payload)
            .expect("stress write_frame");

        // Read every 7 writes so multiple ring wraparounds occur between polls.
        if i % 7 == 6 || i == 149 {
            let mut prev_poll_seq = 0_u64;
            let count = reader
                .read_new_frames(|meta, bytes| {
                    assert!(
                        meta.seq > prev_poll_seq,
                        "frames within a poll must be delivered in ascending seq order"
                    );
                    prev_poll_seq = meta.seq;
                    let prev_slot_seq = max_seen_seq.get(&meta.slot).copied().unwrap_or(0);
                    assert!(
                        meta.seq > prev_slot_seq,
                        "stale frame delivered for {:?}: {} <= {}",
                        meta.slot,
                        meta.seq,
                        prev_slot_seq
                    );
                    max_seen_seq.insert(meta.slot, meta.seq);
                    assert_eq!(
                        bytes.len(),
                        (meta.width as usize) * (meta.height as usize) * 4
                    );
                    let first = bytes[0];
                    assert!(bytes.iter().all(|&b| b == first), "torn payload detected");
                })
                .expect("stress read_new_frames");
            total_delivered += count;
        }
    }
    assert!(total_delivered > 0);
    // Subsequent poll with no new writes delivers 0 frames.
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("unexpected frame"))
            .expect("idle read"),
        0
    );

    drop(writer);
    drop(reader);
    #[cfg(not(unix))]
    let _ = fs::remove_file(&path);
    assert!(!path.exists());
}

#[test]
fn shm_video_ring_rejects_invalid_truncated_and_corrupted_headers_and_payloads() {
    // 1. Invalid create() parameters.
    let bad_path = temp_shm_path("bad-create");
    assert!(matches!(
        ShmVideoRing::create(bad_path.clone(), 0, 64),
        Err(IpcError::CorruptHeader(_))
    ));
    assert!(matches!(
        ShmVideoRing::create(bad_path.clone(), MAX_SHM_SLOT_COUNT + 1, 64),
        Err(IpcError::CorruptHeader(_))
    ));
    assert!(matches!(
        ShmVideoRing::create(bad_path.clone(), 2, 0),
        Err(IpcError::CorruptHeader(_))
    ));
    assert!(matches!(
        ShmVideoRing::create(bad_path.clone(), 2, MAX_SHM_SLOT_CAPACITY + 4),
        Err(IpcError::CorruptHeader(_))
    ));
    assert!(!bad_path.exists());

    // 2. Invalid / truncated files rejected by open().
    let make_raw_file = |tag: &str, bytes: &[u8]| -> PathBuf {
        let p = temp_shm_path(tag);
        fs::write(&p, bytes).expect("write test shm file");
        p
    };

    let empty_file = make_raw_file("empty", &[]);
    assert!(matches!(
        ShmVideoRing::open(&empty_file),
        Err(IpcError::CorruptHeader(_))
    ));
    let _ = fs::remove_file(&empty_file);

    let short_hdr_file = make_raw_file("short-hdr", &[0_u8; SHM_HEADER_SIZE - 1]);
    assert!(matches!(
        ShmVideoRing::open(&short_hdr_file),
        Err(IpcError::CorruptHeader(_))
    ));
    let _ = fs::remove_file(&short_hdr_file);

    let build_header =
        |magic: [u8; 4], version: u32, slot_count: u32, slot_cap: u32| -> [u8; SHM_HEADER_SIZE] {
            let mut hdr = [0_u8; SHM_HEADER_SIZE];
            hdr[0..4].copy_from_slice(&magic);
            hdr[4..8].copy_from_slice(&version.to_le_bytes());
            hdr[8..12].copy_from_slice(&slot_count.to_le_bytes());
            hdr[12..16].copy_from_slice(&slot_cap.to_le_bytes());
            hdr
        };

    let bad_headers: &[(&str, Vec<u8>)] = &[
        (
            "bad-magic",
            build_header(*b"NOPE", SHM_VERSION, 2, 64).to_vec(),
        ),
        (
            "bad-ver",
            build_header(SHM_MAGIC, SHM_VERSION + 1, 2, 64).to_vec(),
        ),
        (
            "zero-slots",
            build_header(SHM_MAGIC, SHM_VERSION, 0, 64).to_vec(),
        ),
        (
            "too-many-slots",
            build_header(SHM_MAGIC, SHM_VERSION, MAX_SHM_SLOT_COUNT + 1, 64).to_vec(),
        ),
        (
            "zero-cap",
            build_header(SHM_MAGIC, SHM_VERSION, 2, 0).to_vec(),
        ),
        (
            "too-big-cap",
            build_header(
                SHM_MAGIC,
                SHM_VERSION,
                2,
                (MAX_SHM_SLOT_CAPACITY + 4) as u32,
            )
            .to_vec(),
        ),
        // Valid header claiming 2 slots of 64 bytes, but file ends right after global header.
        (
            "truncated-slots",
            build_header(SHM_MAGIC, SHM_VERSION, 2, 64).to_vec(),
        ),
    ];

    for (tag, bytes) in bad_headers {
        let p = make_raw_file(tag, bytes);
        assert!(
            matches!(ShmVideoRing::open(&p), Err(IpcError::CorruptHeader(_))),
            "expected CorruptHeader for {tag}"
        );
        let _ = fs::remove_file(&p);
    }

    // 3. write_frame() rejections and live slot-header corruption on read_new_frames().
    let path = temp_shm_path("corrupt-live");
    let mut reader = ShmVideoRing::create(path.clone(), 2, 64).expect("create ring");
    let mut writer = ShmVideoRing::open(&path).expect("open ring");

    assert!(matches!(
        writer.write_frame(VideoSlot::LocalPreview, 0, 4, &[0; 16]),
        Err(IpcError::CorruptFrame(_))
    ));
    assert!(matches!(
        writer.write_frame(VideoSlot::LocalPreview, 4, 0, &[0; 16]),
        Err(IpcError::CorruptFrame(_))
    ));
    assert!(matches!(
        writer.write_frame(VideoSlot::LocalPreview, 2, 2, &[0; 15]),
        Err(IpcError::CorruptFrame(_))
    ));
    assert!(matches!(
        writer.write_frame(VideoSlot::LocalPreview, 8, 8, &[0; 8 * 8 * 4]),
        Err(IpcError::FrameTooLarge {
            actual: 256,
            capacity: 64
        })
    ));

    let write_raw_slot0 =
        |seq_before: u64, kind: u32, w: u32, h: u32, payload_len: u32, seq_after: u64| {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open shm for raw slot write");
            let mut hdr = [0_u8; SHM_SLOT_HEADER_SIZE];
            hdr[0..8].copy_from_slice(&seq_before.to_le_bytes());
            hdr[8..12].copy_from_slice(&kind.to_le_bytes());
            hdr[12..16].copy_from_slice(&w.to_le_bytes());
            hdr[16..20].copy_from_slice(&h.to_le_bytes());
            hdr[20..24].copy_from_slice(&payload_len.to_le_bytes());
            hdr[40..48].copy_from_slice(&seq_after.to_le_bytes());
            f.seek(SeekFrom::Start(SHM_HEADER_SIZE as u64))
                .expect("seek slot 0");
            f.write_all(&hdr).expect("write slot 0 header");
            f.flush().expect("flush slot 0");
        };

    // Torn seqlock (seq_before + 1 != seq_after): must be skipped cleanly with Ok(0).
    write_raw_slot0(11, SLOT_KIND_LOCAL, 2, 2, 16, 10);
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("torn frame must not be delivered"))
            .expect("torn frame skipped"),
        0
    );

    // Odd seq_after: isolated/skipped with Ok(0) without delivering a frame.
    write_raw_slot0(12, SLOT_KIND_LOCAL, 2, 2, 16, 13);
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("odd seq_after frame must not be delivered"))
            .expect("odd seq_after skipped"),
        0
    );

    // Payload length mismatch vs width*height*4: isolated/skipped with Ok(0).
    write_raw_slot0(15, SLOT_KIND_LOCAL, 2, 2, 12, 16);
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("mismatched payload_len must not be delivered"))
            .expect("mismatched payload_len skipped"),
        0
    );

    // Valid dimensions whose RGBA length exceeds slot_capacity (64): isolated/skipped with Ok(0).
    write_raw_slot0(17, SLOT_KIND_LOCAL, 8, 8, 256, 18);
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("oversized slot must not be delivered"))
            .expect("oversized slot skipped"),
        0
    );

    // Unknown slot kind: isolated/skipped with Ok(0).
    write_raw_slot0(19, 99, 2, 2, 16, 20);
    assert_eq!(
        reader
            .read_new_frames(|_, _| panic!("unknown slot kind must not be delivered"))
            .expect("unknown slot kind skipped"),
        0
    );

    // Corrupt global magic while open: read_new_frames returns CorruptHeader.
    {
        let mut f = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open shm to corrupt magic");
        f.seek(SeekFrom::Start(0)).expect("seek 0");
        f.write_all(b"DEAD").expect("corrupt magic");
        f.flush().expect("flush");
    }
    assert!(matches!(
        reader.read_new_frames(|_, _| {}),
        Err(IpcError::CorruptHeader(_))
    ));

    drop(writer);
    drop(reader);
    #[cfg(not(unix))]
    let _ = fs::remove_file(&path);
    assert!(!path.exists());
}
