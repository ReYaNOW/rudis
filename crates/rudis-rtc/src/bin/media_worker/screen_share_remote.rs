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
use rudis_proto::models::EffectiveNetworkMode;
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::TARGET_SAMPLE_RATE;
use rudis_rtc::ipc::{ShmVideoRing, WorkerEvent, encode_json_line};
use rudis_rtc::screen_capture::{
    CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
    fit_even_dimensions, i420_to_abgr, list_audio_app_sources, list_video_sources, scale_rgba_fit,
    target_bounding_box,
};
use rudis_rtc::video::I420Planes;

use super::SharedAudioState;
use super::lowbw_data::TileEncoderHook;

const LOCAL_PREVIEW_MAX_WIDTH: u32 = 1280;
const LOCAL_PREVIEW_MAX_HEIGHT: u32 = 720;
const LOCAL_PREVIEW_MIN_INTERVAL: Duration = Duration::from_micros(33_333);
const REMOTE_SHM_MAX_WIDTH: u32 = 1920;
const REMOTE_SHM_MAX_HEIGHT: u32 = 1080;
const REMOTE_FPS_EMIT_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SCREEN_SOURCE_LABEL_CHARS: usize = 160;
const SCREEN_AUDIO_MAX_BITRATE_NORMAL: u64 = 96_000;
const SCREEN_AUDIO_MAX_BITRATE_SURVIVAL: u64 = 16_000;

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
pub(super) fn build_screen_audio_publish_options(
    mode: EffectiveNetworkMode,
) -> TrackPublishOptions {
    let (max_bitrate, dtx, red) = match mode {
        EffectiveNetworkMode::Normal => (SCREEN_AUDIO_MAX_BITRATE_NORMAL, false, true),
        EffectiveNetworkMode::Survival => (SCREEN_AUDIO_MAX_BITRATE_SURVIVAL, true, false),
    };
    TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        dtx,
        red,
        audio_encoding: Some(AudioEncoding { max_bitrate }),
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
    last_preview_at: Option<Instant>,
}

fn rgba_to_i420_into_buffer(rgba: &[u8], width: u32, height: u32) -> Option<I420Buffer> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return None;
    }
    let w = usize::try_from(width).ok()?;
    let h = usize::try_from(height).ok()?;
    let expected_rgba = w.checked_mul(h)?.checked_mul(4)?;
    let src = rgba.get(..expected_rgba)?;
    let w_i32 = i32::try_from(width).ok()?;
    let h_i32 = i32::try_from(height).ok()?;
    let src_stride = width.checked_mul(4)?;

    let cw = w / 2;
    let ch = h / 2;
    let mut i420 = I420Buffer::new(width, height);
    let (stride_y, stride_u, stride_v) = i420.strides();
    let sy = usize::try_from(stride_y).ok()?;
    let su = usize::try_from(stride_u).ok()?;
    let sv = usize::try_from(stride_v).ok()?;
    if sy < w || su < cw || sv < cw {
        return None;
    }
    let y_req = sy.checked_mul(h)?;
    let u_req = su.checked_mul(ch)?;
    let v_req = sv.checked_mul(ch)?;
    let (dst_y, dst_u, dst_v) = i420.data_mut();
    if dst_y.len() < y_req || dst_u.len() < u_req || dst_v.len() < v_req {
        return None;
    }

    libwebrtc::native::yuv_helper::abgr_to_i420(
        src, src_stride, dst_y, stride_y, dst_u, stride_u, dst_v, stride_v, w_i32, h_i32,
    );
    Some(i420)
}

pub(super) fn frame_interval_for_fps(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(1, 240)))
}

pub(super) fn publish_paced_screen_frame(
    frame: &CapturedVideoFrame,
    target_res: ScreenResolution,
    video_sink: &Arc<Mutex<Option<NativeVideoSource>>>,
    shm_writer: &Arc<Mutex<ShmVideoRing>>,
    tile_encoder: Option<&TileEncoderHook>,
    scratch: &mut CaptureScratch,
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
    // Branch into TileEncoder BEFORE rgba_to_i420 only when at least one Survival
    // subscriber is active (single atomic load -> zero overhead on Normal).
    if let Some(hook) = tile_encoder
        && hook.has_subscribers()
    {
        hook.push_frame_rgba(rgba_slice, dst_w, dst_h, now);
    }
    if let Some(i420) = rgba_to_i420_into_buffer(rgba_slice, dst_w, dst_h) {
        let vf = VideoFrame::new(VideoRotation::VideoRotation0, i420);
        if let Some(source) = video_sink.lock().ok().and_then(|g| g.clone())
            && !source.capture_frame(&vf)
        {
            tracing::debug!("NativeVideoSource::capture_frame dropped screen frame");
        }
    }

    if scratch
        .last_preview_at
        .is_some_and(|prev| now.saturating_duration_since(prev) < LOCAL_PREVIEW_MIN_INTERVAL)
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
        scratch.last_preview_at = Some(now);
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
    pub(super) source: NativeAudioSource,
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

pub(super) async fn publish_screen_audio_with_source<R: ScreenRoomOps>(
    room: &R,
    audio_source: NativeAudioSource,
    mode: EffectiveNetworkMode,
) -> Result<ScreenAudioPublisher, String> {
    let local_audio = LocalAudioTrack::create_audio_track(
        "screen-audio",
        RtcAudioSource::Native(audio_source.clone()),
    );
    let sid = room
        .publish_screen_audio(
            local_audio.clone(),
            build_screen_audio_publish_options(mode),
        )
        .await?;
    Ok(ScreenAudioPublisher {
        source: audio_source,
        _track: local_audio,
        sid,
    })
}

pub(super) async fn publish_screen_audio<R: ScreenRoomOps>(
    room: &R,
    mode: EffectiveNetworkMode,
) -> Result<(ScreenAudioPublisher, NativeAudioSource), String> {
    let audio_source =
        NativeAudioSource::new(AudioSourceOptions::default(), TARGET_SAMPLE_RATE, 1, 100);
    let publisher = publish_screen_audio_with_source(room, audio_source.clone(), mode).await?;
    Ok((publisher, audio_source))
}

#[cfg(test)]
#[path = "screen_share_remote_tests.rs"]
mod tests;
