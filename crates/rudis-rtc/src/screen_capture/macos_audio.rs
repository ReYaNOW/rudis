//! Platform-independent macOS ScreenCaptureKit audio decoding, multi-channel mono downmix,
//! stateful 48 kHz resampling, and `AudioBufferList` bounds validation.

use crate::audio::{FRAME_SAMPLES_10MS, StatefulMonoResampler};
use crate::screen_capture::ScreenAudioPacket;

const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;

/// Minimum accepted source audio sample rate (Hz).
pub const MIN_AUDIO_SAMPLE_RATE_HZ: f64 = 8_000.0;
/// Maximum accepted source audio sample rate (Hz).
pub const MAX_AUDIO_SAMPLE_RATE_HZ: f64 = 384_000.0;
/// Upper bound on a single CoreMedia `AudioBufferList` allocation (64 KiB).
pub const MAX_AUDIO_BUFFER_LIST_BYTES: usize = 64 * 1024;

/// Supported native-endian linear PCM sample formats from CoreAudio / ScreenCaptureKit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmSampleFormat {
    F32,
    I16,
    I32,
}

/// Classifies an `AudioStreamBasicDescription` (`format_flags`, `bits_per_channel`) into a
/// supported native-endian PCM format.
#[must_use]
pub fn classify_asbd_pcm_format(
    format_flags: u32,
    bits_per_channel: u32,
) -> Option<PcmSampleFormat> {
    if (format_flags & K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN) != 0 {
        return None;
    }
    let is_float = (format_flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) != 0;
    if is_float {
        return (bits_per_channel == 32).then_some(PcmSampleFormat::F32);
    }
    match bits_per_channel {
        16 => Some(PcmSampleFormat::I16),
        32 if (format_flags & K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER) != 0 => {
            Some(PcmSampleFormat::I32)
        }
        _ => None,
    }
}

/// Validates and rounds an `AudioStreamBasicDescription.mSampleRate` to an integer Hz rate.
///
/// Rejects `NaN`, infinities, non-positive values, and out-of-range rates outside
/// `MIN_AUDIO_SAMPLE_RATE_HZ..=MAX_AUDIO_SAMPLE_RATE_HZ`.
#[must_use]
pub fn sanitize_sample_rate(sample_rate: f64) -> Option<u32> {
    if !sample_rate.is_finite()
        || !(MIN_AUDIO_SAMPLE_RATE_HZ..=MAX_AUDIO_SAMPLE_RATE_HZ).contains(&sample_rate)
    {
        return None;
    }
    Some(sample_rate.round() as u32)
}

/// Validates `buffer_list_size_needed_out` before allocating aligned storage for `AudioBufferList`.
#[must_use]
pub fn validate_audio_buffer_list_size(size_needed: usize, buffers_offset: usize) -> Option<usize> {
    if size_needed < buffers_offset || size_needed > MAX_AUDIO_BUFFER_LIST_BYTES {
        return None;
    }
    Some(size_needed)
}

/// Validates that `number_buffers` entries of `entry_size` bytes fit inside `allocated_bytes`
/// starting at `buffers_offset`.
#[must_use]
pub fn validate_audio_buffer_list_count(
    number_buffers: u32,
    buffers_offset: usize,
    entry_size: usize,
    allocated_bytes: usize,
) -> Option<usize> {
    let count = usize::try_from(number_buffers).ok()?;
    if count == 0 || entry_size == 0 {
        return None;
    }
    let buffers_bytes = count.checked_mul(entry_size)?;
    let required = buffers_offset.checked_add(buffers_bytes)?;
    if required > allocated_bytes {
        return None;
    }
    Some(count)
}

/// Converts a normalized `f32` PCM sample (`-1.0..=1.0`) to `i16`, mapping non-finite values to 0.
#[inline]
#[must_use]
pub fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

