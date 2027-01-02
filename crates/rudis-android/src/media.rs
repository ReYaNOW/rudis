//! Android [`MediaEngine`] implementation, [`CallMediaBridge`], and real-time [`AudioPipelineState`].

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::AtomicI8;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use rudis_core::{
    BoxFuture, DeviceId, FrameSink, JoinParams, MAX_PEER_VOLUME, MIN_PEER_VOLUME, MediaDevice,
    MediaEngine, MediaEngineError, MediaEvent, UiVideoFrame, UiWaker, VideoColorSpace, VideoSlot,
    VoiceMode, YuvI420Frame, sanitize_audio_gain,
};
use rudis_denoise::{
    FE_SLOT, FeProcessOutcome, GateEnvelopeTarget, GateMode, PeakLimiter, SmoothGateEnvelope,
    TARGET_SAMPLE_RATE, VoiceGate, fast_enhancer_available, soft_clip,
};
use tokio::sync::{broadcast, oneshot};
use uuid::Uuid;

use crate::protocol::{
    AndroidRoomEvent, AudioFocusState, MAX_AUDIO_FRAMES, ProtocolError, parse_participant_uuid,
    validate_audio_buffer, validate_rgba_frame_buffer, validate_yuv_i420_frame_buffer,
};

/// Canonical front camera device identifier.
pub const CAMERA_FRONT_ID: &str = "front";
/// Canonical back camera device identifier.
pub const CAMERA_BACK_ID: &str = "back";
/// Canonical speaker audio output identifier.
pub const AUDIO_OUT_SPEAKER_ID: &str = "speaker";
/// Canonical earpiece audio output identifier.
pub const AUDIO_OUT_EARPIECE_ID: &str = "earpiece";
/// Canonical wired headset audio output identifier.
pub const AUDIO_OUT_WIRED_ID: &str = "wired";
/// Canonical Bluetooth audio output prefix / default identifier.
pub const AUDIO_OUT_BLUETOOTH_ID: &str = "bluetooth";
/// Canonical Android microphone input identifier.
pub const AUDIO_IN_DEFAULT_ID: &str = "default";

const DEFAULT_LEAVE_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const MIC_LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(40);
const SLOW_FRAME_BUDGET: Duration = Duration::from_millis(8);
const SLOW_FRAME_FALLBACK_STREAK: u8 = 5;

/// Connection state of the underlying LiveKit room on Android.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoomConnectionState {
    #[default]
    Disconnected,
    Reconnecting,
    Connected,
}

/// Snapshot of playout volume settings pushed to Kotlin `LiveKitBridge`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayoutVolumes {
    pub deafened: bool,
    pub audio_focus_muted: bool,
    pub master_volume: f32,
    pub peer_volumes: HashMap<Uuid, f32>,
    pub screen_volumes: HashMap<Uuid, f32>,
}

/// Command parameters sent from Rust to Kotlin `LiveKitBridge.joinRoom`.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinRoomCommand {
    pub call_session_id: u64,
    pub url: String,
    pub token: String,
    pub local_user_id: Uuid,
    pub with_video: bool,
    pub camera: DeviceId,
    pub audio_output: Option<DeviceId>,
    pub mic_muted: bool,
    pub deafened: bool,
    pub desired_webrtc_ns: bool,
    pub playout_volumes: PlayoutVolumes,
}

/// Common metadata for incoming video frames from Kotlin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFrameMeta {
    pub slot: VideoSlot,
    pub width: u32,
    pub height: u32,
    pub rotation_deg: u16,
    pub mirror: bool,
}

/// Rust → Kotlin bridge for LiveKit room control, camera, and audio routing.
pub trait CallMediaBridge: Send + Sync + 'static {
    fn join_room(&self, cmd: JoinRoomCommand) -> Result<(), MediaEngineError>;
    fn refresh_token(
        &self,
        call_session_id: u64,
        url: &str,
        token: &str,
        state: RoomConnectionState,
    ) -> Result<(), MediaEngineError>;
    fn leave_room(&self, call_session_id: u64) -> Result<(), MediaEngineError>;
    fn set_mic_muted(&self, _call_session_id: u64, _muted: bool) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_camera_enabled(
        &self,
        call_session_id: u64,
        enabled: bool,
        device_id: &str,
    ) -> Result<(), MediaEngineError>;
    fn switch_camera(&self, call_session_id: u64, device_id: &str) -> Result<(), MediaEngineError>;
    fn set_audio_output(&self, device_id: Option<&str>) -> Result<(), MediaEngineError>;
    fn set_playout_volumes(
        &self,
        call_session_id: u64,
        volumes: &PlayoutVolumes,
    ) -> Result<(), MediaEngineError>;
    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;
}

fn voice_mode_to_gate_mode(mode: VoiceMode) -> GateMode {
    match mode {
        VoiceMode::Vad { threshold_db } => GateMode::VoiceActivity { threshold_db },
        VoiceMode::PushToTalk { active } => GateMode::PushToTalk { active },
    }
}

#[inline]
fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

struct AudioPipelineInner {
    sample_rate: u32,
    ai_noise_suppression: bool,
    mic_muted: bool,
    deafened: bool,
    audio_focus_muted: bool,
    input_gain: f32,
    voice_gate: VoiceGate,
    gate_envelope: SmoothGateEnvelope,
    peak_limiter: PeakLimiter,
    mono_i16: [i16; MAX_AUDIO_FRAMES],
    mono_f32: [f32; MAX_AUDIO_FRAMES],
    slow_frame_streak: u8,
    fe_fallback_active: bool,
    last_mic_level_emit: Option<Instant>,
    #[cfg(test)]
    simulated_fe_duration: Option<Duration>,
}

