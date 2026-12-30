//! Short notification sounds and looped ringtone playback via `rodio`.
//!
//! No audio output stream is opened at startup or kept open while idle: the
//! first sound lazily spawns a single background worker that opens one 48 kHz
//! [`rodio::OutputStream`] and reuses it across rapid UI events (join, mute,
//! unmute, notifications), then closes the stream after [`STREAM_IDLE_TIMEOUT`]
//! of inactivity. Headless sessions and environments without an audio output
//! device degrade cleanly to a no-op without panicking.

use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use std::f32::consts::{PI, TAU};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const SAMPLE_RATE: u32 = 48_000;
const RINGTONE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const PLAYBACK_POLL_INTERVAL: Duration = Duration::from_millis(200);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_ONESHOTS: usize = 4;
const ONESHOT_STALL_TIMEOUT: Duration = Duration::from_secs(5);

enum AudioCommand {
    PlayOnce(Vec<u8>),
    StartRingtone {
        wav: Vec<u8>,
        cancel: Arc<AtomicBool>,
    },
    StopRingtone,
    Shutdown,
}

struct AudioWorker {
    tx: mpsc::Sender<AudioCommand>,
    handle: Option<JoinHandle<()>>,
}

impl AudioWorker {
    fn spawn(idle_timeout: Duration) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let handle = crate::spawn_named("rudis-sound-worker", move || {
            audio_worker_loop(rx, idle_timeout);
        })
        .ok()?;
        Some(Self {
            tx,
            handle: Some(handle),
        })
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

trait OneshotSink {
    fn is_empty(&self) -> bool;
    fn stop(&self);
}

impl OneshotSink for Sink {
    fn is_empty(&self) -> bool {
        self.empty()
    }

    fn stop(&self) {
        Sink::stop(self);
    }
}

fn prune_finished_oneshots<S: OneshotSink>(sinks: &mut Vec<(S, Instant)>) {
    sinks.retain(|(sink, _)| !sink.is_empty());
}

fn has_stalled_oneshot<S: OneshotSink>(sinks: &[(S, Instant)], now: Instant) -> bool {
    sinks
        .iter()
        .any(|(sink, deadline)| !sink.is_empty() && now >= *deadline)
}

fn stop_all_oneshots<S: OneshotSink>(sinks: &mut Vec<(S, Instant)>) {
    for (sink, _) in sinks.drain(..) {
        sink.stop();
    }
}

fn push_oneshot<S: OneshotSink>(
    sinks: &mut Vec<(S, Instant)>,
    sink: S,
    deadline: Instant,
    max_concurrent: usize,
) {
    prune_finished_oneshots(sinks);
    while sinks.len() >= max_concurrent && !sinks.is_empty() {
        let (oldest, _) = sinks.remove(0);
        oldest.stop();
    }
    if max_concurrent > 0 {
        sinks.push((sink, deadline));
    } else {
        sink.stop();
    }
}

struct CachedStream {
    _stream: OutputStream,
    handle: OutputStreamHandle,
    oneshot_sinks: Vec<(Sink, Instant)>,
}

impl CachedStream {
    fn open() -> Option<Self> {
        let (stream, handle) = OutputStream::try_default().ok()?;
        Some(Self {
            _stream: stream,
            handle,
            oneshot_sinks: Vec::with_capacity(MAX_CONCURRENT_ONESHOTS),
        })
    }

