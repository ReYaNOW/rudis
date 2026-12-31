//! Non-blocking audio capture/playout thread spawning and generation-tracked switching
//! for `rudis-media-worker`.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::id::TrackSid;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use rudis_core::traits::DeviceId;
use rudis_rtc::audio::{
    AudioInputStream, AudioIoMetrics, AudioOutputStream, CROSSFADE_FRAMES_48K, FRAME_SAMPLES_10MS,
    TARGET_SAMPLE_RATE, apply_ramped_gain_i16, compute_rms_and_db, fill_synthetic_tone_pcm,
    mix_streams_48k, push_bounded_soft_drop,
};
use rudis_rtc::ipc::{SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, WorkerEvent};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    ActiveCall, MAX_CAPTURE_PENDING_SAMPLES, MAX_MIXER_BUFFER_SAMPLES, MIC_LEVEL_EMIT_INTERVAL,
    STREAM_READY_TIMEOUT, SYNTHETIC_TONE_AMPLITUDE, SYNTHETIC_TONE_FREQ_HZ, SharedAudioState,
    TARGET_CAPTURE_PENDING_SAMPLES, TARGET_MIXER_BUFFER_SAMPLES, emit_event,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioSwitchKind {
    Input,
    Output,
}

#[derive(Default)]
pub(super) struct AudioSwitchTracker {
    generation: u64,
    pending_stop: Option<Arc<AtomicBool>>,
    pending_device: Option<Option<DeviceId>>,
}