impl AudioPipelineInner {
    fn new() -> Self {
        Self {
            sample_rate: TARGET_SAMPLE_RATE,
            ai_noise_suppression: true,
            mic_muted: false,
            deafened: false,
            audio_focus_muted: false,
            input_gain: 1.0,
            voice_gate: VoiceGate::new(voice_mode_to_gate_mode(VoiceMode::default())),
            gate_envelope: SmoothGateEnvelope::new(TARGET_SAMPLE_RATE),
            peak_limiter: PeakLimiter::new(TARGET_SAMPLE_RATE),
            mono_i16: [0; MAX_AUDIO_FRAMES],
            mono_f32: [0.0; MAX_AUDIO_FRAMES],
            slow_frame_streak: 0,
            fe_fallback_active: false,
            last_mic_level_emit: None,
            #[cfg(test)]
            simulated_fe_duration: None,
        }
    }

    fn sync_sample_rate(&mut self, sample_rate: u32) {
        if sample_rate > 0 && self.sample_rate != sample_rate {
            self.sample_rate = sample_rate;
            self.peak_limiter = PeakLimiter::new(sample_rate);
            self.gate_envelope = SmoothGateEnvelope::new(sample_rate);
        }
    }

    fn maybe_emit_mic_level(&mut self, level: f32, now: Instant) -> Option<f32> {
        let should_emit = self
            .last_mic_level_emit
            .is_none_or(|prev| now.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
        if should_emit {
            self.last_mic_level_emit = Some(now);
            Some(level.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    fn effective_fe_duration(&self, measured: Duration) -> Duration {
        #[cfg(test)]
        {
            self.simulated_fe_duration.unwrap_or(measured)
        }
        #[cfg(not(test))]
        {
            measured
        }
    }

    fn run_fast_enhancer(
        &mut self,
        call_session_id: u64,
        frames: usize,
        sample_rate: u32,
        bands: usize,
        desired_webrtc_ns: &AtomicBool,
    ) {
        if !self.ai_noise_suppression {
            desired_webrtc_ns.store(false, Ordering::Release);
            return;
        }
        if sample_rate != TARGET_SAMPLE_RATE || bands != 1 || self.fe_fallback_active {
            desired_webrtc_ns.store(true, Ordering::Release);
            return;
        }

        let started = Instant::now();
        let outcome = FE_SLOT.try_process_samples(call_session_id, &mut self.mono_i16[..frames]);
        let elapsed = self.effective_fe_duration(started.elapsed());
        let budget_units = u32::try_from(frames.div_ceil(320).max(1)).unwrap_or(u32::MAX);
        let frame_budget = SLOW_FRAME_BUDGET.saturating_mul(budget_units);

        match outcome {
            FeProcessOutcome::Processed => {
                if elapsed > frame_budget {
                    self.slow_frame_streak = self.slow_frame_streak.saturating_add(1);
                    if self.slow_frame_streak >= SLOW_FRAME_FALLBACK_STREAK {
                        self.fe_fallback_active = true;
                        desired_webrtc_ns.store(true, Ordering::Release);
                    }
                } else {
                    self.slow_frame_streak = 0;
                    desired_webrtc_ns.store(false, Ordering::Release);
                }
            }
            FeProcessOutcome::BusyPassthrough => {}
            FeProcessOutcome::FallbackToWebRtcNs | FeProcessOutcome::Unavailable => {
                self.fe_fallback_active = true;
                desired_webrtc_ns.store(true, Ordering::Release);
            }
        }
    }
}

/// Real-time audio capture pipeline shared with the WebRTC audio callback thread.
pub struct AudioPipelineState {
    desired_webrtc_ns: AtomicBool,
    active_session_id: AtomicU64,
    inner: Mutex<AudioPipelineInner>,
    #[cfg(test)]
    simulated_fe_prepare_result: AtomicI8,
}

impl Default for AudioPipelineState {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPipelineState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            desired_webrtc_ns: AtomicBool::new(!fast_enhancer_available()),
            active_session_id: AtomicU64::new(0),
            inner: Mutex::new(AudioPipelineInner::new()),
            #[cfg(test)]
            simulated_fe_prepare_result: AtomicI8::new(-1),
        }
    }

    #[must_use]
    pub fn desired_webrtc_ns(&self) -> bool {
        self.desired_webrtc_ns.load(Ordering::Acquire)
    }

    fn prepare_fast_enhancer(&self) -> bool {
        #[cfg(test)]
        match self.simulated_fe_prepare_result.load(Ordering::Acquire) {
            0 => return false,
            1 => return true,
            _ => {}
        }
        FE_SLOT.prepare()
    }

    pub fn set_active_session(&self, session_id: u64) {
        let prev = self.active_session_id.swap(session_id, Ordering::AcqRel);
        if prev != 0 && prev != session_id {
            FE_SLOT.reset_for_session(prev);
        }
        let ai_ns_enabled = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.slow_frame_streak = 0;
            inner.fe_fallback_active = false;
            inner.voice_gate.reset();
            inner.gate_envelope.reset();
            inner.peak_limiter.reset();
            inner.last_mic_level_emit = None;
            inner.ai_noise_suppression
        };
        let fe_ready = if session_id != 0 && ai_ns_enabled {
            self.prepare_fast_enhancer()
        } else {
            fast_enhancer_available()
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if session_id != 0 && ai_ns_enabled && !fe_ready {
            inner.fe_fallback_active = true;
        }
        let fallback_ns = inner.ai_noise_suppression && (!fe_ready || inner.fe_fallback_active);
        self.desired_webrtc_ns.store(fallback_ns, Ordering::Release);
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_muted = muted;
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deafened = deafened;
    }

    pub fn set_audio_focus_muted(&self, muted: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .audio_focus_muted = muted;
    }

    pub fn set_voice_mode(&self, mode: VoiceMode) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .voice_gate
            .set_mode(voice_mode_to_gate_mode(mode));
    }

    pub fn set_input_gain(&self, gain: f32) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_gain = sanitize_audio_gain(gain);
    }

