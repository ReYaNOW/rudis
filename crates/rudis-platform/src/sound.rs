//! Short notification sounds and looped ringtone playback via `rodio`.
//!
//! No audio output stream is kept open at idle: each playback spawns a
//! short-lived worker thread that opens an [`rodio::OutputStream`], plays the
//! built-in synthesized WAV clip, and drops the stream immediately on finish or
//! cancellation. Headless sessions and environments without an audio output
//! device degrade cleanly to a no-op without panicking.

use rodio::{Decoder, OutputStream, Sink, Source};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

const SAMPLE_RATE: u32 = 24_000;
const RINGTONE_POLL_INTERVAL: Duration = Duration::from_millis(20);

struct ActiveRingtone {
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for ActiveRingtone {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Plays built-in notification chimes and looped call ringtones without holding
/// any audio stream open while idle.
pub struct SoundPlayer {
    headless: bool,
    ringtone: Mutex<Option<ActiveRingtone>>,
}

impl Default for SoundPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl SoundPlayer {
    /// Creates a sound player that respects `rudis_platform::is_headless()`.
    pub fn new() -> Self {
        Self {
            headless: false,
            ringtone: Mutex::new(None),
        }
    }

    /// Creates an explicitly headless sound player that never opens an audio
    /// device.
    pub fn headless() -> Self {
        Self {
            headless: true,
            ringtone: Mutex::new(None),
        }
    }

    /// Returns `true` when playback is suppressed because of headless mode.
    pub fn is_headless(&self) -> bool {
        self.headless || crate::is_headless()
    }

    fn play_oneshot_wav(&self, thread_name: &str, synthesize: fn() -> Vec<u8>) {
        if self.is_headless() {
            return;
        }
        let wav = synthesize();
        if let Ok(worker) = crate::spawn_named(thread_name, move || {
            play_wav_once(wav);
        }) {
            crate::reap_unit_thread(worker);
        }
    }

    /// Plays the built-in short message notification chime on a short-lived
    /// background thread. No-op in headless mode or when no audio device exists.
    pub fn play_message_sound(&self) {
        self.play_oneshot_wav("rudis-sound-notify", synthesize_message_wav);
    }

    /// Plays a soft descending two-tone click when muting the microphone.
    pub fn play_mute_sound(&self) {
        self.play_oneshot_wav("rudis-sound-mute", synthesize_mute_wav);
    }

    /// Plays a soft ascending two-tone click when unmuting the microphone.
    pub fn play_unmute_sound(&self) {
        self.play_oneshot_wav("rudis-sound-unmute", synthesize_unmute_wav);
    }

    /// Plays a deeper descending two-tone click when deafening audio.
    pub fn play_deafen_sound(&self) {
        self.play_oneshot_wav("rudis-sound-deafen", synthesize_deafen_wav);
    }

    /// Plays a deeper ascending two-tone click when undeafening audio.
    pub fn play_undeafen_sound(&self) {
        self.play_oneshot_wav("rudis-sound-undeafen", synthesize_undeafen_wav);
    }

    /// Plays a warm ascending chime when joining a call.
    pub fn play_call_join_sound(&self) {
        self.play_oneshot_wav("rudis-sound-call-join", synthesize_call_join_wav);
    }

    /// Plays a soft descending chime when leaving a call.
    pub fn play_call_leave_sound(&self) {
        self.play_oneshot_wav("rudis-sound-call-leave", synthesize_call_leave_wav);
    }

    fn lock_ringtone(&self) -> MutexGuard<'_, Option<ActiveRingtone>> {
        self.ringtone.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the looped incoming-call ringtone and returns its cancellation
    /// flag. Any previously running ringtone is stopped first.
    ///
    /// In headless mode no audio device is opened, while the returned
    /// cancellation flag is still tracked and flipped to `true` by
    /// [`Self::stop_ringtone`].
    pub fn start_ringtone(&self) -> Arc<AtomicBool> {
        let mut guard = self.lock_ringtone();
        drop(guard.take());

        let cancel = Arc::new(AtomicBool::new(false));
        let worker = if self.is_headless() {
            None
        } else {
            let wav = synthesize_ringtone_wav();
            let thread_cancel = Arc::clone(&cancel);
            crate::spawn_named("rudis-sound-ringtone", move || {
                play_wav_looped(wav, &thread_cancel);
            })
            .ok()
        };

        *guard = Some(ActiveRingtone {
            cancel: Arc::clone(&cancel),
            worker,
        });

        cancel
    }

    /// Stops any active ringtone, flips its cancellation flag to `true`, and
    /// waits for its short-lived worker thread to close the audio stream.
    pub fn stop_ringtone(&self) {
        let mut guard = self.lock_ringtone();
        drop(guard.take());
    }

    /// Returns `true` if a ringtone is currently active and not cancelled.
    pub fn is_ringtone_active(&self) -> bool {
        self.lock_ringtone()
            .as_ref()
            .is_some_and(|active| !active.cancel.load(Ordering::Acquire))
    }
}

impl Drop for SoundPlayer {
    fn drop(&mut self) {
        self.stop_ringtone();
    }
}

fn play_wav_once(wav: Vec<u8>) {
    let Ok((_stream, handle)) = OutputStream::try_default() else {
        return;
    };
    let Ok(sink) = Sink::try_new(&handle) else {
        return;
    };
    let Ok(source) = Decoder::new_wav(Cursor::new(wav)) else {
        return;
    };
    sink.append(source);
    sink.sleep_until_end();
    // Dropping `sink` and `_stream` here immediately releases the audio handle.
}

fn play_wav_looped(wav: Vec<u8>, cancel: &AtomicBool) {
    if cancel.load(Ordering::Acquire) {
        return;
    }
    let Ok((_stream, handle)) = OutputStream::try_default() else {
        return;
    };
    let Ok(sink) = Sink::try_new(&handle) else {
        return;
    };
    let Ok(source) = Decoder::new_wav(Cursor::new(wav)) else {
        return;
    };
    sink.append(source.repeat_infinite());
    while !cancel.load(Ordering::Acquire) {
        std::thread::sleep(RINGTONE_POLL_INTERVAL);
    }
    sink.stop();
    // Dropping `sink` and `_stream` here immediately releases the audio handle.
}

/// Synthesizes a short pleasant two-note notification chime as mono 16-bit WAV.
fn synthesize_message_wav() -> Vec<u8> {
    let total_samples = (SAMPLE_RATE as usize * 180) / 1000;
    let split = total_samples / 2;
    let mut samples = Vec::with_capacity(total_samples);

    for i in 0..total_samples {
        let freq = if i < split { 660.0_f32 } else { 880.0_f32 };
        let local_i = if i < split { i } else { i - split };
        let seg_len = if i < split {
            split
        } else {
            total_samples - split
        };
        let env = envelope(local_i, seg_len);
        let t = i as f32 / SAMPLE_RATE as f32;
        let value = (2.0 * std::f32::consts::PI * freq * t).sin() * env * 0.25;
        samples.push((value * i16::MAX as f32) as i16);
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

/// Synthesizes one 1.6 s ringtone cycle (two short dual-tone bursts + pause)
/// as mono 16-bit WAV suitable for infinite looping.
fn synthesize_ringtone_wav() -> Vec<u8> {
    let total_samples = (SAMPLE_RATE as usize * 1600) / 1000;
    let burst_len = (SAMPLE_RATE as usize * 280) / 1000;
    let second_start = (SAMPLE_RATE as usize * 400) / 1000;
    let second_end = second_start + burst_len;
    let mut samples = Vec::with_capacity(total_samples);

    for i in 0..total_samples {
        let active_offset = if i < burst_len {
            Some(i)
        } else if i >= second_start && i < second_end {
            Some(i - second_start)
        } else {
            None
        };

        let sample = if let Some(offset) = active_offset {
            let env = envelope(offset, burst_len);
            let t = i as f32 / SAMPLE_RATE as f32;
            let tone_a = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let tone_b = (2.0 * std::f32::consts::PI * 480.0 * t).sin();
            let value = 0.5 * (tone_a + tone_b) * env * 0.25;
            (value * i16::MAX as f32) as i16
        } else {
            0
        };
        samples.push(sample);
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

/// Synthesizes a soft descending two-tone click (~520 Hz -> ~370 Hz, ~110 ms).
fn synthesize_mute_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(520.0, 55), (370.0, 55)], 0.22)
}

/// Synthesizes a soft ascending two-tone click (~370 Hz -> ~560 Hz, ~110 ms).
fn synthesize_unmute_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(370.0, 55), (560.0, 55)], 0.22)
}