/// Decodes arbitrary-channel planar or interleaved PCM buffers into normalized mono `f32` samples.
pub fn decode_pcm_buffers_to_mono_f32(
    buffers: &[&[u8]],
    format: PcmSampleFormat,
    is_non_interleaved: bool,
    channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if channels == 0 || buffers.is_empty() {
        return;
    }

    if is_non_interleaved {
        let active_bufs = &buffers[..buffers.len().min(channels)];
        let ch_count = active_bufs.len();
        if ch_count == 0 {
            return;
        }
        match format {
            PcmSampleFormat::F32 => {
                let frames = active_bufs
                    .iter()
                    .map(|b| b.as_chunks::<4>().0.len())
                    .min()
                    .unwrap_or(0);
                if frames == 0 {
                    return;
                }
                out.reserve(frames);
                let inv_ch = 1.0_f32 / (ch_count as f32);
                for frame_idx in 0..frames {
                    let mut sum = 0.0_f32;
                    for buf in active_bufs {
                        let chunks = buf.as_chunks::<4>().0;
                        sum += f32::from_ne_bytes(chunks[frame_idx]);
                    }
                    out.push(sum * inv_ch);
                }
            }
            PcmSampleFormat::I16 => {
                let frames = active_bufs
                    .iter()
                    .map(|b| b.as_chunks::<2>().0.len())
                    .min()
                    .unwrap_or(0);
                if frames == 0 {
                    return;
                }
                out.reserve(frames);
                let denom = (ch_count as f64) * 32_768.0;
                for frame_idx in 0..frames {
                    let mut sum = 0_i64;
                    for buf in active_bufs {
                        let chunks = buf.as_chunks::<2>().0;
                        sum += i64::from(i16::from_ne_bytes(chunks[frame_idx]));
                    }
                    out.push((sum as f64 / denom) as f32);
                }
            }
            PcmSampleFormat::I32 => {
                let frames = active_bufs
                    .iter()
                    .map(|b| b.as_chunks::<4>().0.len())
                    .min()
                    .unwrap_or(0);
                if frames == 0 {
                    return;
                }
                out.reserve(frames);
                let denom = (ch_count as f64) * 2_147_483_648.0;
                for frame_idx in 0..frames {
                    let mut sum = 0_i64;
                    for buf in active_bufs {
                        let chunks = buf.as_chunks::<4>().0;
                        sum += i64::from(i32::from_ne_bytes(chunks[frame_idx]));
                    }
                    out.push((sum as f64 / denom) as f32);
                }
            }
        }
        return;
    }

    let buf0 = buffers[0];
    match format {
        PcmSampleFormat::F32 => {
            let chunks = buf0.as_chunks::<4>().0;
            let frames = chunks.len() / channels;
            if frames == 0 {
                return;
            }
            out.reserve(frames);
            let inv_ch = 1.0_f32 / (channels as f32);
            for frame in chunks.chunks_exact(channels) {
                let mut sum = 0.0_f32;
                for bytes in frame {
                    sum += f32::from_ne_bytes(*bytes);
                }
                out.push(sum * inv_ch);
            }
        }
        PcmSampleFormat::I16 => {
            let chunks = buf0.as_chunks::<2>().0;
            let frames = chunks.len() / channels;
            if frames == 0 {
                return;
            }
            out.reserve(frames);
            let denom = (channels as f64) * 32_768.0;
            for frame in chunks.chunks_exact(channels) {
                let mut sum = 0_i64;
                for bytes in frame {
                    sum += i64::from(i16::from_ne_bytes(*bytes));
                }
                out.push((sum as f64 / denom) as f32);
            }
        }
        PcmSampleFormat::I32 => {
            let chunks = buf0.as_chunks::<4>().0;
            let frames = chunks.len() / channels;
            if frames == 0 {
                return;
            }
            out.reserve(frames);
            let denom = (channels as f64) * 2_147_483_648.0;
            for frame in chunks.chunks_exact(channels) {
                let mut sum = 0_i64;
                for bytes in frame {
                    sum += i64::from(i32::from_ne_bytes(*bytes));
                }
                out.push((sum as f64 / denom) as f32);
            }
        }
    }
}