impl AudioSwitchTracker {
    pub(super) fn start(
        &mut self,
        device_id: Option<DeviceId>,
    ) -> (u64, Arc<AtomicBool>, Arc<AtomicBool>) {
        let _ = self.cancel_pending();
        self.generation = self.generation.wrapping_add(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let activate_flag = Arc::new(AtomicBool::new(false));
        self.pending_stop = Some(Arc::clone(&stop_flag));
        self.pending_device = Some(device_id);
        (self.generation, stop_flag, activate_flag)
    }

    pub(super) fn cancel_pending(&mut self) -> Option<Option<DeviceId>> {
        self.generation = self.generation.wrapping_add(1);
        if let Some(prev) = self.pending_stop.take() {
            prev.store(true, Ordering::Release);
        }
        self.pending_device.take()
    }

    pub(super) fn accept(&mut self, generation: u64, stop_flag: &AtomicBool) -> bool {
        if generation != self.generation {
            stop_flag.store(true, Ordering::Release);
            return false;
        }
        self.pending_stop = None;
        self.pending_device = None;
        true
    }
}

pub(super) struct AudioSwitchOutcome {
    pub kind: AudioSwitchKind,
    pub generation: u64,
    pub device_id: Option<DeviceId>,
    pub stop_flag: Arc<AtomicBool>,
    pub activate_flag: Arc<AtomicBool>,
    pub result: Result<JoinHandle<()>, String>,
}

pub(super) fn discard_audio_switch_outcome(outcome: AudioSwitchOutcome) {
    outcome.stop_flag.store(true, Ordering::Release);
    if let Ok(handle) = outcome.result {
        tokio::task::spawn_blocking(move || {
            let _ = handle.join();
        });
    }
}

fn wait_for_activation(
    activate_flag: &AtomicBool,
    stop_flag: &AtomicBool,
    mut on_wait: impl FnMut(),
) -> bool {
    while !activate_flag.load(Ordering::Acquire) {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        on_wait();
        thread::sleep(Duration::from_millis(2));
    }
    !stop_flag.load(Ordering::Acquire)
}

struct CaptureLoopState {
    last_level_emit: Option<Instant>,
    last_emitted_zero: bool,
    peak_rms: f32,
    current_input_gain: f32,
}

fn process_and_publish_capture_frame(
    frame_10ms: &mut [i16],
    audio_state: &Arc<Mutex<SharedAudioState>>,
    audio_metrics: &AudioIoMetrics,
    audio_source: &NativeAudioSource,
    rt_handle: &tokio::runtime::Handle,
    loop_state: &mut CaptureLoopState,
) {
    let t0 = Instant::now();
    let (transmitting, rms) = if let Ok(mut state) = audio_state.lock() {
        #[cfg(test)]
        {
            state.capture_frames_published = state.capture_frames_published.saturating_add(1);
        }
        let _ = state
            .apm
            .process_stream(frame_10ms, TARGET_SAMPLE_RATE as i32, 1);
        let target_gain = state.input_gain;
        apply_ramped_gain_i16(frame_10ms, &mut loop_state.current_input_gain, target_gain);
        let gate = state.voice_gate.evaluate(frame_10ms, t0);
        let tx = !state.mic_muted && !state.deafened && gate.transmitting;
        (tx, gate.rms)
    } else {
        (false, 0.0)
    };
    AudioIoMetrics::store_opt_ms(
        &audio_metrics.audio_capture_ms_bits,
        t0.elapsed().as_secs_f32() * 1000.0,
    );

    loop_state.peak_rms = loop_state.peak_rms.max(rms);
    let due = loop_state
        .last_level_emit
        .is_none_or(|prev| t0.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
    if due {
        let is_zero = loop_state.peak_rms <= 0.0;
        if !is_zero || !loop_state.last_emitted_zero {
            emit_event(&WorkerEvent::LocalMicLevel {
                level: loop_state.peak_rms,
            });
            loop_state.last_emitted_zero = is_zero;
        }
        loop_state.last_level_emit = Some(t0);
        loop_state.peak_rms = 0.0;
    }
    if !transmitting {
        frame_10ms.fill(0);
    }
    let audio_frame = AudioFrame {
        data: Cow::Borrowed(frame_10ms),
        sample_rate: TARGET_SAMPLE_RATE,
        num_channels: 1,
        samples_per_channel: FRAME_SAMPLES_10MS as u32,
    };
    let t_enc = Instant::now();
    let _ = rt_handle.block_on(audio_source.capture_frame(&audio_frame));
    AudioIoMetrics::store_opt_ms(
        &audio_metrics.audio_encode_ms_bits,
        t_enc.elapsed().as_secs_f32() * 1000.0,
    );
}

pub(super) fn spawn_audio_capture_thread(
    device_id: Option<DeviceId>,
    audio_source: NativeAudioSource,
    audio_state: Arc<Mutex<SharedAudioState>>,
    audio_metrics: Arc<AudioIoMetrics>,
    stop_flag: Arc<AtomicBool>,
    activate_flag: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Result<JoinHandle<()>, String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let handle = thread::Builder::new()
        .name("rudis-worker-audio-in".to_string())
        .spawn(move || {
            let mut frame_10ms = vec![0_i16; FRAME_SAMPLES_10MS];
            let initial_gain = audio_state.lock().map(|s| s.input_gain).unwrap_or(1.0);
            let mut loop_state = CaptureLoopState {
                last_level_emit: None,
                last_emitted_zero: false,
                peak_rms: 0.0,
                current_input_gain: initial_gain,
            };

            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_INPUT_ID) {
                let _ = ready_tx.send(Ok(()));
                if !wait_for_activation(&activate_flag, &stop_for_thread, || {}) {
                    return;
                }
                let mut phase = 0.0_f64;
                let mut next_tick = Instant::now();
                while !stop_for_thread.load(Ordering::Acquire) {
                    fill_synthetic_tone_pcm(
                        &mut phase,
                        SYNTHETIC_TONE_FREQ_HZ,
                        TARGET_SAMPLE_RATE,
                        SYNTHETIC_TONE_AMPLITUDE,
                        &mut frame_10ms,
                    );
                    AudioIoMetrics::store_opt_ms(&audio_metrics.capture_queue_ms_bits, 0.0);
                    process_and_publish_capture_frame(
                        &mut frame_10ms,
                        &audio_state,
                        &audio_metrics,
                        &audio_source,
                        &rt_handle,
                        &mut loop_state,
                    );
                    next_tick += Duration::from_millis(10);
                    let now = Instant::now();
                    if let Some(rem) = next_tick.checked_duration_since(now) {
                        thread::sleep(rem);
                    } else if now.saturating_duration_since(next_tick) > Duration::from_millis(50) {
                        next_tick = now;
                    }
                }
                return;
            }

            let pending = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(
                MAX_CAPTURE_PENDING_SAMPLES,
            )));
            let stream = match AudioInputStream::open(
                device_id.as_deref(),
                Arc::clone(&pending),
                TARGET_CAPTURE_PENDING_SAMPLES,
                MAX_CAPTURE_PENDING_SAMPLES,
                Some(Arc::clone(&audio_metrics)),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            if !wait_for_activation(&activate_flag, &stop_for_thread, || {
                if let Ok(mut q) = pending.lock() {
                    q.clear();
                }
            }) {
                drop(stream);
                return;
            }
            if let Ok(mut q) = pending.lock() {
                q.clear();
            }

            while !stop_for_thread.load(Ordering::Acquire) {
                let ready = if let Ok(mut q) = pending.lock() {
                    let q_ms = (q.len() as f32 * 1000.0) / TARGET_SAMPLE_RATE as f32;
                    AudioIoMetrics::store_opt_ms(&audio_metrics.capture_queue_ms_bits, q_ms);
                    if q.len() >= FRAME_SAMPLES_10MS {
                        for slot in &mut frame_10ms {
                            *slot = q.pop_front().unwrap_or(0);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if !ready {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                process_and_publish_capture_frame(
                    &mut frame_10ms,
                    &audio_state,
                    &audio_metrics,
                    &audio_source,
                    &rt_handle,
                    &mut loop_state,
                );
            }
            drop(stream);
        })
        .map_err(|err| format!("failed to spawn audio capture thread: {err}"))?;

    match ready_rx.recv_timeout(STREAM_READY_TIMEOUT) {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(err)) => {
            stop_flag.store(true, Ordering::Release);
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            Err("timed out waiting for audio capture stream READY".to_string())
        }
    }
}

pub(super) fn mix_playout_frame_10ms(
    audio_state: &Arc<Mutex<SharedAudioState>>,
    peer_chunks: &mut Vec<(Vec<i16>, f32)>,
    mixed_10ms: &mut Vec<i16>,
    current_master_gain: &mut f32,
) -> bool {
    peer_chunks.clear();
    let (deafened, target_master_gain) = if let Ok(mut guard) = audio_state.lock() {
        let state = &mut *guard;
        let deaf = state.deafened;
        let master = state.master_output_volume;
        let voice_volumes = &state.peer_volumes;
        let screen_volumes = &state.screen_volumes;

        for ((peer_id, _sid), queue) in state.voice_queues.iter_mut() {
            if queue.is_empty() {
                continue;
            }
            let mut chunk = Vec::with_capacity(FRAME_SAMPLES_10MS);
            for _ in 0..FRAME_SAMPLES_10MS {
                if let Some(s) = queue.pop_front() {
                    chunk.push(s);
                } else {
                    break;
                }
            }
            let gain = voice_volumes.get(peer_id).copied().unwrap_or(1.0);
            peer_chunks.push((chunk, gain));
        }

        for ((peer_id, _sid), queue) in state.screen_audio_queues.iter_mut() {
            if queue.is_empty() {
                continue;
            }
            let mut chunk = Vec::with_capacity(FRAME_SAMPLES_10MS);
            for _ in 0..FRAME_SAMPLES_10MS {
                if let Some(s) = queue.pop_front() {
                    chunk.push(s);
                } else {
                    break;
                }
            }
            let gain = screen_volumes.get(peer_id).copied().unwrap_or(1.0);
            peer_chunks.push((chunk, gain));
        }

        (deaf, master)
    } else {
        (true, *current_master_gain)
    };

    if peer_chunks.is_empty() {
        return false;
    }

    let refs: Vec<(&[i16], f32)> = peer_chunks
        .iter()
        .map(|(buf, g)| (buf.as_slice(), *g))
        .collect();
    mix_streams_48k(&refs, mixed_10ms);
    if mixed_10ms.len() < FRAME_SAMPLES_10MS {
        mixed_10ms.resize(FRAME_SAMPLES_10MS, 0);
    }

    if deafened {
        mixed_10ms.fill(0);
        *current_master_gain = target_master_gain;
    } else {
        apply_ramped_gain_i16(mixed_10ms, current_master_gain, target_master_gain);
        if let Ok(mut state) = audio_state.lock() {
            let _ = state
                .apm
                .process_reverse_stream(mixed_10ms, TARGET_SAMPLE_RATE as i32, 1);
        }
    }

    #[cfg(test)]
    if let Ok(mut state) = audio_state.lock() {
        state.last_mixed_playout_frame = Some(mixed_10ms.clone());
    }

    true
}

pub(super) fn spawn_audio_playout_thread(
    device_id: Option<DeviceId>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    audio_metrics: Arc<AudioIoMetrics>,
    stop_flag: Arc<AtomicBool>,
    activate_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let handle = thread::Builder::new()
        .name("rudis-worker-audio-out".to_string())
        .spawn(move || {
            let mut peer_chunks: Vec<(Vec<i16>, f32)> = Vec::new();
            let mut mixed_10ms = Vec::with_capacity(FRAME_SAMPLES_10MS);
            let mut current_master_gain = audio_state
                .lock()
                .map(|s| s.master_output_volume)
                .unwrap_or(1.0);

            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_OUTPUT_ID) {
                let _ = ready_tx.send(Ok(()));
                if !wait_for_activation(&activate_flag, &stop_for_thread, || {}) {
                    return;
                }
                while !stop_for_thread.load(Ordering::Acquire) {
                    let _ = mix_playout_frame_10ms(
                        &audio_state,
                        &mut peer_chunks,
                        &mut mixed_10ms,
                        &mut current_master_gain,
                    );
                    AudioIoMetrics::store_opt_ms(&audio_metrics.playout_queue_ms_bits, 0.0);
                    thread::sleep(Duration::from_millis(10));
                }
                return;
            }

            let mut stream = match AudioOutputStream::open(
                device_id.as_deref(),
                Some(Arc::clone(&audio_metrics)),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            if !wait_for_activation(&activate_flag, &stop_for_thread, || {}) {
                drop(stream);
                return;
            }

            while !stop_for_thread.load(Ordering::Acquire) {
                if stream.is_queue_full() {
                    thread::sleep(Duration::from_millis(3));
                    continue;
                }

                if !mix_playout_frame_10ms(
                    &audio_state,
                    &mut peer_chunks,
                    &mut mixed_10ms,
                    &mut current_master_gain,
                ) {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                stream.push_48k_mono(&mixed_10ms);
            }
            drop(stream);
        })
        .map_err(|err| format!("failed to spawn audio playout thread: {err}"))?;

    match ready_rx.recv_timeout(STREAM_READY_TIMEOUT) {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(err)) => {
            stop_flag.store(true, Ordering::Release);
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            Err("timed out waiting for audio playout stream READY".to_string())
        }
    }
}

pub(super) async fn open_initial_playout_thread(
    audio_out: Option<DeviceId>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    audio_metrics: Arc<AudioIoMetrics>,
) -> (Arc<AtomicBool>, Option<JoinHandle<()>>) {
    let playout_stop_flag = Arc::new(AtomicBool::new(false));
    let playout_stop_for_open = Arc::clone(&playout_stop_flag);
    let playout_thread = match tokio::task::spawn_blocking(move || {
        spawn_audio_playout_thread(
            audio_out,
            audio_state,
            audio_metrics,
            playout_stop_for_open,
            Arc::new(AtomicBool::new(true)),
        )
    })
    .await
    {
        Ok(Ok(handle)) => Some(handle),
        Ok(Err(err)) => {
            tracing::warn!("initial audio playout stream unavailable: {err}");
            None
        }
        Err(err) => {
            tracing::warn!("initial audio playout task panicked: {err}");
            None
        }
    };
    (playout_stop_flag, playout_thread)
}

pub(super) async fn pump_remote_audio_stream(
    peer_id: Uuid,
    track_sid: TrackSid,
    mut stream: NativeAudioStream,
    audio_state: Arc<Mutex<SharedAudioState>>,
    audio_metrics: Arc<AudioIoMetrics>,
    is_screen_audio: bool,
    cancelled: Arc<AtomicBool>,
) {
    let mut last_level_emit: Option<Instant> = None;
    let mut peak_rms = 0.0_f32;
    let mut last_emitted_active = false;
    let queue_key = (peer_id, track_sid);

    while let Some(frame) = stream.next().await {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let samples = frame.data.as_ref();
        if !is_screen_audio {
            let (rms, _) = compute_rms_and_db(samples);
            peak_rms = peak_rms.max(rms);
            let now = Instant::now();
            let onset = !last_emitted_active && rms >= 0.05;
            let interval_due = last_level_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
            if onset || interval_due {
                emit_event(&WorkerEvent::RemoteAudioLevel {
                    user_id: peer_id,
                    level: peak_rms,
                });
                last_level_emit = Some(now);
                last_emitted_active = onset || peak_rms >= 0.01;
                peak_rms = 0.0;
            }
        }
        if let Ok(mut state) = audio_state.lock() {
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            let queue = if is_screen_audio {
                state
                    .screen_audio_queues
                    .entry(queue_key.clone())
                    .or_default()
            } else {
                state.voice_queues.entry(queue_key.clone()).or_default()
            };
            let res = push_bounded_soft_drop(
                queue,
                samples,
                1,
                TARGET_MIXER_BUFFER_SAMPLES,
                MAX_MIXER_BUFFER_SAMPLES,
                CROSSFADE_FRAMES_48K,
            );
            if res.overflowed {
                audio_metrics
                    .mixer_overflow_events
                    .fetch_add(1, Ordering::Relaxed);
                audio_metrics
                    .mixer_dropped_samples
                    .fetch_add(res.dropped_samples as u64, Ordering::Relaxed);
            }
        }
    }
    if !is_screen_audio && !cancelled.load(Ordering::Acquire) {
        emit_event(&WorkerEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.0,
        });
    }
}

impl ActiveCall {
    pub(super) fn begin_audio_capture_switch(
        &mut self,
        device_id: Option<DeviceId>,
        switch_tx: mpsc::UnboundedSender<AudioSwitchOutcome>,
    ) {
        if self.disconnected {
            let _ = self.capture_switch.cancel_pending();
            self.audio_in = device_id.clone();
            emit_event(&WorkerEvent::AudioInputSwitched { device_id });
            return;
        }
        let Some(audio_source) = self.audio_source.clone() else {
            let _ = self.capture_switch.cancel_pending();
            self.audio_in = device_id.clone();
            emit_event(&WorkerEvent::AudioInputSwitched { device_id });
            return;
        };
        let (generation, stop_flag, activate_flag) = self.capture_switch.start(device_id.clone());
        let stop_for_task = Arc::clone(&stop_flag);
        let activate_for_task = Arc::clone(&activate_flag);
        let audio_state = Arc::clone(&self.audio_state);
        let audio_metrics = Arc::clone(&self.audio_metrics);
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_capture_thread(
                    device_id.clone(),
                    audio_source,
                    audio_state,
                    audio_metrics,
                    Arc::clone(&stop_for_task),
                    Arc::clone(&activate_for_task),
                    rt_handle,
                )
            };
            let _ = switch_tx.send(AudioSwitchOutcome {
                kind: AudioSwitchKind::Input,
                generation,
                device_id,
                stop_flag: stop_for_task,
                activate_flag: activate_for_task,
                result,
            });
        });
    }

    pub(super) fn begin_audio_playout_switch(
        &mut self,
        device_id: Option<DeviceId>,
        switch_tx: mpsc::UnboundedSender<AudioSwitchOutcome>,
    ) {
        if self.disconnected {
            let _ = self.playout_switch.cancel_pending();
            self.audio_out = device_id.clone();
            emit_event(&WorkerEvent::AudioOutputSwitched { device_id });
            return;
        }
        let (generation, stop_flag, activate_flag) = self.playout_switch.start(device_id.clone());
        let stop_for_task = Arc::clone(&stop_flag);
        let activate_for_task = Arc::clone(&activate_flag);
        let audio_state = Arc::clone(&self.audio_state);
        let audio_metrics = Arc::clone(&self.audio_metrics);
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_playout_thread(
                    device_id.clone(),
                    audio_state,
                    audio_metrics,
                    Arc::clone(&stop_for_task),
                    Arc::clone(&activate_for_task),
                )
            };
            let _ = switch_tx.send(AudioSwitchOutcome {
                kind: AudioSwitchKind::Output,
                generation,
                device_id,
                stop_flag: stop_for_task,
                activate_flag: activate_for_task,
                result,
            });
        });
    }

    pub(super) async fn complete_audio_switch(&mut self, outcome: AudioSwitchOutcome) {
        match outcome.kind {
            AudioSwitchKind::Input => {
                if self.disconnected
                    || self.audio_source.is_none()
                    || !self
                        .capture_switch
                        .accept(outcome.generation, &outcome.stop_flag)
                {
                    discard_audio_switch_outcome(outcome);
                    return;
                }
                match outcome.result {
                    Ok(new_thread) => {
                        self.capture_stop_flag.store(true, Ordering::Release);
                        if let Some(old_handle) = self.capture_thread.take() {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = old_handle.join();
                            })
                            .await;
                        }
                        outcome.activate_flag.store(true, Ordering::Release);
                        self.audio_in = outcome.device_id.clone();
                        self.capture_stop_flag = outcome.stop_flag;
                        self.capture_thread = Some(new_thread);
                        emit_event(&WorkerEvent::AudioInputSwitched {
                            device_id: outcome.device_id,
                        });
                    }
                    Err(msg) => {
                        emit_event(&WorkerEvent::Error {
                            message: format!("failed to switch audio input: {msg}"),
                        });
                    }
                }
            }
            AudioSwitchKind::Output => {
                if self.disconnected
                    || !self
                        .playout_switch
                        .accept(outcome.generation, &outcome.stop_flag)
                {
                    discard_audio_switch_outcome(outcome);
                    return;
                }
                match outcome.result {
                    Ok(new_thread) => {
                        self.playout_stop_flag.store(true, Ordering::Release);
                        if let Some(old_handle) = self.playout_thread.take() {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = old_handle.join();
                            })
                            .await;
                        }
                        outcome.activate_flag.store(true, Ordering::Release);
                        self.audio_out = outcome.device_id.clone();
                        self.playout_stop_flag = outcome.stop_flag;
                        self.playout_thread = Some(new_thread);
                        emit_event(&WorkerEvent::AudioOutputSwitched {
                            device_id: outcome.device_id,
                        });
                    }
                    Err(msg) => {
                        emit_event(&WorkerEvent::Error {
                            message: format!("failed to switch audio output: {msg}"),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::audio_source::AudioSourceOptions;
    use rudis_core::traits::VoiceMode;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    #[test]
    fn audio_switch_tracker_cancels_stale_generation_and_accepts_latest() {
        let mut tracker = AudioSwitchTracker::default();
        let (g1, stop1, act1) = tracker.start(Some("dev-1".to_string()));
        let (g2, stop2, act2) = tracker.start(Some("dev-2".to_string()));
        assert_ne!(g1, g2);
        assert!(
            stop1.load(Ordering::Acquire),
            "superseded switch must be signalled to stop"
        );
        assert!(!act1.load(Ordering::Acquire));
        assert!(!stop2.load(Ordering::Acquire));
        assert!(!act2.load(Ordering::Acquire));

        let late_stop = Arc::new(AtomicBool::new(false));
        assert!(!tracker.accept(g1, &late_stop));
        assert!(late_stop.load(Ordering::Acquire));

        assert!(tracker.accept(g2, &stop2));
        assert!(!stop2.load(Ordering::Acquire));
        assert_eq!(tracker.cancel_pending(), None);
    }

    #[test]
    fn non_blocking_switch_does_not_delay_mute_or_leave_commands() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<&'static str>();
            let (switch_tx, mut switch_rx) = mpsc::unbounded_channel::<u64>();
            let mut tracker = AudioSwitchTracker::default();

            // Simulate a slow blocking audio switch (300 ms) spawned onto tokio's blocking pool.
            let (switch_gen, stop_flag, _activate_flag) =
                tracker.start(Some("slow-dev".to_string()));
            let sw_tx = switch_tx.clone();
            tokio::task::spawn_blocking(move || {
                thread::sleep(Duration::from_millis(300));
                let _ = sw_tx.send(switch_gen);
            });

            cmd_tx.send("SetMicMuted").expect("send mute");
            cmd_tx.send("Leave").expect("send leave");

            let started = Instant::now();
            let mut handled = Vec::new();
            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        handled.push(cmd);
                        if cmd == "Leave" {
                            let pending = tracker.cancel_pending();
                            assert_eq!(pending, Some(Some("slow-dev".to_string())));
                            break;
                        }
                    }
                    Some(done_gen) = switch_rx.recv() => {
                        let _ = tracker.accept(done_gen, &stop_flag);
                    }
                }
            }
            assert_eq!(handled, vec!["SetMicMuted", "Leave"]);
            assert!(
                started.elapsed() < Duration::from_millis(100),
                "SetMicMuted/Leave must not be blocked by slow switch open (elapsed {:?})",
                started.elapsed()
            );
            assert!(
                stop_flag.load(Ordering::Acquire),
                "Leave must cancel in-flight audio switch"
            );
        });
    }

    #[test]
    fn capture_thread_waits_for_activation_and_cancelled_generation_never_publishes() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
        )));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source =
            NativeAudioSource::new(AudioSourceOptions::default(), TARGET_SAMPLE_RATE, 1, 30);

        // 1. Stale generation: thread reaches READY, waits unactivated, then is stopped without
        //    activation — it must exit without publishing a single frame.
        let stop_stale = Arc::new(AtomicBool::new(false));
        let activate_stale = Arc::new(AtomicBool::new(false));
        let stale_handle = spawn_audio_capture_thread(
            Some(SYNTHETIC_AUDIO_INPUT_ID.to_string()),
            audio_source.clone(),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_stale),
            Arc::clone(&activate_stale),
            rt.handle().clone(),
        )
        .expect("spawn stale synthetic capture");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            audio_state.lock().unwrap().capture_frames_published,
            0,
            "unactivated capture thread must not publish frames"
        );
        stop_stale.store(true, Ordering::Release);
        stale_handle.join().expect("join stale capture thread");
        assert_eq!(
            audio_state.lock().unwrap().capture_frames_published,
            0,
            "cancelled capture thread must exit without touching NativeAudioSource"
        );

        // 2. Accepted generation: remains silent until activate=true, then publishes frames.
        let stop_active = Arc::new(AtomicBool::new(false));
        let activate_active = Arc::new(AtomicBool::new(false));
        let active_handle = spawn_audio_capture_thread(
            Some(SYNTHETIC_AUDIO_INPUT_ID.to_string()),
            audio_source,
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_active),
            Arc::clone(&activate_active),
            rt.handle().clone(),
        )
        .expect("spawn active synthetic capture");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(audio_state.lock().unwrap().capture_frames_published, 0);

        activate_active.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(50));
        assert!(
            audio_state.lock().unwrap().capture_frames_published > 0,
            "activated capture thread must publish frames"
        );
        stop_active.store(true, Ordering::Release);
        active_handle.join().expect("join active capture thread");
    }

    #[test]
    fn playout_thread_waits_for_activation_and_cancelled_generation_never_drains_queues() {
        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
        )));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let peer_id = Uuid::new_v4();
        let voice_sid = livekit::id::TrackSid::try_from("TR_VOICE1".to_string()).unwrap();
        let voice_key = (peer_id, voice_sid);
        let initial_samples = FRAME_SAMPLES_10MS * 4;
        audio_state.lock().unwrap().voice_queues.insert(
            voice_key.clone(),
            VecDeque::from(vec![123_i16; initial_samples]),
        );

        // 1. Stale generation: must not consume voice_queues before activation or on cancel.
        let stop_stale = Arc::new(AtomicBool::new(false));
        let activate_stale = Arc::new(AtomicBool::new(false));
        let stale_handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_stale),
            Arc::clone(&activate_stale),
        )
        .expect("spawn stale synthetic playout");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            audio_state.lock().unwrap().voice_queues[&voice_key].len(),
            initial_samples,
            "unactivated playout thread must not drain voice_queues"
        );
        stop_stale.store(true, Ordering::Release);
        stale_handle.join().expect("join stale playout thread");
        assert_eq!(
            audio_state.lock().unwrap().voice_queues[&voice_key].len(),
            initial_samples,
            "cancelled playout thread must exit without draining voice_queues"
        );

        // 2. Accepted generation: waits until activate=true, then drains voice_queues.
        let stop_active = Arc::new(AtomicBool::new(false));
        let activate_active = Arc::new(AtomicBool::new(false));
        let active_handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop_active),
            Arc::clone(&activate_active),
        )
        .expect("spawn active synthetic playout");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            audio_state.lock().unwrap().voice_queues[&voice_key].len(),
            initial_samples
        );

        activate_active.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(60));
        assert!(
            audio_state.lock().unwrap().voice_queues[&voice_key].len() < initial_samples,
            "activated playout thread must drain voice_queues"
        );
        stop_active.store(true, Ordering::Release);
        active_handle.join().expect("join active playout thread");
    }

    #[test]
    fn audio_io_mixes_voice_and_screen_audio_with_independent_volumes_and_deafen() {
        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
        )));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let peer_id = Uuid::new_v4();
        let voice_key = (
            peer_id,
            livekit::id::TrackSid::try_from("TR_VOICE_MIX".to_string()).unwrap(),
        );
        let screen_key = (
            peer_id,
            livekit::id::TrackSid::try_from("TR_SCREEN_MIX".to_string()).unwrap(),
        );

        {
            let mut st = audio_state.lock().unwrap();
            st.peer_volumes.insert(peer_id, 0.5);
            st.screen_volumes.insert(peer_id, 1.5);
            st.voice_queues.insert(
                voice_key.clone(),
                VecDeque::from(vec![2_000_i16; FRAME_SAMPLES_10MS * 3]),
            );
            st.screen_audio_queues.insert(
                screen_key.clone(),
                VecDeque::from(vec![4_000_i16; FRAME_SAMPLES_10MS * 3]),
            );
        }

        // Verify SYNTHETIC_AUDIO_OUTPUT_ID drains BOTH voice_queues and screen_audio_queues
        // and applies independent volumes (2000*0.5 + 4000*1.5 = 7000 before APM reverse).
        let stop = Arc::new(AtomicBool::new(false));
        let activate = Arc::new(AtomicBool::new(true));
        let handle = spawn_audio_playout_thread(
            Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_string()),
            Arc::clone(&audio_state),
            Arc::clone(&audio_metrics),
            Arc::clone(&stop),
            Arc::clone(&activate),
        )
        .expect("spawn synthetic playout");

        thread::sleep(Duration::from_millis(60));
        stop.store(true, Ordering::Release);
        handle.join().expect("join synthetic playout");

        {
            let st = audio_state.lock().unwrap();
            assert!(
                st.voice_queues[&voice_key].len() < FRAME_SAMPLES_10MS * 3,
                "voice_queues must be drained in synthetic output"
            );
            assert!(
                st.screen_audio_queues[&screen_key].len() < FRAME_SAMPLES_10MS * 3,
                "screen_audio_queues must be drained in synthetic output"
            );
            let frame = st
                .last_mixed_playout_frame
                .as_ref()
                .expect("expected mixed frame");
            assert_eq!(frame.len(), FRAME_SAMPLES_10MS);
            assert!(
                frame.iter().any(|&s| s > 5_000),
                "expected combined voice (0.5x) + screen (1.5x) signal, got peak {}",
                frame.iter().copied().max().unwrap_or(0)
            );
        }

        // Now verify deafened=true mutes BOTH voice and screen audio to all zeros.
        {
            let mut st = audio_state.lock().unwrap();
            st.deafened = true;
            st.last_mixed_playout_frame = None;
            st.voice_queues.insert(
                voice_key.clone(),
                VecDeque::from(vec![3_000_i16; FRAME_SAMPLES_10MS]),
            );
            st.screen_audio_queues.insert(
                screen_key.clone(),
                VecDeque::from(vec![5_000_i16; FRAME_SAMPLES_10MS]),
            );
        }
        let mut chunks = Vec::new();
        let mut mixed = Vec::new();
        let mut master_gain = 1.0;
        assert!(mix_playout_frame_10ms(
            &audio_state,
            &mut chunks,
            &mut mixed,
            &mut master_gain,
        ));
        assert!(
            mixed.iter().all(|&s| s == 0),
            "deafened=true must mute both voice and screen audio"
        );
    }

    #[test]
    fn capture_starts_gated_when_joined_in_push_to_talk_mode() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::PushToTalk { active: false },
            false,
            false,
            1.0,
            1.0,
        )));
        let audio_metrics = Arc::new(AudioIoMetrics::new());
        let audio_source =
            NativeAudioSource::new(AudioSourceOptions::default(), TARGET_SAMPLE_RATE, 1, 30);
        let mut loop_state = CaptureLoopState {
            last_level_emit: None,
            last_emitted_zero: false,
            peak_rms: 0.0,
            current_input_gain: 1.0,
        };

        // Loud 440 Hz tone on the very first capture frame must be zeroed while PTT is inactive.
        let mut phase = 0.0_f64;
        let mut frame = vec![0_i16; FRAME_SAMPLES_10MS];
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            SYNTHETIC_TONE_AMPLITUDE,
            &mut frame,
        );
        assert!(frame.iter().any(|&s| s != 0));
        process_and_publish_capture_frame(
            &mut frame,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(
            frame.iter().all(|&s| s == 0),
            "initial capture frame must be gated silent in PushToTalk(active: false)"
        );

        // Once PTT becomes active, loud capture audio is transmitted.
        audio_state
            .lock()
            .unwrap()
            .voice_gate
            .set_mode(VoiceMode::PushToTalk { active: true });
        fill_synthetic_tone_pcm(
            &mut phase,
            SYNTHETIC_TONE_FREQ_HZ,
            TARGET_SAMPLE_RATE,
            SYNTHETIC_TONE_AMPLITUDE,
            &mut frame,
        );
        process_and_publish_capture_frame(
            &mut frame,
            &audio_state,
            &audio_metrics,
            &audio_source,
            rt.handle(),
            &mut loop_state,
        );
        assert!(
            frame.iter().any(|&s| s != 0),
            "capture frame must transmit once PushToTalk becomes active"
        );
    }
}
