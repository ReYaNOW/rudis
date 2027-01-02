//! `TrackSid`-indexed remote track routing, remote screen-share metadata tracking,
//! and RGBA downscaling for SHM output in `rudis-media-worker`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use livekit::id::TrackSid;
use livekit::options::{
    AudioEncoding, DegradationPreference, FecProtection, TrackPublishOptions, VideoCodec,
    VideoEncoderBackend, VideoEncoding,
};
use livekit::prelude::{LocalAudioTrack, LocalTrack, LocalVideoTrack, Room, TrackSource};
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::RtcVideoSource;
use livekit::webrtc::video_source::native::NativeVideoSource;
use rudis_core::traits::{
    AudioAppSourceInfo, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenSourceInfo,
    ScreenSourceKind, VideoSlot,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::TARGET_SAMPLE_RATE;
use rudis_rtc::ipc::{ShmVideoRing, WorkerEvent, encode_json_line};
use rudis_rtc::screen_capture::{
    CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
    fit_even_dimensions, i420_to_abgr, list_audio_app_sources, list_video_sources, rgba_to_i420,
    scale_rgba_fit, target_bounding_box,
};
use rudis_rtc::video::I420Planes;

use super::SharedAudioState;

const LOCAL_PREVIEW_MAX_WIDTH: u32 = 1280;
const LOCAL_PREVIEW_MAX_HEIGHT: u32 = 720;
const LOCAL_PREVIEW_MIN_INTERVAL: Duration = Duration::from_micros(33_333);
const REMOTE_SHM_MAX_WIDTH: u32 = 1920;
const REMOTE_SHM_MAX_HEIGHT: u32 = 1080;
const REMOTE_FPS_EMIT_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SCREEN_SOURCE_LABEL_CHARS: usize = 160;
const SCREEN_AUDIO_MAX_BITRATE: u64 = 96_000;

#[must_use]
pub(super) const fn screen_fps_value(fps: ScreenFrameRate) -> u32 {
    match fps {
        ScreenFrameRate::Fps30 => 30,
        ScreenFrameRate::Fps60 => 60,
    }
}

#[must_use]
pub(super) const fn screen_track_name(
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
) -> &'static str {
    match (resolution, fps) {
        (ScreenResolution::P720, ScreenFrameRate::Fps30) => "screen:720p30",
        (ScreenResolution::P720, ScreenFrameRate::Fps60) => "screen:720p60",
        (ScreenResolution::P1080, ScreenFrameRate::Fps30) => "screen:1080p30",
        (ScreenResolution::P1080, ScreenFrameRate::Fps60) => "screen:1080p60",
    }
}

#[must_use]
pub(super) fn parse_screen_track_nominal_fps(track_name: &str) -> Option<u32> {
    let (_, fps_part) = track_name.strip_prefix("screen:")?.split_once('p')?;
    let fps: u32 = fps_part.parse().ok()?;
    (1..=240).contains(&fps).then_some(fps)
}

#[must_use]
pub(super) const fn screen_video_encoding(
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
) -> VideoEncoding {
    let (max_bitrate, max_framerate) = match (resolution, fps) {
        (ScreenResolution::P720, ScreenFrameRate::Fps30) => (2_500_000, 30.0),
        (ScreenResolution::P720, ScreenFrameRate::Fps60) => (4_000_000, 60.0),
        (ScreenResolution::P1080, ScreenFrameRate::Fps30) => (4_500_000, 30.0),
        (ScreenResolution::P1080, ScreenFrameRate::Fps60) => (7_500_000, 60.0),
    };
    VideoEncoding {
        max_bitrate,
        max_framerate,
    }
}

#[must_use]
pub(super) fn build_screen_video_publish_options(
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
    content_type: ScreenContentType,
    hw_h264_available: bool,
) -> TrackPublishOptions {
    let (video_codec, video_encoder) = if hw_h264_available {
        (VideoCodec::H264, VideoEncoderBackend::Hardware)
    } else {
        (VideoCodec::VP8, VideoEncoderBackend::Auto)
    };
    let degradation_preference = Some(match content_type {
        ScreenContentType::Smoothness => DegradationPreference::MaintainFramerate,
        ScreenContentType::Clarity => DegradationPreference::MaintainResolution,
    });
    TrackPublishOptions {
        source: TrackSource::Screenshare,
        simulcast: false,
        fec: FecProtection::adaptive(),
        video_codec,
        video_encoder,
        degradation_preference,
        video_encoding: Some(screen_video_encoding(resolution, fps)),
        ..Default::default()
    }
}

#[must_use]
pub(super) fn build_screen_audio_publish_options() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        dtx: false,
        red: true,
        audio_encoding: Some(AudioEncoding {
            max_bitrate: SCREEN_AUDIO_MAX_BITRATE,
        }),
        ..Default::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RepublishAction {
    Ignore,
    UpdatedSid,
    UnpublishStale(TrackSid),
}

/// Pure reconciliation of `RoomEvent::LocalTrackRepublished` (Review Focus F2).
pub(super) fn reconcile_local_track_republished(
    source: TrackSource,
    previous_sid: &TrackSid,
    new_sid: TrackSid,
    video_sid: &mut Option<TrackSid>,
    audio_sid: &mut Option<TrackSid>,
) -> RepublishAction {
    let target = match source {
        TrackSource::Screenshare => video_sid,
        TrackSource::ScreenshareAudio => audio_sid,
        _ => return RepublishAction::Ignore,
    };
    if target.as_ref() == Some(previous_sid) {
        *target = Some(new_sid);
        RepublishAction::UpdatedSid
    } else {
        RepublishAction::UnpublishStale(new_sid)
    }
}

