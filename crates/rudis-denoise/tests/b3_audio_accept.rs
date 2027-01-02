//! Multimodal audio acceptance generator for Stage 4 B3 (`FastEnhancer-M` silence bypass
//! and 20 ms pre-roll warmup).
//!
//! Generates deterministic formant-syllabic speech (~4.5 s @ 48 kHz mono 16-bit PCM)
//! containing:
//! - Crisp voiceless plosives (`п` / `т` / `к`) followed by voiced formant vowels
//! - Stationary light background noise during active speech segments
//! - Two deep-silence pauses (`< -65 dBFS`, `850 ms > 600 ms`) exercising the
//!   `FastEnhancer-M` silence bypass fast-path and 20 ms pre-roll wake-up
//!
//! Run with:
//! `cargo test -p rudis-denoise --release --test b3_audio_accept -- --ignored --nocapture`

use std::f32::consts::PI;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rudis_denoise::denoise::DenoiseFrameOutcome;
use rudis_denoise::{
    FRAME_SAMPLES_10MS, NoiseSuppressionMode, TARGET_SAMPLE_RATE, VoiceNoiseSuppressor,
    compute_rms_and_db, fast_enhancer_available,
};

const ACCEPT_DIR: &str = "/tmp/rudis-stage4-accept";

/// Pure-Rust deterministic LCG PRNG for reproducible plosive bursts and noise floor.
struct Lcg {
    state: u64,
}

impl Lcg {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_f32_signed(&mut self) -> f32 {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let bits = ((self.state >> 40) as u32) as f32 / ((1u32 << 24) as f32);
        bits * 2.0 - 1.0
    }
}

/// Simple second-order resonant bandpass filter for formant synthesis.
#[derive(Clone, Copy)]
struct FormantBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl FormantBiquad {
    fn new(center_hz: f32, bandwidth_hz: f32, sample_rate: f32) -> Self {
        let mut f = Self {
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        };
        f.tune(center_hz, bandwidth_hz, sample_rate);
        f
    }

    fn tune(&mut self, center_hz: f32, bandwidth_hz: f32, sample_rate: f32) {
        let r = (-PI * bandwidth_hz / sample_rate).exp();
        let omega = 2.0 * PI * center_hz / sample_rate;
        let a1 = -2.0 * r * omega.cos();
        let a2 = r * r;
        let gain = (1.0 - r) * (1.0 - r * r).max(0.01).sqrt();
        self.b0 = gain;
        self.b1 = 0.0;
        self.b2 = -gain * r;
        self.a1 = a1;
        self.a2 = a2;
    }