    pub fn set_ai_noise_suppression(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.ai_noise_suppression = enabled;
        if !enabled {
            self.desired_webrtc_ns.store(false, Ordering::Release);
        } else if inner.fe_fallback_active || !fast_enhancer_available() {
            self.desired_webrtc_ns.store(true, Ordering::Release);
        } else {
            self.desired_webrtc_ns.store(false, Ordering::Release);
        }
    }

    pub fn force_ptt_release(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .voice_gate
            .force_release();
    }

    /// Processes an in-place PCM `i16` capture frame on the real-time audio thread.
    ///
    /// Strictly non-blocking (`try_lock()`) with zero heap allocations. Always runs mute/deafen
    /// zeroing, mono downmix, `VoiceGate`, `SmoothGateEnvelope`, `input_gain`, `PeakLimiter`, and
    /// `LocalMicLevel` regardless of `sample_rate`/`channels`/`bands`; only the `FastEnhancer`
    /// stage is gated on `48_000 Hz` + verified single-band PCM.
    pub fn process_frame_i16(
        &self,
        call_session_id: u64,
        pcm: &mut [i16],
        frames: usize,
        sample_rate: u32,
        channels: usize,
        bands: usize,
    ) -> Option<f32> {
        let active = self.active_session_id.load(Ordering::Acquire);
        if call_session_id == 0 || call_session_id != active {
            return None;
        }
        let Ok(required_bytes) =
            validate_audio_buffer(frames, channels, bands, 2, pcm.len().saturating_mul(2))
        else {
            return None;
        };
        let total_samples = required_bytes / 2;

        let mut guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        let inner = &mut *guard;

        inner.sync_sample_rate(sample_rate);
        let now = Instant::now();

        if inner.mic_muted || inner.deafened || inner.audio_focus_muted {
            pcm[..total_samples].fill(0);
            inner.gate_envelope.reset();
            return inner.maybe_emit_mic_level(0.0, now);
        }

        // Mono downmix from band 0 into stack-allocated scratch buffer.
        if channels == 1 {
            inner.mono_i16[..frames].copy_from_slice(&pcm[..frames]);
        } else {
            for i in 0..frames {
                let left = i32::from(pcm[2 * i]);
                let right = i32::from(pcm[2 * i + 1]);
                inner.mono_i16[i] = ((left + right) / 2) as i16;
            }
        }

        // Neural FastEnhancer stage (gated on 48 kHz + bands == 1).
        inner.run_fast_enhancer(
            call_session_id,
            frames,
            sample_rate,
            bands,
            &self.desired_webrtc_ns,
        );

        // Always-on VoiceGate, SmoothGateEnvelope, input_gain, and PeakLimiter.
        let gate_out = inner.voice_gate.evaluate(&inner.mono_i16[..frames], now);
        let force_cut = inner.voice_gate.take_force_cut();

        for i in 0..frames {
            inner.mono_f32[i] = f32::from(inner.mono_i16[i]) / 32_768.0;
        }

        if force_cut {
            inner.mono_f32[..frames].fill(0.0);
            inner.gate_envelope.reset();
        } else {
            let target = if gate_out.transmitting {
                GateEnvelopeTarget::Open
            } else {
                GateEnvelopeTarget::VadClose
            };
            inner
                .gate_envelope
                .apply_in_place(&mut inner.mono_f32[..frames], target);
        }

        let gain = inner.input_gain;
        for i in 0..frames {
            let limited = inner.peak_limiter.process_sample(inner.mono_f32[i] * gain);
            inner.mono_f32[i] = soft_clip(limited);
        }

        // Write processed mono signal back into band 0 across all channels.
        if channels == 1 {
            for (dst, &src) in pcm.iter_mut().zip(inner.mono_f32[..frames].iter()) {
                *dst = f32_to_i16(src);
            }
        } else {
            for (i, &src) in inner.mono_f32[..frames].iter().enumerate() {
                let out_sample = f32_to_i16(src);
                pcm[2 * i] = out_sample;
                pcm[2 * i + 1] = out_sample;
            }
        }

        // Ensure higher bands do not leak audio when gate is closed.
        let band0_samples = frames * channels;
        if bands > 1 && (!gate_out.transmitting || force_cut) {
            pcm[band0_samples..total_samples].fill(0);
        }

        let level = if gate_out.transmitting && !force_cut {
            gate_out.rms
        } else {
            0.0
        };
        inner.maybe_emit_mic_level(level, now)
    }
}

type YuvPlaneTriple = (Arc<[u8]>, Arc<[u8]>, Arc<[u8]>);