fn truncate_utf8_chars(s: &mut String, max_chars: usize) {
    if let Some((byte_idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(byte_idx);
    }
}

fn fits_screen_sources_ipc(video: &[ScreenSourceInfo], audio: &[AudioAppSourceInfo]) -> bool {
    encode_json_line(&WorkerEvent::ScreenSourcesUpdated {
        video: video.to_vec(),
        audio: audio.to_vec(),
    })
    .is_ok()
}

/// Truncate long labels and cap window/audio lists so `ScreenSourcesUpdated` fits in
/// `MAX_IPC_LINE_BYTES`, preserving all monitors first.
#[must_use]
pub(super) fn cap_screen_sources_for_ipc(
    video: Vec<ScreenSourceInfo>,
    mut audio: Vec<AudioAppSourceInfo>,
) -> (Vec<ScreenSourceInfo>, Vec<AudioAppSourceInfo>) {
    let mut monitors = Vec::new();
    let mut others = Vec::new();
    for mut src in video {
        truncate_utf8_chars(&mut src.title, MAX_SCREEN_SOURCE_LABEL_CHARS);
        if let Some(app_name) = src.app_name.as_mut() {
            truncate_utf8_chars(app_name, MAX_SCREEN_SOURCE_LABEL_CHARS);
        }
        if src.kind == ScreenSourceKind::Monitor {
            monitors.push(src);
        } else {
            others.push(src);
        }
    }
    for app in &mut audio {
        truncate_utf8_chars(&mut app.label, MAX_SCREEN_SOURCE_LABEL_CHARS);
    }

    let monitor_count = monitors.len();
    let mut capped_video = monitors;
    capped_video.append(&mut others);

    if fits_screen_sources_ipc(&capped_video, &audio) {
        return (capped_video, audio);
    }

    if fits_screen_sources_ipc(&capped_video[..monitor_count], &audio) {
        let mut lo = monitor_count;
        let mut hi = capped_video.len();
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if fits_screen_sources_ipc(&capped_video[..mid], &audio) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        capped_video.truncate(lo);
        return (capped_video, audio);
    }

    capped_video.truncate(monitor_count);
    let mut lo = 0usize;
    let mut hi = audio.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits_screen_sources_ipc(&capped_video, &audio[..mid]) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    audio.truncate(lo);
    (capped_video, audio)
}

pub(super) fn collect_screen_sources_for_ipc() -> (
    Vec<ScreenSourceInfo>,
    Vec<AudioAppSourceInfo>,
    Option<String>,
) {
    let (video, video_err) = match list_video_sources() {
        Ok(list) => (list, None),
        Err(err) => {
            tracing::warn!("list_video_sources failed: {err}");
            (Vec::new(), Some(err.to_string()))
        }
    };
    let audio = match list_audio_app_sources() {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("list_audio_app_sources failed: {err}");
            Vec::new()
        }
    };
    let (video, audio) = cap_screen_sources_for_ipc(video, audio);
    (video, audio, video_err)
}