/// Synthesizes a deeper descending two-tone click (~420 Hz -> ~260 Hz, ~130 ms).
fn synthesize_deafen_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(420.0, 65), (260.0, 65)], 0.22)
}

/// Synthesizes a deeper ascending two-tone click (~260 Hz -> ~440 Hz, ~130 ms).
fn synthesize_undeafen_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(260.0, 65), (440.0, 65)], 0.22)
}

/// Synthesizes a warm ascending triad chime (523 -> 659 -> 784 Hz, ~220 ms).
fn synthesize_call_join_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(523.25, 70), (659.25, 70), (783.99, 80)], 0.22)
}

/// Synthesizes a soft descending chime (659 -> 440 Hz, ~200 ms).
fn synthesize_call_leave_wav() -> Vec<u8> {
    synthesize_tone_sequence(&[(659.25, 95), (440.0, 105)], 0.22)
}

fn synthesize_tone_sequence(notes: &[(f32, u32)], gain: f32) -> Vec<u8> {
    let total_samples: usize = notes
        .iter()
        .map(|&(_, ms)| (SAMPLE_RATE as usize * ms as usize) / 1000)
        .sum();
    let mut samples = Vec::with_capacity(total_samples);

    for &(freq, ms) in notes {
        let seg_len = (SAMPLE_RATE as usize * ms as usize) / 1000;
        for local_i in 0..seg_len {
            let env = smooth_envelope(local_i, seg_len);
            let t = local_i as f32 / SAMPLE_RATE as f32;
            let phase = 2.0 * std::f32::consts::PI * freq * t;
            let wave = 0.85 * phase.sin() + 0.15 * (2.0 * phase).sin();
            let value = (wave * env * gain).clamp(-1.0, 1.0);
            samples.push((value * i16::MAX as f32) as i16);
        }
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

fn smooth_envelope(index: usize, length: usize) -> f32 {
    if length <= 1 {
        return 0.0;
    }
    let attack = (length / 6).max(1);
    let release = (length / 3).max(1);
    if index < attack {
        let frac = index as f32 / attack as f32;
        0.5 * (1.0 - (std::f32::consts::PI * frac).cos())
    } else if index + release >= length {
        let rem = length.saturating_sub(1).saturating_sub(index);
        let frac = rem as f32 / release as f32;
        0.5 * (1.0 - (std::f32::consts::PI * frac).cos())
    } else {
        1.0
    }
}

fn envelope(index: usize, length: usize) -> f32 {
    if length == 0 {
        return 0.0;
    }
    let fade = (length / 8).max(1);
    if index < fade {
        index as f32 / fade as f32
    } else if index + fade >= length {
        length.saturating_sub(index) as f32 / fade as f32
    } else {
        1.0
    }
}

fn encode_pcm16_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36_u32.saturating_add(data_bytes);
    let byte_rate = sample_rate.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes()); // block align
    out.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesized_wavs_decode_cleanly_with_rodio() {
        let message = Decoder::new_wav(Cursor::new(synthesize_message_wav())).unwrap();
        assert_eq!(message.channels(), 1);
        assert_eq!(message.sample_rate(), SAMPLE_RATE);
        assert!(message.take(16).count() == 16);

        let ringtone = Decoder::new_wav(Cursor::new(synthesize_ringtone_wav())).unwrap();
        assert_eq!(ringtone.channels(), 1);
        assert_eq!(ringtone.sample_rate(), SAMPLE_RATE);
        assert!(ringtone.take(16).count() == 16);
    }

    #[test]
    fn active_ringtone_drop_cancels_and_joins_worker() {
        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let thread_cancel = Arc::clone(&cancel);
        let thread_finished = Arc::clone(&finished);
        let worker = std::thread::spawn(move || {
            while !thread_cancel.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            thread_finished.store(true, Ordering::Release);
        });

        let active = ActiveRingtone {
            cancel: Arc::clone(&cancel),
            worker: Some(worker),
        };
        drop(active);

        assert!(cancel.load(Ordering::Acquire));
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn concurrent_start_and_stop_ringtone_cancels_all_handles() {
        use std::sync::Barrier;

        let player = Arc::new(SoundPlayer::headless());
        let threads = 8;
        let iterations = 50;
        let barrier = Arc::new(Barrier::new(threads));

        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let player = Arc::clone(&player);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut cancels = Vec::with_capacity(iterations);
                barrier.wait();
                for i in 0..iterations {
                    cancels.push(player.start_ringtone());
                    if (tid + i) % 3 == 0 {
                        player.stop_ringtone();
                    }
                }
                cancels
            }));
        }

        let mut all_cancels = Vec::with_capacity(threads * iterations);
        for handle in handles {
            all_cancels.extend(handle.join().unwrap());
        }

        player.stop_ringtone();
        assert!(!player.is_ringtone_active());
        assert!(
            all_cancels
                .iter()
                .all(|cancel| cancel.load(Ordering::Acquire)),
            "all ringtone cancel flags must be set to true after stop_ringtone"
        );
    }

    #[test]
    fn ui_sound_wavs_have_valid_headers_samples_and_no_clipping() {
        let clips: [(&str, Vec<u8>); 6] = [
            ("mute", synthesize_mute_wav()),
            ("unmute", synthesize_unmute_wav()),
            ("deafen", synthesize_deafen_wav()),
            ("undeafen", synthesize_undeafen_wav()),
            ("call_join", synthesize_call_join_wav()),
            ("call_leave", synthesize_call_leave_wav()),
        ];

        for (name, wav) in clips {
            assert!(wav.len() > 44, "{name} WAV must contain header and samples");
            assert_eq!(&wav[0..4], b"RIFF", "{name} missing RIFF header");
            assert_eq!(&wav[8..12], b"WAVE", "{name} missing WAVE header");
            assert_eq!(&wav[12..16], b"fmt ", "{name} missing fmt chunk");
            assert_eq!(&wav[36..40], b"data", "{name} missing data chunk");

            let pcm = &wav[44..];
            assert!(
                !pcm.is_empty() && pcm.len().is_multiple_of(2),
                "{name} invalid PCM length"
            );

            let mut max_abs: i32 = 0;
            for pair in pcm.chunks_exact(2) {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                max_abs = max_abs.max(i32::from(sample).abs());
            }
            assert!(
                max_abs > 100,
                "{name} samples should be audible (non-silent)"
            );
            assert!(
                max_abs < i32::from(i16::MAX),
                "{name} samples must not clip (max_abs={max_abs})"
            );

            let decoded = Decoder::new_wav(Cursor::new(wav)).unwrap();
            assert_eq!(decoded.channels(), 1, "{name} should be mono");
            assert_eq!(
                decoded.sample_rate(),
                SAMPLE_RATE,
                "{name} sample rate mismatch"
            );
            assert!(
                decoded.take(16).count() == 16,
                "{name} should decode samples"
            );
        }
    }

    #[test]
    fn headless_player_ui_sounds_are_safe_noops() {
        let player = SoundPlayer::headless();
        assert!(player.is_headless());
        player.play_mute_sound();
        player.play_unmute_sound();
        player.play_deafen_sound();
        player.play_undeafen_sound();
        player.play_call_join_sound();
        player.play_call_leave_sound();
    }
}