#[derive(Default)]
struct VideoSlotState {
    next_version: u64,
    current: Option<UiVideoFrame>,
    spare_yuv: Option<YuvPlaneTriple>,
    spare_rgba: Option<Arc<[u8]>>,
}

impl VideoSlotState {
    fn take_recyclable_yuv(&mut self, y_len: usize, uv_len: usize) -> Option<YuvPlaneTriple> {
        if let Some(mut triple) = self.spare_yuv.take() {
            let dims_match =
                triple.0.len() == y_len && triple.1.len() == uv_len && triple.2.len() == uv_len;
            if dims_match
                && Arc::get_mut(&mut triple.0).is_some()
                && Arc::get_mut(&mut triple.1).is_some()
                && Arc::get_mut(&mut triple.2).is_some()
            {
                return Some(triple);
            }
        }
        let can_recycle_current = self
            .current
            .as_ref()
            .and_then(|frame| frame.yuv_i420.as_ref())
            .is_some_and(|yuv| {
                Arc::strong_count(yuv) == 1
                    && yuv.y.len() == y_len
                    && yuv.u.len() == uv_len
                    && yuv.v.len() == uv_len
                    && Arc::strong_count(&yuv.y) == 1
                    && Arc::strong_count(&yuv.u) == 1
                    && Arc::strong_count(&yuv.v) == 1
            });
        if can_recycle_current
            && let Some(prev) = self.current.take()
            && let Some(yuv_arc) = prev.yuv_i420
            && let Ok(yuv) = Arc::try_unwrap(yuv_arc)
        {
            return Some((yuv.y, yuv.u, yuv.v));
        }
        None
    }

    fn push_yuv(
        &mut self,
        meta: VideoFrameMeta,
        color_space: VideoColorSpace,
        yuv_bytes: &[u8],
        y_len: usize,
        uv_len: usize,
    ) {
        let y_src = &yuv_bytes[..y_len];
        let u_src = &yuv_bytes[y_len..y_len + uv_len];
        let v_src = &yuv_bytes[y_len + uv_len..y_len + 2 * uv_len];

        let (y, u, v) = if let Some((mut y_buf, mut u_buf, mut v_buf)) =
            self.take_recyclable_yuv(y_len, uv_len)
        {
            if let Some(dst) = Arc::get_mut(&mut y_buf) {
                dst.copy_from_slice(y_src);
            }
            if let Some(dst) = Arc::get_mut(&mut u_buf) {
                dst.copy_from_slice(u_src);
            }
            if let Some(dst) = Arc::get_mut(&mut v_buf) {
                dst.copy_from_slice(v_src);
            }
            (y_buf, u_buf, v_buf)
        } else {
            (Arc::from(y_src), Arc::from(u_src), Arc::from(v_src))
        };

        self.next_version = self.next_version.saturating_add(1);
        let new_frame = UiVideoFrame {
            slot: meta.slot,
            version: self.next_version,
            width: meta.width,
            height: meta.height,
            premul_rgba: Arc::from([]),
            yuv_i420: Some(Arc::new(YuvI420Frame {
                width: meta.width,
                height: meta.height,
                y,
                u,
                v,
                color_space,
            })),
            rotation_deg: meta.rotation_deg,
            mirror: meta.mirror,
        };

        if let Some(prev) = self.current.replace(new_frame)
            && let Some(prev_yuv) = prev.yuv_i420
        {
            self.spare_yuv = Some((
                Arc::clone(&prev_yuv.y),
                Arc::clone(&prev_yuv.u),
                Arc::clone(&prev_yuv.v),
            ));
        }
    }

    fn take_recyclable_rgba(&mut self, len: usize) -> Option<Arc<[u8]>> {
        if let Some(mut buf) = self.spare_rgba.take()
            && buf.len() == len
            && Arc::get_mut(&mut buf).is_some()
        {
            return Some(buf);
        }
        let can_recycle_current = self.current.as_ref().is_some_and(|frame| {
            frame.yuv_i420.is_none()
                && frame.premul_rgba.len() == len
                && Arc::strong_count(&frame.premul_rgba) == 1
        });
        if can_recycle_current && let Some(prev) = self.current.take() {
            return Some(prev.premul_rgba);
        }
        None
    }

    fn push_rgba(&mut self, meta: VideoFrameMeta, rgba_bytes: &[u8]) {
        let premul_rgba = if let Some(mut buf) = self.take_recyclable_rgba(rgba_bytes.len()) {
            if let Some(dst) = Arc::get_mut(&mut buf) {
                dst.copy_from_slice(rgba_bytes);
            }
            buf
        } else {
            Arc::from(rgba_bytes)
        };

        self.next_version = self.next_version.saturating_add(1);
        let new_frame = UiVideoFrame {
            slot: meta.slot,
            version: self.next_version,
            width: meta.width,
            height: meta.height,
            premul_rgba,
            yuv_i420: None,
            rotation_deg: meta.rotation_deg,
            mirror: meta.mirror,
        };

        if let Some(prev) = self.current.replace(new_frame)
            && !prev.premul_rgba.is_empty()
        {
            self.spare_rgba = Some(prev.premul_rgba);
        }
    }
}

struct MediaEngineState {
    // Active call session state
    active_url: Option<String>,
    latest_token: Option<String>,
    room_state: RoomConnectionState,
    camera_enabled: bool,
    active_speakers: HashSet<Uuid>,
    leave_ack: Option<(u64, oneshot::Sender<()>)>,
    leave_ack_timeout: Duration,