    fn stop_all_oneshots(&mut self) {
        stop_all_oneshots(&mut self.oneshot_sinks);
    }
}

struct WorkerRingtone {
    sink: Sink,
    cancel: Arc<AtomicBool>,
}

/// Plays built-in notification chimes and looped call ringtones using a lazily
/// initialized, idle-closing 48 kHz audio worker.
pub struct SoundPlayer {
    headless: bool,
    ringtone: Mutex<Option<Arc<AtomicBool>>>,
    worker: Mutex<Option<AudioWorker>>,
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
            worker: Mutex::new(None),
        }
    }

    /// Creates an explicitly headless sound player that never opens an audio
    /// device.
    pub fn headless() -> Self {
        Self {
            headless: true,
            ringtone: Mutex::new(None),
            worker: Mutex::new(None),
        }
    }

    /// Returns `true` when playback is suppressed because of headless mode.
    pub fn is_headless(&self) -> bool {
        self.headless || crate::is_headless()
    }

    fn lock_ringtone(&self) -> MutexGuard<'_, Option<Arc<AtomicBool>>> {
        self.ringtone.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_worker(&self) -> MutexGuard<'_, Option<AudioWorker>> {
        self.worker.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send_command_or_spawn(&self, cmd: AudioCommand) {
        let mut guard = self.lock_worker();
        let pending = match guard.as_ref() {
            Some(worker) => match worker.tx.send(cmd) {
                Ok(()) => return,
                Err(mpsc::SendError(cmd)) => cmd,
            },
            None => cmd,
        };
        if let Some(worker) = AudioWorker::spawn(STREAM_IDLE_TIMEOUT) {
            let _ = worker.tx.send(pending);
            *guard = Some(worker);
        } else {
            *guard = None;
        }
    }

    fn send_if_running(&self, cmd: AudioCommand) {
        let guard = self.lock_worker();
        if let Some(worker) = guard.as_ref() {
            let _ = worker.tx.send(cmd);
        }
    }

    fn play_oneshot_wav(&self, synthesize: fn() -> Vec<u8>) {
        if self.is_headless() {
            return;
        }
        let wav = synthesize();
        self.send_command_or_spawn(AudioCommand::PlayOnce(wav));
    }

    /// Plays the built-in two-tone message notification chime. No-op in
    /// headless mode or when no audio device exists.
    pub fn play_message_sound(&self) {
        self.play_oneshot_wav(synthesize_message_wav);
    }

    /// Plays a descending two-tone click when muting the microphone.
    pub fn play_mute_sound(&self) {
        self.play_oneshot_wav(synthesize_mute_wav);
    }

    /// Plays an ascending two-tone click when unmuting the microphone.
    pub fn play_unmute_sound(&self) {
        self.play_oneshot_wav(synthesize_unmute_wav);
    }

    /// Plays a deeper descending two-tone click when deafening audio.
    pub fn play_deafen_sound(&self) {
        self.play_oneshot_wav(synthesize_deafen_wav);
    }

    /// Plays a deeper ascending two-tone click when undeafening audio.
    pub fn play_undeafen_sound(&self) {
        self.play_oneshot_wav(synthesize_undeafen_wav);
    }

    /// Plays a warm ascending triad arpeggio when joining a call.
    pub fn play_call_join_sound(&self) {
        self.play_oneshot_wav(synthesize_call_join_wav);
    }

    /// Plays a calm descending chime when leaving a call.
    pub fn play_call_leave_sound(&self) {
        self.play_oneshot_wav(synthesize_call_leave_wav);
    }

    /// Starts the looped incoming-call ringtone and returns its cancellation
    /// flag. Any previously running ringtone is stopped first.
    ///
    /// In headless mode no audio device is opened, while the returned
    /// cancellation flag is still tracked and flipped to `true` by
    /// [`Self::stop_ringtone`].
    pub fn start_ringtone(&self) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self.lock_ringtone();
            if let Some(prev) = guard.take() {
                prev.store(true, Ordering::SeqCst);
            }
            *guard = Some(Arc::clone(&cancel));
        }

        if !self.is_headless() {
            let wav = synthesize_ringtone_wav();
            self.send_command_or_spawn(AudioCommand::StartRingtone {
                wav,
                cancel: Arc::clone(&cancel),
            });
        }

        cancel
    }

    /// Stops any active ringtone and flips its cancellation flag to `true`.
    pub fn stop_ringtone(&self) {
        let stopped = {
            let mut guard = self.lock_ringtone();
            guard.take()
        };
        if let Some(cancel) = stopped {
            cancel.store(true, Ordering::SeqCst);
            self.send_if_running(AudioCommand::StopRingtone);
        }
    }

    /// Returns `true` if a ringtone is currently active and not cancelled.
    pub fn is_ringtone_active(&self) -> bool {
        self.lock_ringtone()
            .as_ref()
            .is_some_and(|cancel| !cancel.load(Ordering::Acquire))
    }
}