    fn reset(&mut self) {
        self.x1 = 0.0;
        self.x2 = 0.0;
        self.y1 = 0.0;
        self.y2 = 0.0;
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

#[derive(Clone, Copy)]
struct SyllableSpec {
    /// Center frequency (Hz) of the plosive burst (`п` ~ 850, `т` ~ 3200, `к` ~ 1950).
    plosive_hz: f32,
    plosive_bw_hz: f32,
    plosive_ms: usize,
    /// Three vowel formants (F1, F2, F3) in Hz.
    formants: [f32; 3],
    vowel_ms: usize,
    pitch_start_hz: f32,
    pitch_end_hz: f32,
}

fn synth_syllable(spec: SyllableSpec, noise_amp: f32, rng: &mut Lcg, out: &mut Vec<i16>) {
    let sr = TARGET_SAMPLE_RATE as f32;
    let plosive_samples = spec.plosive_ms * (TARGET_SAMPLE_RATE as usize) / 1000;
    let vowel_samples = spec.vowel_ms * (TARGET_SAMPLE_RATE as usize) / 1000;

    // 1. Sharp plosive burst (п / т / к, ~10 ms) with brief formant excitation at onset.
    let mut burst_filter = FormantBiquad::new(spec.plosive_hz, spec.plosive_bw_hz, sr);
    let mut f1 = FormantBiquad::new(spec.formants[0], 90.0, sr);
    let mut f2 = FormantBiquad::new(spec.formants[1], 130.0, sr);
    let mut f3 = FormantBiquad::new(spec.formants[2], 180.0, sr);
    for i in 0..plosive_samples {
        let t = i as f32 / plosive_samples.max(1) as f32;
        let env = if t < 0.15 {
            t / 0.15
        } else {
            (-3.2 * (t - 0.15)).exp()
        };
        let white = rng.next_f32_signed();
        let shaped = burst_filter.process(white) * 5.0 * env;
        // Brief aspiration/voicing ramp into the first vowel pitch period.
        let onset_voice = (2.0 * PI * spec.pitch_start_hz * (i as f32) / sr).sin() * 0.25 * t;
        let bg = rng.next_f32_signed() * noise_amp;
        let sample = (shaped * 0.45 + onset_voice + bg).clamp(-0.95, 0.95);
        out.push((sample * 32_767.0).round() as i16);
    }

    // 2. Voiced vowel with glottal pulse train shaped by 3 formant resonators.
    f1.reset();
    f2.reset();
    f3.reset();

    let mut phase = 0.0f32;
    for i in 0..vowel_samples {
        let frac = i as f32 / vowel_samples.max(1) as f32;
        let f0 = spec.pitch_start_hz + (spec.pitch_end_hz - spec.pitch_start_hz) * frac;
        phase = (phase + f0 / sr) % 1.0;

        // Smooth Rosenberg-like glottal pulse (rich harmonics, clean pitch).
        let glottal = if phase < 0.4 {
            0.5 * (1.0 - (PI * phase / 0.4).cos())
        } else if phase < 0.56 {
            (PI * (phase - 0.4) / 0.32).cos()
        } else {
            0.0
        } - 0.25;

        let voiced =
            f1.process(glottal) * 3.2 + f2.process(glottal) * 2.1 + f3.process(glottal) * 1.0;

        // Crisp 4 ms vowel onset attack and 25 ms release.
        let env = if frac < 0.02 {
            frac / 0.02
        } else if frac > 0.85 {
            ((1.0 - frac) / 0.15).max(0.0)
        } else {
            1.0
        };
        let bg = rng.next_f32_signed() * noise_amp;
        let sample = (voiced * 0.45 * env + bg).clamp(-0.95, 0.95);
        out.push((sample * 32_767.0).round() as i16);
    }
}

fn append_deep_silence(ms: usize, rng: &mut Lcg, out: &mut Vec<i16>) {
    let count = ms * (TARGET_SAMPLE_RATE as usize) / 1000;
    // Amplitude ~6 LSB => RMS ~ -75 dBFS (strictly below -65 dBFS).
    for _ in 0..count {
        let s = (rng.next_f32_signed() * 6.0).round() as i16;
        out.push(s);
    }
}

fn append_inter_syllable_bg(ms: usize, noise_amp: f32, rng: &mut Lcg, out: &mut Vec<i16>) {
    let count = ms * (TARGET_SAMPLE_RATE as usize) / 1000;
    for _ in 0..count {
        let s = (rng.next_f32_signed() * noise_amp * 32_767.0).round() as i16;
        out.push(s);
    }
}

struct SegmentSpan {
    name: &'static str,
    start_sample: usize,
    end_sample: usize,
    is_deep_silence: bool,
    is_post_wake_plosive: bool,
}

fn build_acceptance_speech() -> (Vec<i16>, Vec<SegmentSpan>) {
    let mut rng = Lcg::new(0x5255_4449_535F_4233);
    let mut samples = Vec::with_capacity(48_000 * 5);
    let mut segments = Vec::new();
    // Light stationary background noise (~-34 dBFS) in speech segments.
    let speech_noise = 0.020f32;

    // Segment 1: Phrase 1 ("па - то - ки"), ~900 ms
    let s1_start = samples.len();
    let phrase1 = [
        SyllableSpec {
            plosive_hz: 850.0,
            plosive_bw_hz: 450.0,
            plosive_ms: 10,
            formants: [730.0, 1090.0, 2440.0], // а
            vowel_ms: 240,
            pitch_start_hz: 125.0,
            pitch_end_hz: 140.0,
        },
        SyllableSpec {
            plosive_hz: 3200.0,
            plosive_bw_hz: 900.0,
            plosive_ms: 10,
            formants: [570.0, 840.0, 2410.0], // о
            vowel_ms: 242,
            pitch_start_hz: 138.0,
            pitch_end_hz: 122.0,
        },
        SyllableSpec {
            plosive_hz: 1950.0,
            plosive_bw_hz: 700.0,
            plosive_ms: 10,
            formants: [270.0, 2290.0, 3010.0], // и
            vowel_ms: 240,
            pitch_start_hz: 128.0,
            pitch_end_hz: 112.0,
        },
    ];
    for (idx, syl) in phrase1.iter().enumerate() {
        synth_syllable(*syl, speech_noise, &mut rng, &mut samples);
        if idx + 1 < phrase1.len() {
            append_inter_syllable_bg(60, speech_noise, &mut rng, &mut samples);
        }
    }
    segments.push(SegmentSpan {
        name: "phrase_1_pa_to_ki",
        start_sample: s1_start,
        end_sample: samples.len(),
        is_deep_silence: false,
        is_post_wake_plosive: false,
    });

    // Segment 2: Deep silence pause 1 (850 ms, < -65 dBFS) -> triggers silence bypass.
    let s2_start = samples.len();
    append_deep_silence(850, &mut rng, &mut samples);
    segments.push(SegmentSpan {
        name: "silence_pause_1_850ms",
        start_sample: s2_start,
        end_sample: samples.len(),
        is_deep_silence: true,
        is_post_wake_plosive: false,
    });

    // Segment 3: Phrase 2 ("па - те - ку") immediately after deep silence -> tests 20 ms pre-roll.
    let s3_start = samples.len();
    let phrase2 = [
        SyllableSpec {
            plosive_hz: 850.0,
            plosive_bw_hz: 450.0,
            plosive_ms: 10,
            formants: [730.0, 1090.0, 2440.0], // па
            vowel_ms: 240,
            pitch_start_hz: 132.0,
            pitch_end_hz: 146.0,
        },
        SyllableSpec {
            plosive_hz: 3300.0,
            plosive_bw_hz: 900.0,
            plosive_ms: 10,
            formants: [530.0, 1840.0, 2480.0], // те
            vowel_ms: 242,
            pitch_start_hz: 144.0,
            pitch_end_hz: 126.0,
        },
        SyllableSpec {
            plosive_hz: 1950.0,
            plosive_bw_hz: 700.0,
            plosive_ms: 10,
            formants: [300.0, 870.0, 2240.0], // ку
            vowel_ms: 240,
            pitch_start_hz: 124.0,
            pitch_end_hz: 110.0,
        },
    ];
    for (idx, syl) in phrase2.iter().enumerate() {
        synth_syllable(*syl, speech_noise, &mut rng, &mut samples);
        if idx + 1 < phrase2.len() {
            append_inter_syllable_bg(60, speech_noise, &mut rng, &mut samples);
        }
    }
    segments.push(SegmentSpan {
        name: "phrase_2_pa_te_ku_post_wake",
        start_sample: s3_start,
        end_sample: samples.len(),
        is_deep_silence: false,
        is_post_wake_plosive: true,
    });

    // Segment 4: Deep silence pause 2 (850 ms, < -65 dBFS).
    let s4_start = samples.len();
    append_deep_silence(850, &mut rng, &mut samples);
    segments.push(SegmentSpan {
        name: "silence_pause_2_850ms",
        start_sample: s4_start,
        end_sample: samples.len(),
        is_deep_silence: true,
        is_post_wake_plosive: false,
    });

    // Segment 5: Phrase 3 ("ка - та - па") immediately after second deep silence.
    let s5_start = samples.len();
    let phrase3 = [
        SyllableSpec {
            plosive_hz: 2000.0,
            plosive_bw_hz: 700.0,
            plosive_ms: 10,
            formants: [730.0, 1090.0, 2440.0], // ка
            vowel_ms: 240,
            pitch_start_hz: 130.0,
            pitch_end_hz: 142.0,
        },
        SyllableSpec {
            plosive_hz: 3250.0,
            plosive_bw_hz: 900.0,
            plosive_ms: 10,
            formants: [730.0, 1090.0, 2440.0], // та
            vowel_ms: 242,
            pitch_start_hz: 140.0,
            pitch_end_hz: 125.0,
        },
        SyllableSpec {
            plosive_hz: 850.0,
            plosive_bw_hz: 450.0,
            plosive_ms: 10,
            formants: [730.0, 1090.0, 2440.0], // па
            vowel_ms: 240,
            pitch_start_hz: 122.0,
            pitch_end_hz: 108.0,
        },
    ];
    for (idx, syl) in phrase3.iter().enumerate() {
        synth_syllable(*syl, speech_noise, &mut rng, &mut samples);
        if idx + 1 < phrase3.len() {
            append_inter_syllable_bg(60, speech_noise, &mut rng, &mut samples);
        }
    }
    segments.push(SegmentSpan {
        name: "phrase_3_ka_ta_pa_post_wake",
        start_sample: s5_start,
        end_sample: samples.len(),
        is_deep_silence: false,
        is_post_wake_plosive: true,
    });

    // Pad tail to a clean multiple of 10 ms (480 samples).
    let rem = samples.len() % FRAME_SAMPLES_10MS;
    if rem != 0 {
        samples.resize(samples.len() + (FRAME_SAMPLES_10MS - rem), 0);
    }

    (samples, segments)
}

/// Pure-Rust RIFF PCM 16-bit mono WAV writer (no external dependencies).
fn write_wav_pcm16_mono(path: &Path, sample_rate: u32, samples: &[i16]) -> std::io::Result<()> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_chunk_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_chunk_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // PCM subchunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // NumChannels = 1 (mono)
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // BlockAlign = 2 bytes
    buf.extend_from_slice(&16u16.to_le_bytes()); // BitsPerSample = 16
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    let mut file = File::create(path)?;
    file.write_all(&buf)?;
    Ok(())
}

#[test]
fn wav_writer_produces_valid_riff_header() {
    let dir = std::env::temp_dir().join(format!("rudis-b3-wav-test-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("tiny.wav");
    let samples = vec![0i16, 1000, -1000, 32767, -32768];
    write_wav_pcm16_mono(&path, TARGET_SAMPLE_RATE, &samples).expect("write wav");
    let raw = fs::read(&path).expect("read wav");
    assert_eq!(&raw[0..4], b"RIFF");
    assert_eq!(&raw[8..12], b"WAVE");
    assert_eq!(&raw[12..16], b"fmt ");
    assert_eq!(&raw[36..40], b"data");
    assert_eq!(raw.len(), 44 + samples.len() * 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "generates /tmp/rudis-stage4-accept/b3-speech.wav and metrics for multimodal listening"]
fn generate_b3_audio_acceptance_artifacts() {
    assert!(
        fast_enhancer_available(),
        "FastEnhancer-M must be compiled and available on this host"
    );

    let out_dir = PathBuf::from(ACCEPT_DIR);
    fs::create_dir_all(&out_dir).expect("create /tmp/rudis-stage4-accept");

    let (input_samples, segments) = build_acceptance_speech();
    let mut output_samples = input_samples.clone();

    let mut suppressor = VoiceNoiseSuppressor::new(NoiseSuppressionMode::FastEnhancer);
    assert!(
        suppressor.prepare(),
        "FastEnhancer-M prepare() must succeed"
    );

    let mut processed_frames = 0usize;
    let mut drain_frames = 0usize;
    let mut bypassed_frames = 0usize;
    let mut processed_us_total = 0u128;
    let mut bypassed_us_total = 0u128;
    let mut max_transition_jump = 0i32;
    let mut prev_outcome = DenoiseFrameOutcome::Processed;
    let mut prev_tail_sample = 0i16;

    for chunk in output_samples.chunks_exact_mut(FRAME_SAMPLES_10MS) {
        let frame: &mut [i16; FRAME_SAMPLES_10MS] = chunk.try_into().expect("480-sample frame");
        let t0 = Instant::now();
        let outcome = suppressor.process_10ms_with_silence_bypass(frame);
        let elapsed_us = t0.elapsed().as_micros();

        if outcome != prev_outcome {
            let jump = (i32::from(frame[0]) - i32::from(prev_tail_sample)).abs();
            if jump > max_transition_jump {
                max_transition_jump = jump;
            }
        }
        prev_tail_sample = frame[FRAME_SAMPLES_10MS - 1];
        prev_outcome = outcome;

        match outcome {
            DenoiseFrameOutcome::Processed => {
                processed_frames += 1;
                processed_us_total += elapsed_us;
            }
            DenoiseFrameOutcome::DrainFrame => {
                drain_frames += 1;
                processed_us_total += elapsed_us;
            }
            DenoiseFrameOutcome::BypassedSilence => {
                bypassed_frames += 1;
                bypassed_us_total += elapsed_us;
            }
        }
    }

    // Two 850 ms deep-silence pauses (> 500 ms hold + 30 ms drain) must bypass >= 50 frames total.
    assert!(
        bypassed_frames >= 50,
        "expected >= 50 bypassed silence frames across two 850 ms pauses, got {bypassed_frames}"
    );
    assert!(
        drain_frames >= 4,
        "expected drain frames before silence bypass, got {drain_frames}"
    );
    assert!(
        max_transition_jump < 12_000,
        "unexpected click/discontinuity across bypass transition: jump={max_transition_jump}"
    );

    let input_wav = out_dir.join("b3-input.wav");
    let speech_wav = out_dir.join("b3-speech.wav");
    let metrics_path = out_dir.join("b3-metrics.txt");

    write_wav_pcm16_mono(&input_wav, TARGET_SAMPLE_RATE, &input_samples)
        .expect("write b3-input.wav");
    write_wav_pcm16_mono(&speech_wav, TARGET_SAMPLE_RATE, &output_samples)
        .expect("write b3-speech.wav");

    let active_frames = (processed_frames + drain_frames).max(1) as f64;
    let avg_active_us = processed_us_total as f64 / active_frames;
    let avg_bypass_us = bypassed_us_total as f64 / bypassed_frames.max(1) as f64;

    let mut report = String::new();
    report.push_str(&format!(
        "sample_rate={} duration_sec={:.2} total_frames={}\n",
        TARGET_SAMPLE_RATE,
        input_samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE),
        input_samples.len() / FRAME_SAMPLES_10MS
    ));
    report.push_str(&format!(
        "processed_frames={} drain_frames={} bypassed_frames={} fe_calls={}\n",
        processed_frames,
        drain_frames,
        bypassed_frames,
        suppressor.fe_calls()
    ));
    report.push_str(&format!(
        "avg_active_us_per_10ms={avg_active_us:.1} avg_bypass_us_per_10ms={avg_bypass_us:.1} max_transition_jump={max_transition_jump}\n"
    ));

    let mut deferred_checks: Vec<(String, f32, f32, bool)> = Vec::new();
    for seg in &segments {
        let (_, in_db) = compute_rms_and_db(&input_samples[seg.start_sample..seg.end_sample]);
        let (_, out_db) = compute_rms_and_db(&output_samples[seg.start_sample..seg.end_sample]);
        report.push_str(&format!(
            "segment={} in_rms_db={in_db:.2} out_rms_db={out_db:.2}\n",
            seg.name
        ));
        if seg.is_deep_silence {
            deferred_checks.push((seg.name.to_owned(), in_db, out_db, true));
        } else {
            let onset_end = (seg.start_sample + FRAME_SAMPLES_10MS * 6).min(seg.end_sample);
            let (_, onset_in_db) = compute_rms_and_db(&input_samples[seg.start_sample..onset_end]);
            let (_, onset_out_db) =
                compute_rms_and_db(&output_samples[seg.start_sample..onset_end]);
            report.push_str(&format!(
                "  onset_60ms: in_rms_db={onset_in_db:.2} out_rms_db={onset_out_db:.2}\n"
            ));
            if seg.is_post_wake_plosive {
                deferred_checks.push((seg.name.to_owned(), onset_in_db, onset_out_db, false));
            }
        }
    }

    fs::write(&metrics_path, &report).expect("write b3-metrics.txt");
    eprintln!("{report}");

    for (label, in_db, out_db, is_silence) in deferred_checks {
        if is_silence {
            assert!(
                in_db < -65.0 && out_db < -65.0,
                "silence segment {label} must stay < -65 dBFS (in={in_db:.2}, out={out_db:.2})"
            );
        } else {
            assert!(
                out_db > -35.0,
                "post-wake plosive onset in {label} was clipped/muted: {out_db:.2} dBFS"
            );
            assert!(
                (out_db - in_db).abs() < 6.0,
                "post-wake onset in {label} (out={out_db:.2} dBFS) diverged >6 dB from input ({in_db:.2} dBFS)"
            );
        }
    }
}