    // Pre-join cache (persisted across calls)
    mic_muted: bool,
    deafened: bool,
    audio_focus_muted: bool,
    voice_mode: VoiceMode,
    input_gain: f32,
    master_output_volume: f32,
    ai_noise_suppression: bool,
    peer_volumes: HashMap<Uuid, f32>,
    screen_volumes: HashMap<Uuid, f32>,
    selected_audio_output: Option<DeviceId>,
    selected_camera: DeviceId,
    cached_audio_outputs: Vec<MediaDevice>,
}

impl MediaEngineState {
    fn new() -> Self {
        Self {
            active_url: None,
            latest_token: None,
            room_state: RoomConnectionState::Disconnected,
            camera_enabled: false,
            active_speakers: HashSet::new(),
            leave_ack: None,
            leave_ack_timeout: DEFAULT_LEAVE_ACK_TIMEOUT,
            mic_muted: false,
            deafened: false,
            audio_focus_muted: false,
            voice_mode: VoiceMode::default(),
            input_gain: 1.0,
            master_output_volume: 1.0,
            ai_noise_suppression: true,
            peer_volumes: HashMap::new(),
            screen_volumes: HashMap::new(),
            selected_audio_output: None,
            selected_camera: CAMERA_FRONT_ID.to_string(),
            cached_audio_outputs: Vec::new(),
        }
    }

    fn playout_volumes(&self) -> PlayoutVolumes {
        PlayoutVolumes {
            deafened: self.deafened,
            audio_focus_muted: self.audio_focus_muted,
            master_volume: self.master_output_volume,
            peer_volumes: self.peer_volumes.clone(),
            screen_volumes: self.screen_volumes.clone(),
        }
    }
}

fn validate_camera_id(device_id: Option<&str>) -> Result<Option<String>, MediaEngineError> {
    match device_id {
        None => Ok(None),
        Some(CAMERA_FRONT_ID) => Ok(Some(CAMERA_FRONT_ID.to_string())),
        Some(CAMERA_BACK_ID) => Ok(Some(CAMERA_BACK_ID.to_string())),
        Some(other) => Err(MediaEngineError::DeviceNotFound(other.to_string())),
    }
}

fn validate_volume_gain(gain: f32) -> Result<f32, MediaEngineError> {
    if !gain.is_finite() || !(MIN_PEER_VOLUME..=MAX_PEER_VOLUME).contains(&gain) {
        return Err(MediaEngineError::InvalidArgument(format!(
            "volume gain {gain} out of range {MIN_PEER_VOLUME}..={MAX_PEER_VOLUME}"
        )));
    }
    Ok(gain)
}

/// Android [`MediaEngine`] implementation bridging `rudis-core` and Kotlin `LiveKitBridge`.
pub struct AndroidMediaEngine {
    bridge: Arc<dyn CallMediaBridge>,
    waker: Arc<dyn UiWaker>,
    audio_pipeline: Arc<AudioPipelineState>,
    next_session_id: AtomicU64,
    call_session_id: AtomicU64,
    events_tx: broadcast::Sender<MediaEvent>,
    state: Mutex<MediaEngineState>,
    video_slots: Mutex<HashMap<VideoSlot, VideoSlotState>>,
}

impl AndroidMediaEngine {
    #[must_use]
    pub fn new(
        bridge: Arc<dyn CallMediaBridge>,
        waker: Arc<dyn UiWaker>,
        audio_pipeline: Arc<AudioPipelineState>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(128);
        Self {
            bridge,
            waker,
            audio_pipeline,
            next_session_id: AtomicU64::new(1),
            call_session_id: AtomicU64::new(0),
            events_tx,
            state: Mutex::new(MediaEngineState::new()),
            video_slots: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn audio_pipeline(&self) -> &Arc<AudioPipelineState> {
        &self.audio_pipeline
    }

    #[must_use]
    pub fn desired_webrtc_ns(&self) -> bool {
        self.audio_pipeline.desired_webrtc_ns()
    }

    #[must_use]
    pub fn current_call_session_id(&self) -> u64 {
        self.call_session_id.load(Ordering::Acquire)
    }

    pub fn set_leave_ack_timeout(&self, timeout: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leave_ack_timeout = timeout;
    }

    fn is_active_session(&self, call_session_id: u64) -> bool {
        call_session_id != 0 && self.call_session_id.load(Ordering::Acquire) == call_session_id
    }

    fn emit_event(&self, event: MediaEvent) {
        let _ = self.events_tx.send(event);
        self.waker.wake();
    }

    fn emit_event_for_session(&self, call_session_id: u64, event: MediaEvent) -> bool {
        if !self.is_active_session(call_session_id) {
            return false;
        }
        self.emit_event(event);
        true
    }

    fn push_playout_volumes_if_in_call(&self, volumes: &PlayoutVolumes) {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.bridge.set_playout_volumes(sid, volumes);
        }
    }

    fn push_mic_muted_if_in_call(&self, muted: bool) {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.bridge.set_mic_muted(sid, muted);
        }
    }