/// Decodes arbitrary-channel planar or interleaved PCM buffers directly into mono `i16` samples
/// without resampling (preserving exact `i16` integer downmix without float roundtrip).
pub fn decode_pcm_buffers_to_mono_i16(
    buffers: &[&[u8]],
    format: PcmSampleFormat,
    is_non_interleaved: bool,
    channels: usize,
    out: &mut Vec<i16>,
) {
    out.clear();
    if channels == 0 || buffers.is_empty() {
        return;
    }

    if format == PcmSampleFormat::I16 {
        if is_non_interleaved {
            let active_bufs = &buffers[..buffers.len().min(channels)];
            let ch_count = active_bufs.len();
            if ch_count == 0 {
                return;
            }
            let frames = active_bufs
                .iter()
                .map(|b| b.as_chunks::<2>().0.len())
                .min()
                .unwrap_or(0);
            if frames == 0 {
                return;
            }
            out.reserve(frames);
            let ch_div = ch_count as i64;
            for frame_idx in 0..frames {
                let mut sum = 0_i64;
                for buf in active_bufs {
                    let chunks = buf.as_chunks::<2>().0;
                    sum += i64::from(i16::from_ne_bytes(chunks[frame_idx]));
                }
                out.push((sum / ch_div) as i16);
            }
        } else {
            let chunks = buffers[0].as_chunks::<2>().0;
            let frames = chunks.len() / channels;
            if frames == 0 {
                return;
            }
            out.reserve(frames);
            let ch_div = channels as i64;
            for frame in chunks.chunks_exact(channels) {
                let mut sum = 0_i64;
                for bytes in frame {
                    sum += i64::from(i16::from_ne_bytes(*bytes));
                }
                out.push((sum / ch_div) as i16);
            }
        }
        return;
    }

    let mut mono_f32 = Vec::new();
    decode_pcm_buffers_to_mono_f32(buffers, format, is_non_interleaved, channels, &mut mono_f32);
    out.reserve(mono_f32.len());
    out.extend(mono_f32.into_iter().map(f32_to_i16));
}

/// Stateful macOS screen-audio pipeline: downmixes arbitrary channels to mono, resamples to
/// `target_sample_rate` (48 kHz) with phase continuity across callbacks when the source rate
/// differs, and slices 10 ms `ScreenAudioPacket` frames.
pub struct MacOsAudioPipeline {
    target_sample_rate: u32,
    resampler: Option<(u32, StatefulMonoResampler)>,
    mono_f32_scratch: Vec<f32>,
    resampled_f32_scratch: Vec<f32>,
    mono_i16_scratch: Vec<i16>,
    accum: Vec<i16>,
}

impl MacOsAudioPipeline {
    #[must_use]
    pub fn new(target_sample_rate: u32) -> Self {
        Self {
            target_sample_rate,
            resampler: None,
            mono_f32_scratch: Vec::new(),
            resampled_f32_scratch: Vec::new(),
            mono_i16_scratch: Vec::new(),
            accum: Vec::with_capacity(FRAME_SAMPLES_10MS * 2),
        }
    }

    /// Clears resampler history and accumulated partial frames (e.g. on audio mode reconfiguration).
    pub fn reset(&mut self) {
        self.resampler = None;
        self.mono_f32_scratch.clear();
        self.resampled_f32_scratch.clear();
        self.mono_i16_scratch.clear();
        self.accum.clear();
    }