impl Drop for SoundPlayer {
    fn drop(&mut self) {
        self.stop_ringtone();
        let mut guard = self.lock_worker();
        if let Some(mut worker) = guard.take() {
            worker.shutdown();
        }
    }
}

fn audio_worker_loop(rx: mpsc::Receiver<AudioCommand>, idle_timeout: Duration) {
    let mut cached: Option<CachedStream> = None;
    let mut ringtone: Option<WorkerRingtone> = None;
    let mut idle_since: Option<Instant> = None;

    loop {
        if ringtone
            .as_ref()
            .is_some_and(|active| active.cancel.load(Ordering::Acquire))
            && let Some(active) = ringtone.take()
        {
            active.sink.stop();
        }

        if let Some(stream) = cached.as_mut() {
            prune_finished_oneshots(&mut stream.oneshot_sinks);
            if has_stalled_oneshot(&stream.oneshot_sinks, Instant::now()) {
                if let Some(active) = ringtone.take() {
                    active.sink.stop();
                }
                stream.stop_all_oneshots();
                cached = None;
                idle_since = None;
            }
        }

        let recv_result = if ringtone.is_some() {
            idle_since = None;
            rx.recv_timeout(RINGTONE_POLL_INTERVAL)
        } else if let Some(ref stream) = cached {
            if !stream.oneshot_sinks.is_empty() {
                idle_since = None;
                rx.recv_timeout(PLAYBACK_POLL_INTERVAL)
            } else {
                let since = *idle_since.get_or_insert_with(Instant::now);
                let remaining = idle_timeout.saturating_sub(since.elapsed());
                if remaining.is_zero() {
                    cached = None;
                    idle_since = None;
                    continue;
                }
                rx.recv_timeout(remaining)
            }
        } else {
            idle_since = None;
            match rx.recv() {
                Ok(cmd) => Ok(cmd),
                Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
            }
        };

        match recv_result {
            Ok(AudioCommand::PlayOnce(wav)) => {
                idle_since = None;
                play_oneshot_on_cached(&mut cached, wav);
            }
            Ok(AudioCommand::StartRingtone { wav, cancel }) => {
                if cancel.load(Ordering::Acquire) {
                    continue;
                }
                idle_since = None;
                if let Some(prev) = ringtone.take() {
                    prev.sink.stop();
                }
                ringtone = start_ringtone_on_cached(&mut cached, wav, cancel);
            }
            Ok(AudioCommand::StopRingtone) => {
                if ringtone
                    .as_ref()
                    .is_some_and(|active| active.cancel.load(Ordering::Acquire))
                    && let Some(active) = ringtone.take()
                {
                    active.sink.stop();
                }
            }
            Ok(AudioCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(active) = ringtone.take() {
                    active.sink.stop();
                }
                if let Some(mut stream) = cached.take() {
                    stream.stop_all_oneshots();
                }
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn play_oneshot_on_cached(cached: &mut Option<CachedStream>, wav: Vec<u8>) {
    let Ok(source) = Decoder::new_wav(Cursor::new(wav)) else {
        return;
    };
    if cached.is_none() {
        *cached = CachedStream::open();
    }
    let sink = match cached
        .as_ref()
        .and_then(|stream| Sink::try_new(&stream.handle).ok())
    {
        Some(sink) => sink,
        None => {
            if let Some(mut old) = cached.take() {
                old.stop_all_oneshots();
            }
            *cached = CachedStream::open();
            let Some(stream) = cached.as_ref() else {
                return;
            };
            let Ok(sink) = Sink::try_new(&stream.handle) else {
                return;
            };
            sink
        }
    };
    sink.append(source);
    if let Some(stream) = cached.as_mut() {
        push_oneshot(
            &mut stream.oneshot_sinks,
            sink,
            Instant::now() + ONESHOT_STALL_TIMEOUT,
            MAX_CONCURRENT_ONESHOTS,
        );
    }
}

fn start_ringtone_on_cached(
    cached: &mut Option<CachedStream>,
    wav: Vec<u8>,
    cancel: Arc<AtomicBool>,
) -> Option<WorkerRingtone> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let source = Decoder::new_wav(Cursor::new(wav)).ok()?;
    if cached.is_none() {
        *cached = CachedStream::open();
    }
    let sink = match cached
        .as_ref()
        .and_then(|stream| Sink::try_new(&stream.handle).ok())
    {
        Some(sink) => sink,
        None => {
            if let Some(mut old) = cached.take() {
                old.stop_all_oneshots();
            }
            *cached = CachedStream::open();
            let stream = cached.as_ref()?;
            Sink::try_new(&stream.handle).ok()?
        }
    };
    sink.append(source.repeat_infinite());
    Some(WorkerRingtone { sink, cancel })
}

#[derive(Clone, Copy)]
struct Harmonics {
    h1: f32,
    h2: f32,
    h3: f32,
}

const HARMONICS_WARM: Harmonics = Harmonics {
    h1: 0.80,
    h2: 0.16,
    h3: 0.04,
};

const HARMONICS_BRIGHT: Harmonics = Harmonics {
    h1: 0.74,
    h2: 0.20,
    h3: 0.06,
};

const HARMONICS_DEEP: Harmonics = Harmonics {
    h1: 0.82,
    h2: 0.15,
    h3: 0.03,
};

const HARMONICS_VOCAL: Harmonics = Harmonics {
    h1: 0.72,
    h2: 0.22,
    h3: 0.06,
};

#[derive(Clone, Copy)]
struct ToneSegment {
    start_freq: f32,
    end_freq: f32,
    duration_ms: u32,
    attack_ms: u32,
    release_ms: u32,
    harmonics: Harmonics,
    gain: f32,
}

#[derive(Clone, Copy)]
struct LayeredNote {
    start_ms: u32,
    duration_ms: u32,
    freq: f32,
    attack_ms: u32,
    release_ms: u32,
    harmonics: Harmonics,
    gain: f32,
}

fn ms_to_samples(ms: u32) -> usize {
    (SAMPLE_RATE as usize * ms as usize) / 1000
}

fn shaped_envelope(index: usize, length: usize, attack_ms: u32, release_ms: u32) -> f32 {
    if length <= 1 || index >= length {
        return 0.0;
    }
    let attack = ms_to_samples(attack_ms).min(length / 2).max(1);
    let release = ms_to_samples(release_ms)
        .min(length.saturating_sub(attack))
        .max(1);
    if index < attack {
        let frac = index as f32 / attack as f32;
        0.5 * (1.0 - (PI * frac).cos())
    } else if index + release >= length {
        let rem = length.saturating_sub(1).saturating_sub(index);
        let frac = rem as f32 / release as f32;
        0.5 * (1.0 - (PI * frac).cos())
    } else {
        1.0
    }
}

fn sample_harmonics(phase: f32, harmonics: Harmonics, brightness_decay: f32) -> f32 {
    harmonics.h1 * phase.sin()
        + harmonics.h2 * brightness_decay * (2.0 * phase).sin()
        + harmonics.h3 * brightness_decay * brightness_decay * (3.0 * phase).sin()
}

fn render_tone_sequence(segments: &[ToneSegment], gap_ms: u32) -> Vec<u8> {
    let gap_samples = ms_to_samples(gap_ms);
    let total_samples: usize = segments
        .iter()
        .map(|seg| ms_to_samples(seg.duration_ms))
        .sum::<usize>()
        + gap_samples.saturating_mul(segments.len().saturating_sub(1));

    let mut samples = Vec::with_capacity(total_samples);

    for (seg_idx, seg) in segments.iter().enumerate() {
        if seg_idx > 0 && gap_samples > 0 {
            samples.resize(samples.len() + gap_samples, 0);
        }
        let seg_len = ms_to_samples(seg.duration_ms);
        let mut phase = 0.0_f32;
        for local_i in 0..seg_len {
            let progress = if seg_len > 1 {
                local_i as f32 / (seg_len - 1) as f32
            } else {
                0.0
            };
            // Smooth cosine interpolation for pitch contours.
            let glide = 0.5 * (1.0 - (PI * progress).cos());
            let freq = seg.start_freq + (seg.end_freq - seg.start_freq) * glide;
            let env = shaped_envelope(local_i, seg_len, seg.attack_ms, seg.release_ms);
            let brightness_decay = 1.0 - 0.35 * progress;
            let wave = sample_harmonics(phase, seg.harmonics, brightness_decay);
            let value = (wave * env * seg.gain).clamp(-1.0, 1.0);
            samples.push((value * i16::MAX as f32).round() as i16);
            phase += TAU * freq / SAMPLE_RATE as f32;
        }
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

fn render_layered_notes(total_ms: u32, notes: &[LayeredNote]) -> Vec<u8> {
    let total_samples = ms_to_samples(total_ms);
    let mut mix = vec![0.0_f32; total_samples];

    for note in notes {
        let start = ms_to_samples(note.start_ms);
        let len = ms_to_samples(note.duration_ms);
        let end = start.saturating_add(len).min(total_samples);
        let active_len = end.saturating_sub(start);
        let mut phase = 0.0_f32;

        for local_i in 0..active_len {
            let progress = if active_len > 1 {
                local_i as f32 / (active_len - 1) as f32
            } else {
                0.0
            };
            let env = shaped_envelope(local_i, active_len, note.attack_ms, note.release_ms);
            let brightness_decay = 1.0 - 0.40 * progress;
            let wave = sample_harmonics(phase, note.harmonics, brightness_decay);
            mix[start + local_i] += wave * env * note.gain;
            phase += TAU * note.freq / SAMPLE_RATE as f32;
        }
    }

    let samples: Vec<i16> = mix
        .into_iter()
        .map(|v| (v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16)
        .collect();

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

/// Synthesizes an expressive ICQ-inspired two-tone "uh-oh" notification chime
/// (~360 ms total with a 35 ms gap between syllables) as 48 kHz mono PCM16 WAV.
fn synthesize_message_wav() -> Vec<u8> {
    render_tone_sequence(
        &[
            ToneSegment {
                start_freq: 620.0,
                end_freq: 690.0,
                duration_ms: 135,
                attack_ms: 12,
                release_ms: 38,
                harmonics: HARMONICS_VOCAL,
                gain: 0.30,
            },
            ToneSegment {
                start_freq: 880.0,
                end_freq: 740.0,
                duration_ms: 190,
                attack_ms: 12,
                release_ms: 78,
                harmonics: HARMONICS_VOCAL,
                gain: 0.30,
            },
        ],
        35,
    )
}

/// Synthesizes one 1.6 s ringtone cycle (two smooth dual-tone bursts + pause)
/// as 48 kHz mono PCM16 WAV suitable for infinite looping.
fn synthesize_ringtone_wav() -> Vec<u8> {
    let total_samples = ms_to_samples(1600);
    let burst_len = ms_to_samples(280);
    let second_start = ms_to_samples(400);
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
            let env = shaped_envelope(offset, burst_len, 18, 28);
            let t = offset as f32 / SAMPLE_RATE as f32;
            let tone_a = (TAU * 440.0 * t).sin();
            let tone_b = (TAU * 480.0 * t).sin();
            let value = (0.5 * (tone_a + tone_b) * env * 0.26).clamp(-1.0, 1.0);
            (value * i16::MAX as f32).round() as i16
        } else {
            0
        };
        samples.push(sample);
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

/// Synthesizes a descending two-tone click (540 Hz -> 360 Hz, 200 ms).
fn synthesize_mute_wav() -> Vec<u8> {
    render_tone_sequence(
        &[
            ToneSegment {
                start_freq: 540.0,
                end_freq: 530.0,
                duration_ms: 85,
                attack_ms: 8,
                release_ms: 30,
                harmonics: HARMONICS_WARM,
                gain: 0.28,
            },
            ToneSegment {
                start_freq: 365.0,
                end_freq: 355.0,
                duration_ms: 105,
                attack_ms: 8,
                release_ms: 48,
                harmonics: HARMONICS_WARM,
                gain: 0.28,
            },
        ],
        10,
    )
}

/// Synthesizes an ascending two-tone click (380 Hz -> 580 Hz, 200 ms).
fn synthesize_unmute_wav() -> Vec<u8> {
    render_tone_sequence(
        &[
            ToneSegment {
                start_freq: 375.0,
                end_freq: 385.0,
                duration_ms: 85,
                attack_ms: 8,
                release_ms: 28,
                harmonics: HARMONICS_BRIGHT,
                gain: 0.28,
            },
            ToneSegment {
                start_freq: 575.0,
                end_freq: 585.0,
                duration_ms: 105,
                attack_ms: 8,
                release_ms: 48,
                harmonics: HARMONICS_BRIGHT,
                gain: 0.28,
            },
        ],
        10,
    )
}

/// Synthesizes a deeper descending two-tone click (440 Hz -> 250 Hz, 240 ms).
fn synthesize_deafen_wav() -> Vec<u8> {
    render_tone_sequence(
        &[
            ToneSegment {
                start_freq: 440.0,
                end_freq: 430.0,
                duration_ms: 100,
                attack_ms: 10,
                release_ms: 36,
                harmonics: HARMONICS_DEEP,
                gain: 0.30,
            },
            ToneSegment {
                start_freq: 255.0,
                end_freq: 245.0,
                duration_ms: 125,
                attack_ms: 10,
                release_ms: 58,
                harmonics: HARMONICS_DEEP,
                gain: 0.30,
            },
        ],
        15,
    )
}

/// Synthesizes a deeper ascending two-tone click (270 Hz -> 480 Hz, 240 ms).
fn synthesize_undeafen_wav() -> Vec<u8> {
    render_tone_sequence(
        &[
            ToneSegment {
                start_freq: 265.0,
                end_freq: 275.0,
                duration_ms: 100,
                attack_ms: 10,
                release_ms: 36,
                harmonics: HARMONICS_BRIGHT,
                gain: 0.30,
            },
            ToneSegment {
                start_freq: 475.0,
                end_freq: 485.0,
                duration_ms: 125,
                attack_ms: 10,
                release_ms: 58,
                harmonics: HARMONICS_BRIGHT,
                gain: 0.30,
            },
        ],
        15,
    )
}

/// Synthesizes a confident ascending 3-note arpeggio (C5 -> E5 -> G5, 360 ms).
fn synthesize_call_join_wav() -> Vec<u8> {
    render_layered_notes(
        360,
        &[
            LayeredNote {
                start_ms: 0,
                duration_ms: 170,
                freq: 523.25,
                attack_ms: 10,
                release_ms: 90,
                harmonics: HARMONICS_WARM,
                gain: 0.19,
            },
            LayeredNote {
                start_ms: 85,
                duration_ms: 185,
                freq: 659.25,
                attack_ms: 10,
                release_ms: 105,
                harmonics: HARMONICS_WARM,
                gain: 0.19,
            },
            LayeredNote {
                start_ms: 170,
                duration_ms: 190,
                freq: 783.99,
                attack_ms: 10,
                release_ms: 120,
                harmonics: HARMONICS_BRIGHT,
                gain: 0.21,
            },
        ],
    )
}

/// Synthesizes a calm descending 2-note chime (E5 -> C5, 320 ms).
fn synthesize_call_leave_wav() -> Vec<u8> {
    render_layered_notes(
        320,
        &[
            LayeredNote {
                start_ms: 0,
                duration_ms: 180,
                freq: 659.25,
                attack_ms: 12,
                release_ms: 100,
                harmonics: HARMONICS_WARM,
                gain: 0.22,
            },
            LayeredNote {
                start_ms: 115,
                duration_ms: 205,
                freq: 523.25,
                attack_ms: 12,
                release_ms: 130,
                harmonics: HARMONICS_WARM,
                gain: 0.23,
            },
        ],
    )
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

    fn wav_samples(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect()
    }

    fn wav_header_sample_rate(wav: &[u8]) -> u32 {
        u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]])
    }

    #[test]
    fn all_synthesized_wavs_are_48khz_with_expected_durations_headroom_and_soft_edges() {
        let clips: [(&str, Vec<u8>, u32, u32); 8] = [
            ("message", synthesize_message_wav(), 340, 380),
            ("mute", synthesize_mute_wav(), 190, 210),
            ("unmute", synthesize_unmute_wav(), 190, 210),
            ("deafen", synthesize_deafen_wav(), 230, 250),
            ("undeafen", synthesize_undeafen_wav(), 230, 250),
            ("call_join", synthesize_call_join_wav(), 340, 380),
            ("call_leave", synthesize_call_leave_wav(), 300, 340),
            ("ringtone", synthesize_ringtone_wav(), 1590, 1610),
        ];

        for (name, wav, min_ms, max_ms) in clips {
            assert!(wav.len() > 44, "{name} WAV must contain header and samples");
            assert_eq!(&wav[0..4], b"RIFF", "{name} missing RIFF header");
            assert_eq!(&wav[8..12], b"WAVE", "{name} missing WAVE header");
            assert_eq!(&wav[12..16], b"fmt ", "{name} missing fmt chunk");
            assert_eq!(&wav[36..40], b"data", "{name} missing data chunk");
            assert_eq!(
                wav_header_sample_rate(&wav),
                48_000,
                "{name} WAV header sample rate must be 48_000 Hz"
            );

            let pcm = &wav[44..];
            assert!(
                !pcm.is_empty() && pcm.len().is_multiple_of(2),
                "{name} invalid PCM length"
            );

            let samples = wav_samples(&wav);
            let duration_ms = (samples.len() as u64 * 1000) / u64::from(SAMPLE_RATE);
            assert!(
                duration_ms >= u64::from(min_ms) && duration_ms <= u64::from(max_ms),
                "{name} duration {duration_ms} ms out of expected range [{min_ms}, {max_ms}] ms"
            );

            let first = i32::from(samples[0]).abs();
            let last = i32::from(samples[samples.len() - 1]).abs();
            assert!(
                first <= 2 && last <= 2,
                "{name} must have click-free soft edges (first={first}, last={last})"
            );

            let max_abs = samples
                .iter()
                .map(|&s| i32::from(s).abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_abs >= 2_000,
                "{name} peak too quiet (max_abs={max_abs})"
            );
            assert!(
                max_abs <= 26_000,
                "{name} peak too close to clipping (max_abs={max_abs})"
            );

            let decoded = Decoder::new_wav(Cursor::new(wav)).unwrap();
            assert_eq!(decoded.channels(), 1, "{name} should be mono");
            assert_eq!(
                decoded.sample_rate(),
                48_000,
                "{name} decoded rate mismatch"
            );
            assert_eq!(decoded.take(16).count(), 16, "{name} should decode samples");
        }
    }

    #[test]
    fn audio_worker_shuts_down_cleanly_on_drop() {
        let worker = AudioWorker::spawn(Duration::from_millis(50)).unwrap();
        worker.tx.send(AudioCommand::StopRingtone).unwrap();
        drop(worker);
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
    fn headless_player_ui_sounds_are_safe_noops() {
        let player = SoundPlayer::headless();
        assert!(player.is_headless());
        player.play_message_sound();
        player.play_mute_sound();
        player.play_unmute_sound();
        player.play_deafen_sound();
        player.play_undeafen_sound();
        player.play_call_join_sound();
        player.play_call_leave_sound();
        assert!(
            player.lock_worker().is_none(),
            "headless player must not spawn an audio worker"
        );
    }

    #[derive(Clone)]
    struct FakeOneshotSink {
        id: usize,
        empty: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    impl FakeOneshotSink {
        fn active(id: usize) -> Self {
            Self {
                id,
                empty: Arc::new(AtomicBool::new(false)),
                stopped: Arc::new(AtomicBool::new(false)),
            }
        }

        fn mark_finished(&self) {
            self.empty.store(true, Ordering::SeqCst);
        }

        fn was_stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }
    }

    impl OneshotSink for FakeOneshotSink {
        fn is_empty(&self) -> bool {
            self.empty.load(Ordering::SeqCst)
        }

        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            self.empty.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn oneshot_push_prunes_finished_and_evicts_oldest_at_limit() {
        let mut sinks = Vec::new();
        let deadline = Instant::now() + ONESHOT_STALL_TIMEOUT;
        let created: Vec<FakeOneshotSink> = (0..6).map(FakeOneshotSink::active).collect();

        for sink in created.iter().take(MAX_CONCURRENT_ONESHOTS) {
            push_oneshot(&mut sinks, sink.clone(), deadline, MAX_CONCURRENT_ONESHOTS);
        }
        assert_eq!(sinks.len(), MAX_CONCURRENT_ONESHOTS);
        assert!(
            created
                .iter()
                .take(MAX_CONCURRENT_ONESHOTS)
                .all(|s| !s.was_stopped())
        );

        // Pushing beyond MAX_CONCURRENT_ONESHOTS stops and evicts the oldest active sinks.
        push_oneshot(
            &mut sinks,
            created[4].clone(),
            deadline,
            MAX_CONCURRENT_ONESHOTS,
        );
        push_oneshot(
            &mut sinks,
            created[5].clone(),
            deadline,
            MAX_CONCURRENT_ONESHOTS,
        );
        assert_eq!(sinks.len(), MAX_CONCURRENT_ONESHOTS);
        assert!(created[0].was_stopped());
        assert!(created[1].was_stopped());
        let active_ids: Vec<usize> = sinks.iter().map(|(s, _)| s.id).collect();
        assert_eq!(active_ids, vec![2, 3, 4, 5]);
        assert!(created[2..6].iter().all(|s| !s.was_stopped()));

        // Finished sinks are pruned without stopping active ones.
        created[3].mark_finished();
        let replacement = FakeOneshotSink::active(6);
        push_oneshot(
            &mut sinks,
            replacement.clone(),
            deadline,
            MAX_CONCURRENT_ONESHOTS,
        );
        assert_eq!(sinks.len(), MAX_CONCURRENT_ONESHOTS);
        assert!(!created[2].was_stopped());
        assert!(!created[3].was_stopped());
        let active_ids: Vec<usize> = sinks.iter().map(|(s, _)| s.id).collect();
        assert_eq!(active_ids, vec![2, 4, 5, 6]);
    }

    #[test]
    fn oneshot_stall_detection_flags_overdue_active_and_stops_all() {
        let base = Instant::now();
        let deadline = base + ONESHOT_STALL_TIMEOUT;
        let first = FakeOneshotSink::active(0);
        let second = FakeOneshotSink::active(1);
        let mut sinks = vec![
            (first.clone(), deadline),
            (second.clone(), deadline + Duration::from_secs(1)),
        ];

        assert!(!has_stalled_oneshot(&sinks, base));
        assert!(!has_stalled_oneshot(
            &sinks,
            deadline - Duration::from_millis(1)
        ));
        assert!(has_stalled_oneshot(&sinks, deadline));

        // If the overdue sink actually finished, it is not treated as stalled.
        first.mark_finished();
        assert!(!has_stalled_oneshot(&sinks, deadline));
        prune_finished_oneshots(&mut sinks);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].0.id, 1);

        // Once the remaining sink passes its deadline, stall recovery stops all sinks.
        assert!(has_stalled_oneshot(
            &sinks,
            deadline + Duration::from_secs(1)
        ));
        stop_all_oneshots(&mut sinks);
        assert!(sinks.is_empty());
        assert!(second.was_stopped());
    }
}