    /// Rolls back local camera state when Kotlin fails to start the camera asynchronously.
    pub fn on_camera_failed(&self, call_session_id: u64) -> bool {
        if !self.is_active_session(call_session_id) {
            return false;
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                return false;
            }
            st.camera_enabled = false;
        }
        self.video_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&VideoSlot::LocalPreview);
        true
    }

    /// Handles a room event callback from Kotlin `LiveKitBridge`, dropping stale sessions.
    pub fn on_room_event(&self, call_session_id: u64, event: AndroidRoomEvent) -> bool {
        if !self.is_active_session(call_session_id) {
            return false;
        }

        match event {
            AndroidRoomEvent::Connected | AndroidRoomEvent::Reconnected => {
                let volumes = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Connected;
                    st.playout_volumes()
                };
                if !self.is_active_session(call_session_id) {
                    return false;
                }
                let _ = self.bridge.set_playout_volumes(call_session_id, &volumes);
                return self.emit_event_for_session(call_session_id, MediaEvent::Connected);
            }
            AndroidRoomEvent::Reconnecting => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Reconnecting;
                }
                return self.emit_event_for_session(call_session_id, MediaEvent::Reconnecting);
            }
            AndroidRoomEvent::Disconnected {
                reason,
                is_local_leave,
            } => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Disconnected;
                }
                let final_reason = if is_local_leave {
                    "local_leave".to_string()
                } else if reason.trim().is_empty() {
                    "disconnected".to_string()
                } else {
                    reason
                };
                return self.emit_event_for_session(
                    call_session_id,
                    MediaEvent::Disconnected {
                        reason: final_reason,
                    },
                );
            }
            AndroidRoomEvent::ActiveSpeakersChanged { identities } => {
                let next_speakers: HashSet<Uuid> = identities
                    .iter()
                    .filter_map(|id| parse_participant_uuid(id).ok())
                    .collect();
                let deltas = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    let mut changes = Vec::new();
                    for &uid in next_speakers.difference(&st.active_speakers) {
                        changes.push((uid, true));
                    }
                    for &uid in st.active_speakers.difference(&next_speakers) {
                        changes.push((uid, false));
                    }
                    st.active_speakers = next_speakers;
                    changes
                };
                for (user_id, speaking) in deltas {
                    if !self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::SpeakingChanged { user_id, speaking },
                    ) {
                        return false;
                    }
                }
            }
            AndroidRoomEvent::RemoteScreenShareChanged {
                identity,
                active,
                width,
                height,
                fps,
            } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteScreenShareChanged {
                            user_id,
                            active,
                            width,
                            height,
                            fps,
                        },
                    );
                }
            }
            AndroidRoomEvent::RemoteScreenAudioChanged { identity, active } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteScreenAudioChanged { user_id, active },
                    );
                }
            }
            AndroidRoomEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
            } => {
                return self.emit_event_for_session(
                    call_session_id,
                    MediaEvent::ConnectionQualityChanged {
                        rtt_ms,
                        jitter_ms,
                        loss_pct,
                        transport,
                        screen_codec: None,
                        screen_hw_encoder: None,
                        screen_bitrate_kbps: None,
                    },
                );
            }
            AndroidRoomEvent::TrackSubscribed { identity } => {
                if parse_participant_uuid(&identity).is_ok() {
                    let volumes = {
                        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                            return false;
                        }
                        st.playout_volumes()
                    };
                    if !self.is_active_session(call_session_id) {
                        return false;
                    }
                    let _ = self.bridge.set_playout_volumes(call_session_id, &volumes);
                }
            }
            AndroidRoomEvent::Error { message } => {
                return self.emit_event_for_session(call_session_id, MediaEvent::Error(message));
            }
        }
        true
    }

    /// Receives a planar YUV I420 video frame from Kotlin, validating bounds and recycling `Arc<[u8]>`.
    pub fn on_video_frame_yuv(
        &self,
        call_session_id: u64,
        meta: VideoFrameMeta,
        color_space: VideoColorSpace,
        yuv_bytes: &[u8],
    ) -> Result<bool, ProtocolError> {
        let (y_len, uv_len, _) = validate_yuv_i420_frame_buffer(
            meta.width,
            meta.height,
            meta.rotation_deg,
            yuv_bytes.len(),
        )?;
        if !self.is_active_session(call_session_id) {
            return Ok(false);
        }
        {
            let mut slots = self.video_slots.lock().unwrap_or_else(|e| e.into_inner());
            if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                return Ok(false);
            }
            slots.entry(meta.slot).or_default().push_yuv(
                meta,
                color_space,
                yuv_bytes,
                y_len,
                uv_len,
            );
        }
        self.waker.wake();
        Ok(true)
    }

    /// Receives a premultiplied RGBA8888 fallback video frame from Kotlin.
    pub fn on_video_frame_rgba(
        &self,
        call_session_id: u64,
        meta: VideoFrameMeta,
        rgba_bytes: &[u8],
    ) -> Result<bool, ProtocolError> {
        let _ = validate_rgba_frame_buffer(
            meta.width,
            meta.height,
            meta.rotation_deg,
            rgba_bytes.len(),
        )?;
        if !self.is_active_session(call_session_id) {
            return Ok(false);
        }
        {
            let mut slots = self.video_slots.lock().unwrap_or_else(|e| e.into_inner());
            if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                return Ok(false);
            }
            slots
                .entry(meta.slot)
                .or_default()
                .push_rgba(meta, rgba_bytes);
        }
        self.waker.wake();
        Ok(true)
    }

    /// Processes a capture audio frame on the WebRTC RT thread, dropping stale sessions.
    pub fn on_audio_process_frame(
        &self,
        call_session_id: u64,
        pcm: &mut [i16],
        frames: usize,
        sample_rate: u32,
        channels: usize,
        bands: usize,
    ) -> bool {
        let active = self.call_session_id.load(Ordering::Acquire);
        if call_session_id == 0 || call_session_id != active {
            return false;
        }
        if let Some(level) = self.audio_pipeline.process_frame_i16(
            call_session_id,
            pcm,
            frames,
            sample_rate,
            channels,
            bands,
        ) {
            let _ = self.events_tx.send(MediaEvent::LocalMicLevel(level));
        }
        true
    }

    /// Acknowledges completion of `room.disconnect() + room.release() + stopForeground` in Kotlin.
    pub fn on_leave_ack(&self, call_session_id: u64) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((expected_id, _)) = st.leave_ack.as_ref()
            && *expected_id == call_session_id
            && let Some((_, tx)) = st.leave_ack.take()
        {
            let _ = tx.send(());
            return true;
        }
        false
    }

    /// Updates cached audio outputs and emits [`MediaEvent::AudioOutputSwitched`].
    pub fn on_audio_outputs_changed(&self, outputs: Vec<MediaDevice>, active_id: Option<DeviceId>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cached_audio_outputs = outputs;
            st.selected_audio_output = active_id.clone();
        }
        self.emit_event(MediaEvent::AudioOutputSwitched(active_id));
    }

    /// Handles Android `AudioFocus` changes without overwriting manual mute/deafen flags.
    pub fn on_audio_focus_changed(&self, focus: AudioFocusState) {
        let muted = matches!(
            focus,
            AudioFocusState::LostTransient | AudioFocusState::Lost
        );
        self.audio_pipeline.set_audio_focus_muted(muted);
        let volumes = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.audio_focus_muted = muted;
            st.playout_volumes()
        };
        self.push_playout_volumes_if_in_call(&volumes);
    }
}