    /// Decodes `buffers` into mono `i16` at `self.target_sample_rate`.
    ///
    /// Invalid sample rates (`NaN`, non-positive, out of range) produce an empty output.
    pub fn decode_and_resample_to_mono_i16(
        &mut self,
        buffers: &[&[u8]],
        format: PcmSampleFormat,
        is_non_interleaved: bool,
        channels: usize,
        sample_rate_hz: f64,
        out: &mut Vec<i16>,
    ) {
        out.clear();
        let Some(src_rate) = sanitize_sample_rate(sample_rate_hz) else {
            return;
        };
        if self.target_sample_rate == 0 {
            return;
        }
        if src_rate == self.target_sample_rate {
            self.resampler = None;
            decode_pcm_buffers_to_mono_i16(buffers, format, is_non_interleaved, channels, out);
            return;
        }

        decode_pcm_buffers_to_mono_f32(
            buffers,
            format,
            is_non_interleaved,
            channels,
            &mut self.mono_f32_scratch,
        );
        if self.mono_f32_scratch.is_empty() {
            return;
        }

        let resampler = match self.resampler.as_mut() {
            Some((rate, r)) if *rate == src_rate => r,
            _ => {
                let inserted = self.resampler.insert((
                    src_rate,
                    StatefulMonoResampler::new(src_rate, self.target_sample_rate),
                ));
                &mut inserted.1
            }
        };

        self.resampled_f32_scratch.clear();
        resampler.process(&self.mono_f32_scratch, &mut self.resampled_f32_scratch);
        out.reserve(self.resampled_f32_scratch.len());
        out.extend(self.resampled_f32_scratch.iter().map(|&s| f32_to_i16(s)));
    }

    /// Decodes, resamples, appends to the 10 ms frame accumulator, and emits complete packets.
    pub fn push_pcm_and_drain_packets(
        &mut self,
        buffers: &[&[u8]],
        format: PcmSampleFormat,
        is_non_interleaved: bool,
        channels: usize,
        sample_rate_hz: f64,
        packets_out: &mut Vec<ScreenAudioPacket>,
    ) {
        let mut mono = std::mem::take(&mut self.mono_i16_scratch);
        self.decode_and_resample_to_mono_i16(
            buffers,
            format,
            is_non_interleaved,
            channels,
            sample_rate_hz,
            &mut mono,
        );
        if !mono.is_empty() {
            self.accum.extend_from_slice(&mono);
            while self.accum.len() >= FRAME_SAMPLES_10MS {
                let samples: Vec<i16> = self.accum.drain(..FRAME_SAMPLES_10MS).collect();
                packets_out.push(ScreenAudioPacket {
                    samples,
                    sample_rate: self.target_sample_rate,
                });
            }
        }
        self.mono_i16_scratch = mono;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN, K_AUDIO_FORMAT_FLAG_IS_FLOAT,
        K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, MAX_AUDIO_BUFFER_LIST_BYTES, MacOsAudioPipeline,
        PcmSampleFormat, classify_asbd_pcm_format, decode_pcm_buffers_to_mono_i16,
        sanitize_sample_rate, validate_audio_buffer_list_count, validate_audio_buffer_list_size,
    };
    use crate::audio::{FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE};

    fn pack_f32(samples: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for s in samples {
            bytes.extend_from_slice(&s.to_ne_bytes());
        }
        bytes
    }