#[must_use]
pub(super) fn parse_peer_uuid(identity: &str) -> Option<Uuid> {
    match Uuid::parse_str(identity) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::warn!("ignoring participant with invalid UUID identity '{identity}': {err}");
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteTrackKind {
    CameraVideo,
    ScreenVideo,
    VoiceAudio,
    ScreenAudio,
}

struct RemoteTrackEntry {
    peer_id: Uuid,
    kind: RemoteTrackKind,
    cancelled: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteTrackEntry {
    fn cancel(self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(handle) = self.task {
            handle.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct RemoteTrackRegistry {
    entries: HashMap<TrackSid, RemoteTrackEntry>,
}

impl RemoteTrackRegistry {
    #[must_use]
    pub(super) fn has_active_kind(&self, peer_id: Uuid, kind: RemoteTrackKind) -> bool {
        self.entries
            .values()
            .any(|e| e.peer_id == peer_id && e.kind == kind)
    }

    #[must_use]
    pub(super) fn classify(
        &self,
        peer_id: Uuid,
        source: TrackSource,
        is_video: bool,
    ) -> Option<RemoteTrackKind> {
        match (is_video, source) {
            (true, TrackSource::Camera) => Some(RemoteTrackKind::CameraVideo),
            (true, TrackSource::Screenshare) => Some(RemoteTrackKind::ScreenVideo),
            (true, TrackSource::Unknown) => (!self
                .has_active_kind(peer_id, RemoteTrackKind::CameraVideo))
            .then_some(RemoteTrackKind::CameraVideo),
            (false, TrackSource::Microphone | TrackSource::Unknown) => {
                Some(RemoteTrackKind::VoiceAudio)
            }
            (false, TrackSource::ScreenshareAudio) => Some(RemoteTrackKind::ScreenAudio),
            _ => None,
        }
    }

    pub(super) fn register(
        &mut self,
        sid: TrackSid,
        peer_id: Uuid,
        kind: RemoteTrackKind,
        cancelled: Arc<AtomicBool>,
        task: Option<tokio::task::JoinHandle<()>>,
    ) {
        if let Some(prev) = self.entries.insert(
            sid,
            RemoteTrackEntry {
                peer_id,
                kind,
                cancelled,
                task,
            },
        ) {
            prev.cancel();
        }
    }

    pub(super) fn remove_track(
        &mut self,
        sid: &TrackSid,
        audio_state: &Arc<SharedAudioState>,
    ) -> Vec<WorkerEvent> {
        let Some(entry) = self.entries.remove(sid) else {
            return Vec::new();
        };
        let (peer_id, kind) = (entry.peer_id, entry.kind);
        entry.cancel();
        let mut events = Vec::new();
        match kind {
            RemoteTrackKind::VoiceAudio => {
                if let Ok(mut st) = audio_state.rx_mixer.lock() {
                    st.voice_queues.remove(&(peer_id, sid.clone()));
                }
            }
            RemoteTrackKind::ScreenAudio => {
                if let Ok(mut st) = audio_state.rx_mixer.lock() {
                    st.screen_audio_queues.remove(&(peer_id, sid.clone()));
                }
                if !self.has_active_kind(peer_id, RemoteTrackKind::ScreenAudio) {
                    events.push(WorkerEvent::RemoteScreenAudioChanged {
                        user_id: peer_id,
                        active: false,
                    });
                }
            }
            RemoteTrackKind::ScreenVideo
                if !self.has_active_kind(peer_id, RemoteTrackKind::ScreenVideo) =>
            {
                events.push(WorkerEvent::RemoteScreenShareChanged {
                    user_id: peer_id,
                    active: false,
                    width: 0,
                    height: 0,
                    fps: 0,
                });
            }
            RemoteTrackKind::ScreenVideo | RemoteTrackKind::CameraVideo => {}
        }
        events
    }

    pub(super) fn remove_participant(
        &mut self,
        peer_id: Uuid,
        audio_state: &Arc<SharedAudioState>,
    ) -> Vec<WorkerEvent> {
        let sids: Vec<TrackSid> = self
            .entries
            .iter()
            .filter(|(_, e)| e.peer_id == peer_id)
            .map(|(sid, _)| sid.clone())
            .collect();
        let (mut had_screen_video, mut had_screen_audio) = (false, false);
        for sid in sids {
            if let Some(entry) = self.entries.remove(&sid) {
                had_screen_video |= entry.kind == RemoteTrackKind::ScreenVideo;
                had_screen_audio |= entry.kind == RemoteTrackKind::ScreenAudio;
                entry.cancel();
            }
        }
        if let Ok(mut st) = audio_state.rx_mixer.lock() {
            st.voice_queues.retain(|(uid, _), _| *uid != peer_id);
            st.screen_audio_queues.retain(|(uid, _), _| *uid != peer_id);
        }
        let mut events = Vec::new();
        if had_screen_video {
            events.push(WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_id,
                active: false,
                width: 0,
                height: 0,
                fps: 0,
            });
        }
        if had_screen_audio {
            events.push(WorkerEvent::RemoteScreenAudioChanged {
                user_id: peer_id,
                active: false,
            });
        }
        events
    }

    pub(super) fn clear_all(&mut self, audio_state: &Arc<SharedAudioState>) {
        for (_, entry) in self.entries.drain() {
            entry.cancel();
        }
        if let Ok(mut st) = audio_state.rx_mixer.lock() {
            st.voice_queues.clear();
            st.screen_audio_queues.clear();
        }
    }
}

#[must_use]
pub(super) fn bucket_remote_fps(measured_fps: f64) -> u32 {
    if !measured_fps.is_finite() || measured_fps < 1.0 {
        return 0;
    }
    let rounded = measured_fps.round().clamp(1.0, 240.0) as u32;
    if (28..=32).contains(&rounded) {
        30
    } else if (58..=62).contains(&rounded) {
        60
    } else {
        rounded
    }
}

pub(super) struct RemoteScreenMetaTracker {
    last_dims: (u32, u32),
    last_fps: u32,
    window_start: Instant,
    window_frames: u32,
    last_fps_emit: Option<Instant>,
}

impl RemoteScreenMetaTracker {
    pub(super) fn new(nominal_fps: Option<u32>, now: Instant) -> Self {
        Self {
            last_dims: (0, 0),
            last_fps: nominal_fps.unwrap_or(0),
            window_start: now,
            window_frames: 0,
            last_fps_emit: None,
        }
    }

    pub(super) fn on_frame(
        &mut self,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Option<(u32, u32, u32)> {
        self.window_frames = self.window_frames.saturating_add(1);
        let dims_changed = (width, height) != self.last_dims;
        if dims_changed {
            self.last_dims = (width, height);
        }

        let elapsed = now.saturating_duration_since(self.window_start);
        let mut fps_changed = false;
        if elapsed >= REMOTE_FPS_EMIT_INTERVAL {
            let bucket = bucket_remote_fps(f64::from(self.window_frames) / elapsed.as_secs_f64());
            self.window_start = now;
            self.window_frames = 0;
            let throttle_ok = self
                .last_fps_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REMOTE_FPS_EMIT_INTERVAL);
            if bucket != self.last_fps && throttle_ok {
                self.last_fps = bucket;
                self.last_fps_emit = Some(now);
                fps_changed = true;
            }
        }
        (dims_changed || fps_changed).then_some((width, height, self.last_fps))
    }
}

pub(super) fn prepare_remote_rgba_for_shm(
    planes: &I420Planes<'_>,
    decode_buf: &mut Vec<u8>,
    scaled_buf: &mut Vec<u8>,
) -> Option<(u32, u32, bool)> {
    if !i420_to_abgr(planes, decode_buf) {
        return None;
    }
    if planes.width > REMOTE_SHM_MAX_WIDTH || planes.height > REMOTE_SHM_MAX_HEIGHT {
        let (dw, dh) = scale_rgba_fit(
            decode_buf,
            planes.width,
            planes.height,
            REMOTE_SHM_MAX_WIDTH,
            REMOTE_SHM_MAX_HEIGHT,
            scaled_buf,
        )?;
        Some((dw, dh, true))
    } else {
        Some((planes.width, planes.height, false))
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct ScreenGenTracker {
    current: Arc<AtomicU64>,
}

impl ScreenGenTracker {
    pub(super) fn next_gen(&mut self) -> u64 {
        self.current.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    pub(super) fn invalidate(&mut self) {
        self.current.fetch_add(1, Ordering::AcqRel);
    }

    #[must_use]
    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.current.load(Ordering::Acquire) == generation
    }

    #[must_use]
    pub(super) fn shared(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.current)
    }
}

#[derive(Default)]
pub(super) struct CaptureScratch {
    scaled_rgba: Vec<u8>,
    preview_rgba: Vec<u8>,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
}

pub(super) fn frame_interval_for_fps(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(1, 240)))
}

pub(super) fn publish_paced_screen_frame(
    frame: &CapturedVideoFrame,
    target_res: ScreenResolution,
    video_sink: &Arc<Mutex<Option<NativeVideoSource>>>,
    shm_writer: &Arc<Mutex<ShmVideoRing>>,
    scratch: &mut CaptureScratch,
    last_preview_at: &mut Option<Instant>,
    now: Instant,
) {
    let (max_w, max_h) = target_bounding_box(target_res);
    let Some((dst_w, dst_h)) = fit_even_dimensions(frame.width, frame.height, max_w, max_h) else {
        return;
    };
    let rgba_slice: &[u8] = if dst_w == frame.width && dst_h == frame.height {
        let Some(expected) = usize::try_from(frame.width)
            .ok()
            .and_then(|w| {
                usize::try_from(frame.height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        let Some(slice) = frame.rgba.get(..expected) else {
            return;
        };
        slice
    } else if scale_rgba_fit(
        &frame.rgba,
        frame.width,
        frame.height,
        max_w,
        max_h,
        &mut scratch.scaled_rgba,
    )
    .is_some()
    {
        scratch.scaled_rgba.as_slice()
    } else {
        return;
    };
    if rgba_to_i420(
        rgba_slice,
        dst_w,
        dst_h,
        &mut scratch.y_buf,
        &mut scratch.u_buf,
        &mut scratch.v_buf,
    ) {
        let mut i420 = I420Buffer::new(dst_w, dst_h);
        let (dy, du, dv) = i420.data_mut();
        let (yc, uc, vc) = (
            dy.len().min(scratch.y_buf.len()),
            du.len().min(scratch.u_buf.len()),
            dv.len().min(scratch.v_buf.len()),
        );
        dy[..yc].copy_from_slice(&scratch.y_buf[..yc]);
        du[..uc].copy_from_slice(&scratch.u_buf[..uc]);
        dv[..vc].copy_from_slice(&scratch.v_buf[..vc]);
        let vf = VideoFrame::new(VideoRotation::VideoRotation0, i420);
        if let Some(source) = video_sink.lock().ok().and_then(|g| g.clone())
            && !source.capture_frame(&vf)
        {
            tracing::debug!("NativeVideoSource::capture_frame dropped screen frame");
        }
    }

    if !last_preview_at
        .is_none_or(|prev| now.saturating_duration_since(prev) >= LOCAL_PREVIEW_MIN_INTERVAL)
    {
        return;
    }
    let preview = if dst_w <= LOCAL_PREVIEW_MAX_WIDTH && dst_h <= LOCAL_PREVIEW_MAX_HEIGHT {
        Some((dst_w, dst_h, rgba_slice))
    } else {
        scale_rgba_fit(
            rgba_slice,
            dst_w,
            dst_h,
            LOCAL_PREVIEW_MAX_WIDTH,
            LOCAL_PREVIEW_MAX_HEIGHT,
            &mut scratch.preview_rgba,
        )
        .map(|(pw, ph)| (pw, ph, scratch.preview_rgba.as_slice()))
    };
    if let Some((pw, ph, bytes)) = preview
        && let Ok(mut writer) = shm_writer.lock()
    {
        let _ = writer.write_frame(VideoSlot::LocalScreen, pw, ph, bytes);
        *last_preview_at = Some(now);
    }
}

static HW_H264_SESSION_DISABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn set_hw_h264_session_disabled(disabled: bool) {
    HW_H264_SESSION_DISABLED.store(disabled, Ordering::Release);
}

#[must_use]
pub(super) fn is_hw_h264_session_disabled() -> bool {
    HW_H264_SESSION_DISABLED.load(Ordering::Acquire)
}

fn probe_hw_h264_encoder_with(probe: impl FnOnce() -> bool) -> bool {
    if is_hw_h264_session_disabled() {
        return false;
    }
    probe()
}

#[must_use]
pub(super) fn probe_hw_h264_encoder() -> bool {
    static HAS_HW_H264: OnceLock<bool> = OnceLock::new();
    probe_hw_h264_encoder_with(|| {
        *HAS_HW_H264.get_or_init(|| {
            libwebrtc::peer_connection_factory::PeerConnectionFactory::default()
                .video_encoder_codecs(libwebrtc::rtp_sender::VideoEncoderBackend::Hardware)
                .contains(&libwebrtc::video_codec::VideoCodec::H264)
        })
    })
}

pub(super) enum ScreenInternalEvent {
    AudioUnavailable {
        generation: u64,
        reason: String,
    },
    CaptureStopped {
        generation: u64,
        reason: Option<String>,
    },
}

pub(super) fn drain_capture_audio(
    session: &mut dyn ScreenCaptureSession,
    generation: u64,
    audio_tx_slot: &Arc<Mutex<Option<mpsc::Sender<ScreenAudioPacket>>>>,
    internal_tx: &mpsc::UnboundedSender<ScreenInternalEvent>,
) -> bool {
    for _ in 0..4 {
        match session.next_audio_packet(Duration::ZERO) {
            Ok(Some(pkt)) => {
                if let Some(tx) = audio_tx_slot.lock().ok().and_then(|g| g.clone()) {
                    let _ = tx.try_send(pkt);
                }
            }
            Ok(None) => break,
            Err(ScreenCaptureError::AudioUnavailable(reason)) => {
                if let Ok(mut slot) = audio_tx_slot.lock() {
                    *slot = None;
                }
                let _ =
                    internal_tx.send(ScreenInternalEvent::AudioUnavailable { generation, reason });
                break;
            }
            Err(ScreenCaptureError::SourceClosed(reason))
            | Err(ScreenCaptureError::Failed(reason)) => {
                let _ = internal_tx.send(ScreenInternalEvent::CaptureStopped {
                    generation,
                    reason: Some(reason),
                });
                return false;
            }
        }
    }
    true
}

pub(super) fn spawn_screen_audio_pump(
    source: NativeAudioSource,
) -> (mpsc::Sender<ScreenAudioPacket>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<ScreenAudioPacket>(32);
    let task = tokio::spawn(async move {
        while let Some(pkt) = rx.recv().await {
            if pkt.samples.is_empty() {
                continue;
            }
            let frame = AudioFrame {
                data: Cow::Borrowed(&pkt.samples),
                sample_rate: if pkt.sample_rate == 0 {
                    TARGET_SAMPLE_RATE
                } else {
                    pkt.sample_rate
                },
                num_channels: 1,
                samples_per_channel: pkt.samples.len() as u32,
            };
            let _ = source.capture_frame(&frame).await;
        }
    });
    (tx, task)
}

pub(super) struct ScreenVideoPublisher {
    pub(super) _source: NativeVideoSource,
    pub(super) track: LocalVideoTrack,
    pub(super) sid: TrackSid,
}

pub(super) struct ScreenAudioPublisher {
    pub(super) _source: NativeAudioSource,
    pub(super) _track: LocalAudioTrack,
    pub(super) sid: TrackSid,
}

pub(super) trait ScreenRoomOps: Send + Sync + 'static {
    fn publish_screen_video(
        &self,
        track: LocalVideoTrack,
        opts: TrackPublishOptions,
    ) -> impl Future<Output = Result<TrackSid, String>> + Send;
    fn publish_screen_audio(
        &self,
        track: LocalAudioTrack,
        opts: TrackPublishOptions,
    ) -> impl Future<Output = Result<TrackSid, String>> + Send;
    fn unpublish_track(&self, sid: &TrackSid) -> impl Future<Output = Result<(), String>> + Send;
}

impl ScreenRoomOps for Room {
    async fn publish_screen_video(
        &self,
        track: LocalVideoTrack,
        opts: TrackPublishOptions,
    ) -> Result<TrackSid, String> {
        self.local_participant()
            .publish_track(LocalTrack::Video(track), opts)
            .await
            .map(|p| p.sid())
            .map_err(|e| format!("failed to publish screen video track: {e}"))
    }

    async fn publish_screen_audio(
        &self,
        track: LocalAudioTrack,
        opts: TrackPublishOptions,
    ) -> Result<TrackSid, String> {
        self.local_participant()
            .publish_track(LocalTrack::Audio(track), opts)
            .await
            .map(|p| p.sid())
            .map_err(|e| format!("failed to publish screen audio track: {e}"))
    }

    async fn unpublish_track(&self, sid: &TrackSid) -> Result<(), String> {
        self.local_participant()
            .unpublish_track(sid)
            .await
            .map(|_| ())
            .map_err(|e| format!("failed to unpublish track {sid}: {e}"))
    }
}

pub(super) fn spawn_unpublish_tracks<R: ScreenRoomOps>(
    room: Arc<R>,
    video_sid: Option<TrackSid>,
    audio_sid: Option<TrackSid>,
) {
    if video_sid.is_none() && audio_sid.is_none() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if let Some(sid) = video_sid {
                let _ = room.unpublish_track(&sid).await;
            }
            if let Some(sid) = audio_sid {
                let _ = room.unpublish_track(&sid).await;
            }
        });
    }
}

pub(super) struct PendingPublishGuard<R: ScreenRoomOps> {
    room: Arc<R>,
    pub(super) video_sid: Option<TrackSid>,
    pub(super) audio_sid: Option<TrackSid>,
}

impl<R: ScreenRoomOps> PendingPublishGuard<R> {
    pub(super) fn new(room: Arc<R>) -> Self {
        Self {
            room,
            video_sid: None,
            audio_sid: None,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.video_sid = None;
        self.audio_sid = None;
    }
}

impl<R: ScreenRoomOps> Drop for PendingPublishGuard<R> {
    fn drop(&mut self) {
        spawn_unpublish_tracks(
            Arc::clone(&self.room),
            self.video_sid.take(),
            self.audio_sid.take(),
        );
    }
}

pub(super) async fn publish_screen_video_with_fallback<R: ScreenRoomOps>(
    room: &R,
    source: NativeVideoSource,
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
    content_type: ScreenContentType,
    hw_h264_available: bool,
) -> Result<ScreenVideoPublisher, String> {
    let use_hw_h264 = hw_h264_available && !is_hw_h264_session_disabled();
    let name = screen_track_name(resolution, fps);
    let opts = build_screen_video_publish_options(resolution, fps, content_type, use_hw_h264);
    let track = LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source.clone()));
    match room.publish_screen_video(track.clone(), opts).await {
        Ok(sid) => Ok(ScreenVideoPublisher {
            _source: source,
            track,
            sid,
        }),
        Err(first_err) if use_hw_h264 => {
            set_hw_h264_session_disabled(true);
            tracing::warn!(
                "HW H264 screen publish failed ({first_err}); disabling HW H264 for this session and falling back to VP8 + Auto"
            );
            let fb_opts = build_screen_video_publish_options(resolution, fps, content_type, false);
            let fb_track =
                LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source.clone()));
            let sid = room.publish_screen_video(fb_track.clone(), fb_opts).await?;
            Ok(ScreenVideoPublisher {
                _source: source,
                track: fb_track,
                sid,
            })
        }
        Err(err) => Err(err),
    }
}

