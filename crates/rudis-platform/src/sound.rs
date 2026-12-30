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

    /// Plays the built-in short message notification chime on a short-lived
    /// background thread. No-op in headless mode or when no audio device exists.
    pub fn play_message_sound(&self) {
        if self.is_headless() {
            return;
        }
        let wav = synthesize_message_wav();
        if let Ok(worker) = crate::spawn_named("rudis-sound-notify", move || {
            play_wav_once(wav);
        }) {
            crate::reap_unit_thread(worker);
        }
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
}