    fn pack_i16(samples: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_ne_bytes());
        }
        bytes
    }

    fn pack_i32(samples: &[i32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for s in samples {
            bytes.extend_from_slice(&s.to_ne_bytes());
        }
        bytes
    }

    fn decode_i16(
        buffers: &[&[u8]],
        format: PcmSampleFormat,
        is_non_interleaved: bool,
        channels: usize,
    ) -> Vec<i16> {
        let mut out = Vec::new();
        decode_pcm_buffers_to_mono_i16(buffers, format, is_non_interleaved, channels, &mut out);
        out
    }

    /// Estimates dominant frequency via zero-crossing count on a mono `i16` sine wave.
    fn estimate_freq_hz(samples: &[i16], sample_rate: u32) -> f64 {
        let mut crossings = 0usize;
        for w in samples.windows(2) {
            if (w[0] <= 0 && w[1] > 0) || (w[0] >= 0 && w[1] < 0) {
                crossings += 1;
            }
        }
        (crossings as f64 / 2.0) * (f64::from(sample_rate) / samples.len() as f64)
    }

    #[test]
    fn decode_pcm_buffers_handles_all_four_layouts_and_edge_cases() {
        // 1. Planar f32 (stereo & mono), including NaN/Inf and +/-2.0 clamping.
        let l_f32 = pack_f32(&[0.5, 2.0, -2.0, f32::NAN, 1.0]);
        let r_f32 = pack_f32(&[0.5, 2.0, -2.0, 0.5, -1.0]);
        assert_eq!(
            decode_i16(&[&l_f32, &r_f32], PcmSampleFormat::F32, true, 2),
            vec![16_384, 32_767, -32_767, 0, 0]
        );
        let mono_f32 = pack_f32(&[0.0, 1.0, -1.0, 2.0, -2.0, f32::NAN, f32::INFINITY]);
        assert_eq!(
            decode_i16(&[&mono_f32], PcmSampleFormat::F32, true, 1),
            vec![0, 32_767, -32_767, 32_767, -32_767, 0, 0]
        );

        // 2. Interleaved f32 (stereo & mono).
        let inter_f32_stereo = pack_f32(&[1.0, -1.0, 2.0, 2.0, -2.0, -2.0, f32::NAN, 0.0]);
        assert_eq!(
            decode_i16(&[&inter_f32_stereo], PcmSampleFormat::F32, false, 2),
            vec![0, 32_767, -32_767, 0]
        );
        let inter_f32_mono = pack_f32(&[0.0, 1.0, -2.0]);
        assert_eq!(
            decode_i16(&[&inter_f32_mono], PcmSampleFormat::F32, false, 1),
            vec![0, 32_767, -32_767]
        );

        // 3. Planar i16 (stereo & mono), including `i16::MIN` without overflow.
        let l_i16 = pack_i16(&[i16::MIN, i16::MAX, 1_000, -1_000]);
        let r_i16 = pack_i16(&[i16::MIN, i16::MAX, 3_000, 1_000]);
        assert_eq!(
            decode_i16(&[&l_i16, &r_i16], PcmSampleFormat::I16, true, 2),
            vec![i16::MIN, i16::MAX, 2_000, 0]
        );
        let mono_i16 = pack_i16(&[i16::MIN, 0, i16::MAX]);
        assert_eq!(
            decode_i16(&[&mono_i16], PcmSampleFormat::I16, true, 1),
            vec![i16::MIN, 0, i16::MAX]
        );

        // 4. Interleaved i16 (stereo & mono), including `i16::MIN` without overflow.
        let inter_i16_stereo = pack_i16(&[i16::MIN, i16::MIN, i16::MAX, i16::MAX, 100, -100]);
        assert_eq!(
            decode_i16(&[&inter_i16_stereo], PcmSampleFormat::I16, false, 2),
            vec![i16::MIN, i16::MAX, 0]
        );
        assert_eq!(
            decode_i16(&[&mono_i16], PcmSampleFormat::I16, false, 1),
            vec![i16::MIN, 0, i16::MAX]
        );

        // Edge cases: empty buffers, odd/truncated byte slices, and zero channels.
        assert!(decode_i16(&[], PcmSampleFormat::F32, true, 2).is_empty());
        assert!(decode_i16(&[&[]], PcmSampleFormat::I16, false, 2).is_empty());
        assert!(decode_i16(&[&[1, 2, 3]], PcmSampleFormat::F32, false, 1).is_empty());
        assert!(decode_i16(&[&[1]], PcmSampleFormat::I16, false, 1).is_empty());
        let mut odd_i16_stereo = pack_i16(&[200, 400]);
        odd_i16_stereo.push(0xFF);
        assert_eq!(
            decode_i16(&[&odd_i16_stereo], PcmSampleFormat::I16, false, 2),
            vec![300]
        );
        assert!(decode_i16(&[&mono_i16], PcmSampleFormat::I16, false, 0).is_empty());
    }

    #[test]
    fn decode_pcm_buffers_mixes_more_than_two_planar_and_interleaved_channels() {
        // 6-channel (5.1) planar f32 where audio is present only on rear/surround channels 3..6.
        let z = pack_f32(&[0.0, 0.0]);
        let ch4 = pack_f32(&[0.6, -0.6]);
        let ch5 = pack_f32(&[0.6, -0.6]);
        let ch6 = pack_f32(&[0.0, 0.0]);
        let mono_6ch = decode_i16(
            &[&z, &z, &z, &ch4, &ch5, &ch6],
            PcmSampleFormat::F32,
            true,
            6,
        );
        // Average of (0, 0, 0, 0.6, 0.6, 0) = 0.2 -> round(0.2 * 32767) = 6553.
        assert_eq!(mono_6ch, vec![6_553, -6_553]);

        // 4-channel planar i16 including i16::MIN on all channels without overflow.
        let c0 = pack_i16(&[i16::MIN, 4_000]);
        let c1 = pack_i16(&[i16::MIN, 0]);
        let c2 = pack_i16(&[i16::MIN, 0]);
        let c3 = pack_i16(&[i16::MIN, 8_000]);
        assert_eq!(
            decode_i16(&[&c0, &c1, &c2, &c3], PcmSampleFormat::I16, true, 4),
            vec![i16::MIN, 3_000]
        );

        // 4-channel planar i32 (half-scale positive on ch 2 & ch 3).
        let i32_zero = pack_i32(&[0]);
        let i32_half = pack_i32(&[1 << 30]); // +0.5
        let mono_i32 = decode_i16(
            &[&i32_zero, &i32_zero, &i32_half, &i32_half],
            PcmSampleFormat::I32,
            true,
            4,
        );
        // Average = 0.25 -> round(0.25 * 32767) = 8192.
        assert_eq!(mono_i32, vec![8_192]);

        // 6-channel interleaved f32: audio only on channels 4 and 5 (indices 3 and 4).
        let inter_6ch = pack_f32(&[0.0, 0.0, 0.0, 0.6, 0.6, 0.0]);
        assert_eq!(
            decode_i16(&[&inter_6ch], PcmSampleFormat::F32, false, 6),
            vec![6_553]
        );

        // 4-channel interleaved i16: audio on all 4 channels.
        let inter_4ch_i16 = pack_i16(&[0, 0, 4_000, 8_000]);
        assert_eq!(
            decode_i16(&[&inter_4ch_i16], PcmSampleFormat::I16, false, 4),
            vec![3_000]
        );
    }

    #[test]
    fn pipeline_resamples_44100_24000_and_96000_to_48000_preserving_pitch_and_rate() {
        for (src_rate, chunk_frames) in [(44_100u32, 441usize), (24_000, 240), (96_000, 960)] {
            let mut pipeline = MacOsAudioPipeline::new(TARGET_SAMPLE_RATE);
            let freq_hz = 1_000.0_f64;
            let total_in_frames = (src_rate as usize) / 2; // 0.5 seconds
            let mut all_out = Vec::new();
            let mut out_chunk = Vec::new();

            let mut frame_cursor = 0usize;
            while frame_cursor < total_in_frames {
                let n = (total_in_frames - frame_cursor).min(chunk_frames);
                let mut l = Vec::with_capacity(n);
                let mut r = Vec::with_capacity(n);
                for i in 0..n {
                    let t = (frame_cursor + i) as f64 / f64::from(src_rate);
                    let sample = (2.0 * std::f64::consts::PI * freq_hz * t).sin() as f32 * 0.5;
                    l.push(sample);
                    r.push(sample);
                }
                let l_bytes = pack_f32(&l);
                let r_bytes = pack_f32(&r);
                pipeline.decode_and_resample_to_mono_i16(
                    &[&l_bytes, &r_bytes],
                    PcmSampleFormat::F32,
                    true,
                    2,
                    f64::from(src_rate),
                    &mut out_chunk,
                );
                all_out.extend_from_slice(&out_chunk);
                frame_cursor += n;
            }

            let expected_out = (TARGET_SAMPLE_RATE as usize) / 2; // 24_000 samples for 0.5 s
            assert!(
                all_out.len().abs_diff(expected_out) <= 16,
                "src_rate={src_rate}: expected ~{expected_out} samples, got {}",
                all_out.len()
            );

            // Skip initial 100-sample warmup transient and verify 1 kHz tone pitch at 48 kHz.
            let measured_hz = estimate_freq_hz(&all_out[100..], TARGET_SAMPLE_RATE);
            assert!(
                (measured_hz - freq_hz).abs() < 15.0,
                "src_rate={src_rate}: expected ~{freq_hz} Hz at 48 kHz, measured {measured_hz:.1} Hz"
            );
        }
    }

    #[test]
    fn pipeline_drains_10ms_packets_and_rejects_invalid_sample_rates() {
        let mut pipeline = MacOsAudioPipeline::new(TARGET_SAMPLE_RATE);
        let tone = pack_f32(&vec![0.25_f32; 441 * 4]); // 40 ms at 44.1 kHz
        let mut packets = Vec::new();
        pipeline.push_pcm_and_drain_packets(
            &[&tone],
            PcmSampleFormat::F32,
            true,
            1,
            44_100.0,
            &mut packets,
        );
        assert!(
            packets.len() >= 3,
            "expected >= 3 10ms packets, got {}",
            packets.len()
        );
        for pkt in &packets {
            assert_eq!(pkt.samples.len(), FRAME_SAMPLES_10MS);
            assert_eq!(pkt.sample_rate, TARGET_SAMPLE_RATE);
        }

        // `reset()` clears accumulated partial frames and resampler state; 48 kHz passes through.
        pipeline.reset();
        let exact_48k = pack_i16(&vec![1_234_i16; FRAME_SAMPLES_10MS]);
        packets.clear();
        pipeline.push_pcm_and_drain_packets(
            &[&exact_48k],
            PcmSampleFormat::I16,
            true,
            1,
            48_000.0,
            &mut packets,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].samples, vec![1_234_i16; FRAME_SAMPLES_10MS]);
        assert_eq!(packets[0].sample_rate, TARGET_SAMPLE_RATE);

        // Invalid sample rates produce zero output and do not panic.
        let mut out = vec![123_i16];
        for bad_rate in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -48_000.0,
            1_000.0,
            1_000_000.0,
        ] {
            assert_eq!(sanitize_sample_rate(bad_rate), None);
            pipeline.decode_and_resample_to_mono_i16(
                &[&tone],
                PcmSampleFormat::F32,
                true,
                1,
                bad_rate,
                &mut out,
            );
            assert!(
                out.is_empty(),
                "expected empty output for rate {bad_rate:?}"
            );
        }
    }

    #[test]
    fn classify_asbd_and_validate_audio_buffer_list_bounds() {
        assert_eq!(
            classify_asbd_pcm_format(K_AUDIO_FORMAT_FLAG_IS_FLOAT, 32),
            Some(PcmSampleFormat::F32)
        );
        assert_eq!(
            classify_asbd_pcm_format(K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 16),
            Some(PcmSampleFormat::I16)
        );
        assert_eq!(classify_asbd_pcm_format(0, 16), Some(PcmSampleFormat::I16));
        assert_eq!(
            classify_asbd_pcm_format(K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 32),
            Some(PcmSampleFormat::I32)
        );
        assert_eq!(
            classify_asbd_pcm_format(
                K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN,
                32
            ),
            None
        );
        assert_eq!(classify_asbd_pcm_format(0, 32), None);
        assert_eq!(classify_asbd_pcm_format(0, 24), None);

        // Typical 64-bit CoreAudio layout: offset=8, AudioBuffer size=16.
        assert_eq!(validate_audio_buffer_list_size(8 + 6 * 16, 8), Some(104));
        assert_eq!(validate_audio_buffer_list_size(4, 8), None);
        assert_eq!(
            validate_audio_buffer_list_size(MAX_AUDIO_BUFFER_LIST_BYTES + 1, 8),
            None
        );

        assert_eq!(validate_audio_buffer_list_count(6, 8, 16, 112), Some(6));
        assert_eq!(validate_audio_buffer_list_count(0, 8, 16, 112), None);
        assert_eq!(validate_audio_buffer_list_count(7, 8, 16, 112), None);
        assert_eq!(validate_audio_buffer_list_count(u32::MAX, 8, 16, 112), None);
    }
}