impl MediaEngine for AndroidMediaEngine {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        Ok(vec![MediaDevice {
            id: AUDIO_IN_DEFAULT_ID.to_string(),
            name: "Microphone".to_string(),
            is_default: true,
        }])
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let outputs = self.bridge.list_audio_outputs()?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_audio_outputs = outputs.clone();
        Ok(outputs)
    }

    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        Ok(vec![
            MediaDevice {
                id: CAMERA_FRONT_ID.to_string(),
                name: "Front camera".to_string(),
                is_default: true,
            },
            MediaDevice {
                id: CAMERA_BACK_ID.to_string(),
                name: "Back camera".to_string(),
                is_default: false,
            },
        ])
    }

    fn set_audio_input(&self, _device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        self.bridge.set_audio_output(device_id.as_deref())?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .selected_audio_output = device_id.clone();
        self.emit_event(MediaEvent::AudioOutputSwitched(device_id));
        Ok(())
    }

    fn start_mic_test(&self, _device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn start_camera_preview(&self, _device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let camera = validate_camera_id(params.camera.as_deref())?;
            let sid = self.next_session_id.fetch_add(1, Ordering::AcqRel);

            let cmd = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cam) = camera {
                    st.selected_camera = cam;
                }
                if let Some(out) = params.audio_out {
                    st.selected_audio_output = Some(out);
                }
                st.ai_noise_suppression = params.ai_noise_suppression;
                st.active_url = Some(params.url.clone());
                st.latest_token = Some(params.token.clone());
                st.room_state = RoomConnectionState::Reconnecting;
                st.camera_enabled = params.with_video;
                st.active_speakers.clear();

                self.audio_pipeline
                    .set_ai_noise_suppression(st.ai_noise_suppression);
                self.audio_pipeline.set_mic_muted(st.mic_muted);
                self.audio_pipeline.set_deafened(st.deafened);
                self.audio_pipeline.set_voice_mode(st.voice_mode);
                self.audio_pipeline.set_input_gain(st.input_gain);
                self.audio_pipeline.set_active_session(sid);

                JoinRoomCommand {
                    call_session_id: sid,
                    url: params.url,
                    token: params.token,
                    local_user_id: params.local_user_id,
                    with_video: params.with_video,
                    camera: st.selected_camera.clone(),
                    audio_output: st.selected_audio_output.clone(),
                    mic_muted: st.mic_muted || st.deafened,
                    deafened: st.deafened,
                    desired_webrtc_ns: self.audio_pipeline.desired_webrtc_ns(),
                    playout_volumes: st.playout_volumes(),
                }
            };

            self.call_session_id.store(sid, Ordering::Release);
            self.video_slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            if let Err(err) = self.bridge.join_room(cmd) {
                if self
                    .call_session_id
                    .compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.audio_pipeline.set_active_session(0);
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) == 0 {
                        st.active_url = None;
                        st.latest_token = None;
                        st.room_state = RoomConnectionState::Disconnected;
                        st.camera_enabled = false;
                    }
                }
                return Err(err);
            }
            Ok(())
        })
    }

    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let sid = self.call_session_id.load(Ordering::Acquire);
            if sid == 0 {
                return Err(MediaEngineError::NotInRoom);
            }

            let (url, room_state) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(url) = st.active_url.clone() else {
                    return Err(MediaEngineError::NotInRoom);
                };
                st.latest_token = Some(token.clone());
                (url, st.room_state)
            };

            let bridge = Arc::clone(&self.bridge);
            let res = tokio::task::spawn_blocking(move || {
                bridge.refresh_token(sid, &url, &token, room_state)
            })
            .await
            .map_err(|err| MediaEngineError::OperationFailed(err.to_string()))?;

            if let Err(err) = res {
                return Err(match room_state {
                    RoomConnectionState::Disconnected => {
                        MediaEngineError::OperationFailed(err.to_string())
                    }
                    RoomConnectionState::Connected | RoomConnectionState::Reconnecting => err,
                });
            }

            if room_state == RoomConnectionState::Disconnected && self.is_active_session(sid) {
                let (camera_enabled, camera_device, volumes) = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.is_active_session(sid) {
                        return Ok(());
                    }
                    (
                        st.camera_enabled,
                        st.selected_camera.clone(),
                        st.playout_volumes(),
                    )
                };
                let _ = self.bridge.set_playout_volumes(sid, &volumes);
                if camera_enabled && self.is_active_session(sid) {
                    let _ = self.bridge.set_camera_enabled(sid, true, &camera_device);
                }
            }
            Ok(())
        })
    }

    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let old_sid = self.call_session_id.swap(0, Ordering::AcqRel);
            if old_sid == 0 {
                return Ok(());
            }

            self.audio_pipeline.set_active_session(0);
            self.video_slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();

            let (tx, rx) = oneshot::channel();
            let timeout = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_url = None;
                st.latest_token = None;
                st.room_state = RoomConnectionState::Disconnected;
                st.camera_enabled = false;
                st.active_speakers.clear();
                st.leave_ack = Some((old_sid, tx));
                st.leave_ack_timeout
            };

            let leave_res = self.bridge.leave_room(old_sid);
            if leave_res.is_ok() {
                let _ = tokio::time::timeout(timeout, rx).await;
            }
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.leave_ack.as_ref().is_some_and(|(id, _)| *id == old_sid) {
                    st.leave_ack = None;
                }
            }
            self.emit_event(MediaEvent::Disconnected {
                reason: "local_leave".to_string(),
            });
            leave_res
        })
    }

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
        self.audio_pipeline.set_mic_muted(muted);
        let effective_muted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mic_muted = muted;
            st.mic_muted || st.deafened
        };
        self.push_mic_muted_if_in_call(effective_muted);
        Ok(())
    }

    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
        self.audio_pipeline.set_deafened(deafened);
        let (volumes, effective_muted) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.deafened = deafened;
            (st.playout_volumes(), st.mic_muted || st.deafened)
        };
        self.push_playout_volumes_if_in_call(&volumes);
        self.push_mic_muted_if_in_call(effective_muted);
        Ok(())
    }

    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
        self.audio_pipeline.set_voice_mode(mode);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .voice_mode = mode;
        Ok(())
    }

    fn set_input_gain(&self, gain: f32) -> Result<(), MediaEngineError> {
        let sanitized = sanitize_audio_gain(gain);
        self.audio_pipeline.set_input_gain(sanitized);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_gain = sanitized;
        Ok(())
    }

    fn set_master_output_volume(&self, gain: f32) -> Result<(), MediaEngineError> {
        let sanitized = sanitize_audio_gain(gain);
        let volumes = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.master_output_volume = sanitized;
            st.playout_volumes()
        };
        self.push_playout_volumes_if_in_call(&volumes);
        Ok(())
    }

    fn set_ai_noise_suppression(&self, enabled: bool) -> Result<(), MediaEngineError> {
        self.audio_pipeline.set_ai_noise_suppression(enabled);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ai_noise_suppression = enabled;
        Ok(())
    }

    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        let gain = validate_volume_gain(gain)?;
        let volumes = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.peer_volumes.insert(user_id, gain);
            st.playout_volumes()
        };
        self.push_playout_volumes_if_in_call(&volumes);
        Ok(())
    }

    fn set_screen_share_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        let gain = validate_volume_gain(gain)?;
        let volumes = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.screen_volumes.insert(user_id, gain);
            st.playout_volumes()
        };
        self.push_playout_volumes_if_in_call(&volumes);
        Ok(())
    }

    fn force_ptt_release(&self) -> Result<(), MediaEngineError> {
        self.audio_pipeline.force_ptt_release();
        Ok(())
    }

    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        let requested_cam = validate_camera_id(device_id.as_deref())?;

        let (sid, prev_enabled, prev_cam, target_cam) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let sid = self.call_session_id.load(Ordering::Acquire);
            let prev_enabled = st.camera_enabled;
            let prev_cam = st.selected_camera.clone();
            let target_cam = requested_cam.unwrap_or_else(|| prev_cam.clone());
            st.selected_camera = target_cam.clone();
            if sid != 0 {
                st.camera_enabled = enabled;
            }
            (sid, prev_enabled, prev_cam, target_cam)
        };

        if sid == 0 {
            return Ok(());
        }

        let res = if enabled && prev_enabled && target_cam != prev_cam {
            self.bridge.switch_camera(sid, &target_cam)
        } else {
            self.bridge.set_camera_enabled(sid, enabled, &target_cam)
        };

        if let Err(err) = res {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.call_session_id.load(Ordering::Acquire) == sid {
                st.camera_enabled = prev_enabled;
                st.selected_camera = prev_cam;
            }
            return Err(err);
        }
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
        self.events_tx.subscribe()
    }

    fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        let slots = self.video_slots.lock().unwrap_or_else(|e| e.into_inner());
        for slot_state in slots.values() {
            if let Some(frame) = slot_state.current.as_ref() {
                sink.on_frame(frame);
            }
        }
    }
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