pub(super) async fn publish_screen_audio<R: ScreenRoomOps>(
    room: &R,
) -> Result<(ScreenAudioPublisher, NativeAudioSource), String> {
    let audio_source =
        NativeAudioSource::new(AudioSourceOptions::default(), TARGET_SAMPLE_RATE, 1, 100);
    let local_audio = LocalAudioTrack::create_audio_track(
        "screen-audio",
        RtcAudioSource::Native(audio_source.clone()),
    );
    let sid = room
        .publish_screen_audio(local_audio.clone(), build_screen_audio_publish_options())
        .await?;
    Ok((
        ScreenAudioPublisher {
            _source: audio_source.clone(),
            _track: local_audio,
            sid,
        },
        audio_source,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::traits::VoiceMode;
    use std::collections::VecDeque;

    fn sid(s: &str) -> TrackSid {
        TrackSid::try_from(s.to_string()).expect("valid TrackSid")
    }

    #[test]
    fn track_sid_routing_isolates_camera_screen_voice_and_screen_audio() {
        let peer_id = Uuid::new_v4();
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let mut reg = RemoteTrackRegistry::default();
        assert_eq!(parse_peer_uuid("not-a-uuid"), None);
        assert_eq!(parse_peer_uuid(&peer_id.to_string()), Some(peer_id));

        assert_eq!(
            reg.classify(peer_id, TrackSource::Unknown, true),
            Some(RemoteTrackKind::CameraVideo)
        );
        let (cam, vox, saud, sv1, sv2) = (
            sid("TR_CAM1"),
            sid("TR_VOX1"),
            sid("TR_SAUD1"),
            sid("TR_SVID1"),
            sid("TR_SVID2"),
        );
        let new_flag = || Arc::new(AtomicBool::new(false));
        reg.register(
            cam.clone(),
            peer_id,
            RemoteTrackKind::CameraVideo,
            new_flag(),
            None,
        );
        assert_eq!(reg.classify(peer_id, TrackSource::Unknown, true), None);
        reg.register(
            vox.clone(),
            peer_id,
            RemoteTrackKind::VoiceAudio,
            new_flag(),
            None,
        );
        reg.register(
            saud.clone(),
            peer_id,
            RemoteTrackKind::ScreenAudio,
            new_flag(),
            None,
        );
        reg.register(
            sv1.clone(),
            peer_id,
            RemoteTrackKind::ScreenVideo,
            new_flag(),
            None,
        );
        reg.register(
            sv2.clone(),
            peer_id,
            RemoteTrackKind::ScreenVideo,
            new_flag(),
            None,
        );
        {
            let mut st = audio_state.rx_mixer.lock().unwrap();
            st.voice_queues.insert(
                (peer_id, vox.clone()),
                super::super::audio_io::PeerAudioQueue::from_samples(VecDeque::from(vec![
                    100_i16;
                    8
                ])),
            );
            st.screen_audio_queues.insert(
                (peer_id, saud.clone()),
                super::super::audio_io::PeerAudioQueue::from_samples(VecDeque::from(vec![
                    200_i16;
                    8
                ])),
            );
        }

        assert!(reg.remove_track(&cam, &audio_state).is_empty());
        assert!(reg.remove_track(&sv1, &audio_state).is_empty());
        assert_eq!(
            reg.remove_track(&sv2, &audio_state),
            vec![WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_id,
                active: false,
                width: 0,
                height: 0,
                fps: 0,
            }]
        );
        assert!(
            audio_state
                .rx_mixer
                .lock()
                .unwrap()
                .voice_queues
                .contains_key(&(peer_id, vox))
        );
        assert_eq!(
            reg.remove_participant(peer_id, &audio_state),
            vec![WorkerEvent::RemoteScreenAudioChanged {
                user_id: peer_id,
                active: false,
            }]
        );
        assert!(audio_state.rx_mixer.lock().unwrap().voice_queues.is_empty());
        assert!(
            audio_state
                .rx_mixer
                .lock()
                .unwrap()
                .screen_audio_queues
                .is_empty()
        );

        let t0 = Instant::now();
        let mut tracker = RemoteScreenMetaTracker::new(Some(60), t0);
        assert_eq!(tracker.on_frame(1280, 720, t0), Some((1280, 720, 60)));
        assert_eq!(
            tracker.on_frame(1280, 720, t0 + Duration::from_secs(1)),
            None
        );
        for i in 0_u32..57 {
            let _ = tracker.on_frame(
                1280,
                720,
                t0 + Duration::from_millis(1_000 + u64::from(i) * 15),
            );
        }
        assert_eq!(
            tracker.on_frame(1280, 720, t0 + Duration::from_secs(2)),
            Some((1280, 720, 30))
        );

        let (src_w, src_h) = (2560_u32, 1440_u32);
        let y = vec![128_u8; (src_w * src_h) as usize];
        let u = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
        let v = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
        let planes = I420Planes {
            width: src_w,
            height: src_h,
            y: &y,
            stride_y: src_w as usize,
            u: &u,
            stride_u: (src_w / 2) as usize,
            v: &v,
            stride_v: (src_w / 2) as usize,
        };
        let (mut dec, mut scaled) = (Vec::new(), Vec::new());
        let (ow, oh, used_scaled) = prepare_remote_rgba_for_shm(&planes, &mut dec, &mut scaled)
            .expect("2560x1440 downscale");
        assert_eq!((ow, oh, used_scaled), (1920, 1080, true));
        assert_eq!(scaled.len(), 1920 * 1080 * 4);
    }

    #[test]
    fn remote_track_registry_sets_cancelled_on_replace_remove_participant_and_clear() {
        let peer_a = Uuid::new_v4();
        let peer_b = Uuid::new_v4();
        let audio_state = Arc::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
            1.0,
            1.0,
            true,
        ));
        let mut reg = RemoteTrackRegistry::default();

        // 1. Replacement in register() cancels previous entry, leaves new active.
        let c_replaced = Arc::new(AtomicBool::new(false));
        let c_replacement = Arc::new(AtomicBool::new(false));
        reg.register(
            sid("TR_DUP"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_replaced),
            None,
        );
        reg.register(
            sid("TR_DUP"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_replacement),
            None,
        );
        assert!(c_replaced.load(Ordering::Acquire));
        assert!(!c_replacement.load(Ordering::Acquire));

        // 2. remove_track() cancels the removed entry.
        let _ = reg.remove_track(&sid("TR_DUP"), &audio_state);
        assert!(c_replacement.load(Ordering::Acquire));

        // 3. remove_participant() cancels all entries for that peer, leaves others active.
        let c_peer_a_vid = Arc::new(AtomicBool::new(false));
        let c_peer_a_aud = Arc::new(AtomicBool::new(false));
        let c_peer_b_vid = Arc::new(AtomicBool::new(false));
        reg.register(
            sid("TR_A_VID"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_peer_a_vid),
            None,
        );
        reg.register(
            sid("TR_A_AUD"),
            peer_a,
            RemoteTrackKind::ScreenAudio,
            Arc::clone(&c_peer_a_aud),
            None,
        );
        reg.register(
            sid("TR_B_VID"),
            peer_b,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_peer_b_vid),
            None,
        );
        let _ = reg.remove_participant(peer_a, &audio_state);
        assert!(c_peer_a_vid.load(Ordering::Acquire));
        assert!(c_peer_a_aud.load(Ordering::Acquire));
        assert!(!c_peer_b_vid.load(Ordering::Acquire));

        // 4. clear_all() cancels remaining entries.
        reg.clear_all(&audio_state);
        assert!(c_peer_b_vid.load(Ordering::Acquire));
    }

    #[test]
    fn local_track_republished_filters_by_source_and_checks_video_audio_sid_independently() {
        use RepublishAction::{Ignore, UnpublishStale, UpdatedSid};
        use TrackSource::{Camera, Microphone, Screenshare, ScreenshareAudio};
        let (mut vid, mut aud) = (Some(sid("TR_VID1")), Some(sid("TR_AUD1")));
        for (src, prev, next, exp, ev, ea) in [
            (Camera, "TR_CAM1", "TR_CAM2", Ignore, "TR_VID1", "TR_AUD1"),
            (
                Microphone, "TR_MIC1", "TR_MIC2", Ignore, "TR_VID1", "TR_AUD1",
            ),
            (
                ScreenshareAudio,
                "TR_AUD1",
                "TR_AUD2",
                UpdatedSid,
                "TR_VID1",
                "TR_AUD2",
            ),
            (
                Screenshare,
                "TR_VID1",
                "TR_VID2",
                UpdatedSid,
                "TR_VID2",
                "TR_AUD2",
            ),
        ] {
            let act =
                reconcile_local_track_republished(src, &sid(prev), sid(next), &mut vid, &mut aud);
            assert_eq!(
                (act, vid.clone(), aud.clone()),
                (exp, Some(sid(ev)), Some(sid(ea)))
            );
        }
        let s1 = sid("TR_VID_STALE");
        assert_eq!(
            reconcile_local_track_republished(
                Screenshare,
                &sid("TR_VID1"),
                s1.clone(),
                &mut vid,
                &mut aud
            ),
            UnpublishStale(s1)
        );
        aud = None;
        let s2 = sid("TR_AUD_STALE");
        assert_eq!(
            reconcile_local_track_republished(
                ScreenshareAudio,
                &sid("TR_AUD2"),
                s2.clone(),
                &mut vid,
                &mut aud
            ),
            UnpublishStale(s2)
        );
    }

    #[test]
    fn cap_screen_sources_for_ipc_caps_over_300_windows_and_keeps_all_monitors() {
        use rudis_rtc::ipc::MAX_IPC_LINE_BYTES;

        let long_utf8 = "Окно🔥".repeat(80);
        let mut video = Vec::new();
        for i in 0..100 {
            video.push(ScreenSourceInfo {
                id: format!("win-before-{i}"),
                kind: ScreenSourceKind::Window,
                title: format!("{long_utf8}-{i}"),
                app_name: Some(long_utf8.clone()),
                pid: Some(1000 + i),
                width: 1920,
                height: 1080,
                is_primary: false,
            });
        }
        for m in 0..3 {
            video.push(ScreenSourceInfo {
                id: format!("mon-{m}"),
                kind: ScreenSourceKind::Monitor,
                title: format!("Монитор-{m}-{long_utf8}"),
                app_name: None,
                pid: None,
                width: 2560,
                height: 1440,
                is_primary: m == 0,
            });
        }
        for i in 100..350 {
            video.push(ScreenSourceInfo {
                id: format!("win-after-{i}"),
                kind: ScreenSourceKind::Window,
                title: format!("{long_utf8}-{i}"),
                app_name: Some(long_utf8.clone()),
                pid: Some(1000 + i),
                width: 1920,
                height: 1080,
                is_primary: false,
            });
        }
        let audio: Vec<AudioAppSourceInfo> = (0..40)
            .map(|i| AudioAppSourceInfo {
                id: format!("aud-{i}"),
                pid: Some(2000 + i),
                stream_id: Some(format!("stream-{i}")),
                label: format!("Аудио-{i}-{long_utf8}"),
            })
            .collect();

        let (capped_video, capped_audio) = cap_screen_sources_for_ipc(video, audio);
        let encoded = encode_json_line(&WorkerEvent::ScreenSourcesUpdated {
            video: capped_video.clone(),
            audio: capped_audio.clone(),
        })
        .expect("capped ScreenSourcesUpdated must fit MAX_IPC_LINE_BYTES");
        assert!(encoded.len() <= MAX_IPC_LINE_BYTES);
        assert!(capped_video.len() < 353);
        assert!(capped_video.len() > 3);
        assert_eq!(
            capped_video[..3]
                .iter()
                .map(|s| (s.id.as_str(), s.kind))
                .collect::<Vec<_>>(),
            vec![
                ("mon-0", ScreenSourceKind::Monitor),
                ("mon-1", ScreenSourceKind::Monitor),
                ("mon-2", ScreenSourceKind::Monitor),
            ]
        );
        assert!(
            capped_video
                .iter()
                .all(|s| s.title.chars().count() <= MAX_SCREEN_SOURCE_LABEL_CHARS)
        );
        assert!(
            capped_audio
                .iter()
                .all(|a| a.label.chars().count() <= MAX_SCREEN_SOURCE_LABEL_CHARS)
        );

        // Extreme case: audio list alone exceeds IPC limit -> windows dropped, audio trimmed, monitors kept.
        let monitors_only: Vec<ScreenSourceInfo> = (0..2)
            .map(|m| ScreenSourceInfo {
                id: format!("mon-{m}"),
                kind: ScreenSourceKind::Monitor,
                title: format!("Monitor {m}"),
                app_name: None,
                pid: None,
                width: 1920,
                height: 1080,
                is_primary: m == 0,
            })
            .collect();
        let huge_audio: Vec<AudioAppSourceInfo> = (0..600)
            .map(|i| AudioAppSourceInfo {
                id: format!("aud-huge-{i}"),
                pid: Some(3000 + i),
                stream_id: Some(format!("stream-huge-{i}")),
                label: format!("App-{i}-{long_utf8}"),
            })
            .collect();
        let (v2, a2) = cap_screen_sources_for_ipc(monitors_only, huge_audio);
        let encoded2 = encode_json_line(&WorkerEvent::ScreenSourcesUpdated {
            video: v2.clone(),
            audio: a2.clone(),
        })
        .expect("audio-capped ScreenSourcesUpdated must fit MAX_IPC_LINE_BYTES");
        assert!(encoded2.len() <= MAX_IPC_LINE_BYTES);
        assert_eq!(v2.len(), 2);
        assert!(a2.len() < 600);
    }

    #[test]
    fn screen_publish_options_match_spec_presets_and_flexfec() {
        use DegradationPreference::{MaintainFramerate, MaintainResolution};
        use ScreenContentType::{Clarity, Smoothness};
        use ScreenFrameRate::{Fps30, Fps60};
        use ScreenResolution::{P720, P1080};
        use VideoCodec::{H264, VP8};
        use VideoEncoderBackend::{Auto, Hardware};
        let cases = [
            (
                P720,
                Fps30,
                Smoothness,
                true,
                "screen:720p30",
                2_500_000_u64,
                30.0_f64,
            ),
            (P720, Fps60, Clarity, true, "screen:720p60", 4_000_000, 60.0),
            (
                P1080,
                Fps30,
                Clarity,
                false,
                "screen:1080p30",
                4_500_000,
                30.0,
            ),
            (
                P1080,
                Fps60,
                Smoothness,
                false,
                "screen:1080p60",
                7_500_000,
                60.0,
            ),
        ];
        for (res, fps, content, hw, name_exp, br, fr) in cases {
            let name = screen_track_name(res, fps);
            assert_eq!(name, name_exp);
            assert_eq!(
                parse_screen_track_nominal_fps(name),
                Some(screen_fps_value(fps))
            );
            let opts = build_screen_video_publish_options(res, fps, content, hw);
            assert_eq!(opts.source, TrackSource::Screenshare);
            assert!(!opts.simulcast && opts.fec == FecProtection::adaptive());
            let exp_enc = if hw { (H264, Hardware) } else { (VP8, Auto) };
            let exp_deg = if content == Clarity {
                MaintainResolution
            } else {
                MaintainFramerate
            };
            assert_eq!((opts.video_codec, opts.video_encoder), exp_enc);
            assert_eq!(opts.degradation_preference, Some(exp_deg));
            let enc = opts.video_encoding.expect("video_encoding");
            assert_eq!(enc.max_bitrate, br);
            assert!((enc.max_framerate - fr).abs() < 1e-6);
        }
        for bad in ["camera", "screen:720p0", "screen:720p999"] {
            assert_eq!(parse_screen_track_nominal_fps(bad), None);
        }
        let audio = build_screen_audio_publish_options();
        assert_eq!(audio.source, TrackSource::ScreenshareAudio);
        assert!(!audio.dtx && audio.red);
        assert_eq!(audio.audio_encoding.unwrap().max_bitrate, 96_000);
    }

    #[test]
    fn bucket_remote_fps_reports_honest_fps_with_soft_snap() {
        assert_eq!(bucket_remote_fps(15.0), 15);
        assert_eq!(bucket_remote_fps(21.0), 21);
        assert_eq!(bucket_remote_fps(22.4), 22);
        assert_eq!(bucket_remote_fps(28.0), 30);
        assert_eq!(bucket_remote_fps(29.0), 30);
        assert_eq!(bucket_remote_fps(32.0), 30);
        assert_eq!(bucket_remote_fps(33.0), 33);
        assert_eq!(bucket_remote_fps(58.5), 60);
        assert_eq!(bucket_remote_fps(62.0), 60);
        assert_eq!(bucket_remote_fps(63.0), 63);
        assert_eq!(bucket_remote_fps(0.5), 0);
        assert_eq!(bucket_remote_fps(-5.0), 0);
        assert_eq!(bucket_remote_fps(f64::NAN), 0);
        assert_eq!(bucket_remote_fps(f64::INFINITY), 0);
        assert_eq!(bucket_remote_fps(f64::NEG_INFINITY), 0);
        assert_eq!(bucket_remote_fps(300.0), 240);
    }

    static TEST_HW_H264_LOCK: Mutex<()> = Mutex::new(());

    struct MockScreenPublishRoom {
        fail_hw_h264: bool,
        calls: Mutex<Vec<(VideoCodec, VideoEncoderBackend)>>,
    }

    impl MockScreenPublishRoom {
        fn new(fail_hw_h264: bool) -> Self {
            Self {
                fail_hw_h264,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn recorded_calls(&self) -> Vec<(VideoCodec, VideoEncoderBackend)> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl ScreenRoomOps for MockScreenPublishRoom {
        async fn publish_screen_video(
            &self,
            _track: LocalVideoTrack,
            opts: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            self.calls
                .lock()
                .expect("calls lock")
                .push((opts.video_codec, opts.video_encoder));
            if self.fail_hw_h264
                && opts.video_codec == VideoCodec::H264
                && opts.video_encoder == VideoEncoderBackend::Hardware
            {
                return Err("mock HW H264 encoder init failed".to_string());
            }
            Ok(sid("TR_SCREEN_OK"))
        }

        async fn publish_screen_audio(
            &self,
            _track: LocalAudioTrack,
            _opts: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            Ok(sid("TR_SCREEN_AUD"))
        }

        async fn unpublish_track(&self, _sid: &TrackSid) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn hw_h264_publish_failure_sets_session_disabled_and_falls_back_to_vp8() {
        let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
        set_hw_h264_session_disabled(false);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let room = MockScreenPublishRoom::new(true);
        let result = rt.block_on(async {
            let source = NativeVideoSource::new(
                livekit::webrtc::video_source::VideoResolution {
                    width: 1280,
                    height: 720,
                },
                true,
            );
            publish_screen_video_with_fallback(
                &room,
                source,
                ScreenResolution::P1080,
                ScreenFrameRate::Fps30,
                ScreenContentType::Clarity,
                true,
            )
            .await
        });
        let disabled_after = is_hw_h264_session_disabled();
        set_hw_h264_session_disabled(false);

        assert!(result.is_ok(), "fallback publish to VP8 must succeed");
        assert!(
            disabled_after,
            "HW H264 publish failure must set HW_H264_SESSION_DISABLED"
        );
        assert_eq!(
            room.recorded_calls(),
            vec![
                (VideoCodec::H264, VideoEncoderBackend::Hardware),
                (VideoCodec::VP8, VideoEncoderBackend::Auto),
            ]
        );
    }

    #[test]
    fn hw_h264_session_disabled_skips_hw_on_subsequent_publish() {
        let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
        set_hw_h264_session_disabled(true);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let room = MockScreenPublishRoom::new(true);
        let result = rt.block_on(async {
            let source = NativeVideoSource::new(
                livekit::webrtc::video_source::VideoResolution {
                    width: 1280,
                    height: 720,
                },
                true,
            );
            publish_screen_video_with_fallback(
                &room,
                source,
                ScreenResolution::P720,
                ScreenFrameRate::Fps60,
                ScreenContentType::Smoothness,
                true,
            )
            .await
        });
        set_hw_h264_session_disabled(false);

        assert!(
            result.is_ok(),
            "publish with session-disabled HW must succeed"
        );
        assert_eq!(
            room.recorded_calls(),
            vec![(VideoCodec::VP8, VideoEncoderBackend::Auto)]
        );
    }

    #[test]
    fn hw_h264_manual_disable_flag_overrides_probe() {
        let _guard = TEST_HW_H264_LOCK.lock().expect("hw_h264 test lock");
        set_hw_h264_session_disabled(false);
        assert!(probe_hw_h264_encoder_with(|| true));
        assert!(!probe_hw_h264_encoder_with(|| false));

        set_hw_h264_session_disabled(true);
        assert!(!probe_hw_h264_encoder_with(|| true));
        assert!(!probe_hw_h264_encoder());

        set_hw_h264_session_disabled(false);
        assert!(probe_hw_h264_encoder_with(|| true));
    }
}
