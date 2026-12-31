//! Screen-share capture lifecycle, LiveKit video/audio publication, `UpdateScreenShare`
//! orchestration, `LocalTrackRepublished` reconciliation, and `TrackSid`-indexed remote
//! track routing for `rudis-media-worker`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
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
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use rudis_core::traits::{
    MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
    ScreenShareConfig, VideoSlot,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::TARGET_SAMPLE_RATE;
use rudis_rtc::ipc::{ShmVideoRing, WorkerEvent};
use rudis_rtc::screen_capture::{
    CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession, i420_to_abgr,
    is_portal_cancelled_error, open_capture_session, rgba_to_i420, scale_rgba_fit,
    target_bounding_box,
};
use rudis_rtc::video::{DropOldestFrameQueue, I420Planes};

use super::SharedAudioState;

const LOCAL_PREVIEW_MAX_WIDTH: u32 = 1280;
const LOCAL_PREVIEW_MAX_HEIGHT: u32 = 720;
const LOCAL_PREVIEW_MIN_INTERVAL: Duration = Duration::from_micros(33_333);
const REMOTE_SHM_MAX_WIDTH: u32 = 1920;
const REMOTE_SHM_MAX_HEIGHT: u32 = 1080;
const REMOTE_FPS_EMIT_INTERVAL: Duration = Duration::from_secs(2);
const SCREEN_FRAME_QUEUE_DEPTH: usize = 2;
const SCREEN_AUDIO_MAX_BITRATE: u64 = 96_000;
const CAPTURE_CTRL_TIMEOUT: Duration = Duration::from_secs(5);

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
pub(super) fn probe_hw_h264_encoder() -> bool {
    static HAS_HW_H264: OnceLock<bool> = OnceLock::new();
    *HAS_HW_H264.get_or_init(|| {
        libwebrtc::peer_connection_factory::PeerConnectionFactory::default()
            .video_encoder_codecs(libwebrtc::rtp_sender::VideoEncoderBackend::Hardware)
            .contains(&libwebrtc::video_codec::VideoCodec::H264)
    })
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

#[derive(Clone, Debug, Default)]
pub(super) struct ScreenGenTracker {
    current: u64,
}

impl ScreenGenTracker {
    pub(super) fn next_gen(&mut self) -> u64 {
        self.current = self.current.wrapping_add(1);
        self.current
    }

    pub(super) fn invalidate(&mut self) {
        self.current = self.current.wrapping_add(1);
    }

    #[must_use]
    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.current == generation
    }
}

pub(super) struct ScreenStartOutcome {
    pub(super) generation: u64,
    pub(super) config: ScreenShareConfig,
    pub(super) result: Result<Box<dyn ScreenCaptureSession>, MediaEngineError>,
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

enum CaptureControlMsg {
    UpdateVideo {
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        reply: std::sync::mpsc::SyncSender<Result<(), String>>,
    },
    UpdateAudio {
        audio_mode: ScreenAudioMode,
        reply: std::sync::mpsc::SyncSender<Result<(bool, Option<String>), String>>,
    },
}

#[derive(Default)]
struct CaptureScratch {
    scaled_rgba: Vec<u8>,
    preview_rgba: Vec<u8>,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
}

/// Live OS capture session decoupled from LiveKit publishers for in-place parameter updates.
pub(super) struct CaptureSession {
    stop_flag: Arc<AtomicBool>,
    video_sink: Arc<Mutex<Option<NativeVideoSource>>>,
    audio_tx_slot: Arc<Mutex<Option<mpsc::Sender<ScreenAudioPacket>>>>,
    ctrl_tx: std::sync::mpsc::Sender<CaptureControlMsg>,
    capture_thread: Option<JoinHandle<()>>,
    audio_pump_task: Option<tokio::task::JoinHandle<()>>,
}

impl CaptureSession {
    pub(super) fn start(
        mut session: Box<dyn ScreenCaptureSession>,
        config: &ScreenShareConfig,
        generation: u64,
        video_source: NativeVideoSource,
        audio_source: Option<NativeAudioSource>,
        shm_writer: Arc<Mutex<ShmVideoRing>>,
        internal_tx: mpsc::UnboundedSender<ScreenInternalEvent>,
    ) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let video_sink = Arc::new(Mutex::new(Some(video_source)));
        let (audio_tx_slot, audio_pump_task) = match audio_source {
            Some(src) => {
                let (tx, task) = spawn_screen_audio_pump(src);
                (Arc::new(Mutex::new(Some(tx))), Some(task))
            }
            None => (Arc::new(Mutex::new(None)), None),
        };
        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<CaptureControlMsg>();

        let stop_for_thread = Arc::clone(&stop_flag);
        let video_sink_t = Arc::clone(&video_sink);
        let audio_tx_t = Arc::clone(&audio_tx_slot);
        let mut target_res = config.resolution;
        let mut target_fps = screen_fps_value(config.fps);

        let capture_thread = thread::Builder::new()
            .name("rudis-worker-screen-cap".to_string())
            .spawn(move || {
                let mut queue: DropOldestFrameQueue<CapturedVideoFrame> =
                    DropOldestFrameQueue::new(SCREEN_FRAME_QUEUE_DEPTH);
                let mut scratch = CaptureScratch::default();
                let mut pace_interval = frame_interval_for_fps(target_fps);
                let mut next_pace_at = Instant::now();
                let mut last_preview_at: Option<Instant> = None;

                while !stop_for_thread.load(Ordering::Acquire) {
                    while let Ok(msg) = ctrl_rx.try_recv() {
                        match msg {
                            CaptureControlMsg::UpdateVideo {
                                resolution,
                                fps,
                                content_type,
                                reply,
                            } => {
                                let res = session
                                    .update_video_params(resolution, fps, content_type)
                                    .map_err(|e| e.to_string());
                                if res.is_ok() {
                                    target_res = resolution;
                                    target_fps = screen_fps_value(fps);
                                    pace_interval = frame_interval_for_fps(target_fps);
                                    next_pace_at = Instant::now();
                                }
                                let _ = reply.send(res);
                            }
                            CaptureControlMsg::UpdateAudio { audio_mode, reply } => {
                                let res = session
                                    .update_audio_mode(audio_mode)
                                    .map(|active| (active, session.take_audio_unavailable_reason()))
                                    .map_err(|e| e.to_string());
                                let _ = reply.send(res);
                            }
                        }
                    }

                    match session.next_video_frame(Duration::from_millis(2)) {
                        Ok(Some(frame)) => {
                            let _ = queue.push(frame);
                        }
                        Ok(None) => {}
                        Err(ScreenCaptureError::SourceClosed(reason))
                        | Err(ScreenCaptureError::Failed(reason)) => {
                            let _ = internal_tx.send(ScreenInternalEvent::CaptureStopped {
                                generation,
                                reason: Some(reason),
                            });
                            break;
                        }
                        Err(ScreenCaptureError::AudioUnavailable(reason)) => {
                            if let Ok(mut slot) = audio_tx_t.lock() {
                                *slot = None;
                            }
                            let _ = internal_tx
                                .send(ScreenInternalEvent::AudioUnavailable { generation, reason });
                        }
                    }

                    let now = Instant::now();
                    if now >= next_pace_at
                        && let Some(frame) = queue.pop()
                    {
                        next_pace_at = if now.saturating_duration_since(next_pace_at)
                            > pace_interval.saturating_mul(2)
                        {
                            now + pace_interval
                        } else {
                            next_pace_at + pace_interval
                        };
                        publish_paced_screen_frame(
                            &frame,
                            target_res,
                            &video_sink_t,
                            &shm_writer,
                            &mut scratch,
                            &mut last_preview_at,
                            now,
                        );
                    }

                    if session.is_audio_active()
                        && !drain_capture_audio(
                            &mut *session,
                            generation,
                            &audio_tx_t,
                            &internal_tx,
                        )
                    {
                        stop_for_thread.store(true, Ordering::Release);
                        break;
                    }
                }
                session.stop();
            })
            .map_err(|err| format!("failed to spawn screen capture thread: {err}"))?;

        Ok(Self {
            stop_flag,
            video_sink,
            audio_tx_slot,
            ctrl_tx,
            capture_thread: Some(capture_thread),
            audio_pump_task,
        })
    }

    pub(super) fn set_video_sink(&self, sink: Option<NativeVideoSource>) {
        if let Ok(mut guard) = self.video_sink.lock() {
            *guard = sink;
        }
    }

    pub(super) fn set_audio_sink(&mut self, sink: Option<NativeAudioSource>) {
        if let Ok(mut guard) = self.audio_tx_slot.lock() {
            *guard = None;
        }
        if let Some(task) = self.audio_pump_task.take() {
            task.abort();
        }
        if let Some(source) = sink {
            let (tx, task) = spawn_screen_audio_pump(source);
            if let Ok(mut guard) = self.audio_tx_slot.lock() {
                *guard = Some(tx);
            }
            self.audio_pump_task = Some(task);
        }
    }

    async fn send_ctrl<T: Send + 'static>(
        &self,
        build: impl FnOnce(std::sync::mpsc::SyncSender<Result<T, String>>) -> CaptureControlMsg,
        timeout_msg: &'static str,
    ) -> Result<T, String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.ctrl_tx
            .send(build(reply_tx))
            .map_err(|_| "screen capture thread is no longer running".to_string())?;
        tokio::task::spawn_blocking(move || {
            reply_rx
                .recv_timeout(CAPTURE_CTRL_TIMEOUT)
                .map_err(|_| timeout_msg.to_string())?
        })
        .await
        .map_err(|err| format!("capture control task failed: {err}"))?
    }

    pub(super) async fn update_video_params(
        &self,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
    ) -> Result<(), String> {
        self.send_ctrl(
            |reply| CaptureControlMsg::UpdateVideo {
                resolution,
                fps,
                content_type,
                reply,
            },
            "timed out updating screen capture video parameters",
        )
        .await
    }

    pub(super) async fn update_audio_mode(
        &self,
        audio_mode: ScreenAudioMode,
    ) -> Result<(bool, Option<String>), String> {
        self.send_ctrl(
            |reply| CaptureControlMsg::UpdateAudio { audio_mode, reply },
            "timed out updating screen capture audio mode",
        )
        .await
    }

    fn detach_sinks_and_signal_stop(&mut self) -> Option<JoinHandle<()>> {
        self.stop_flag.store(true, Ordering::Release);
        self.set_video_sink(None);
        self.set_audio_sink(None);
        self.capture_thread.take()
    }

    pub(super) async fn stop(&mut self) {
        if let Some(handle) = self.detach_sinks_and_signal_stop() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if let Some(handle) = self.detach_sinks_and_signal_stop() {
            let _ = handle.join();
        }
    }
}

fn publish_paced_screen_frame(
    frame: &CapturedVideoFrame,
    target_res: ScreenResolution,
    video_sink: &Arc<Mutex<Option<NativeVideoSource>>>,
    shm_writer: &Arc<Mutex<ShmVideoRing>>,
    scratch: &mut CaptureScratch,
    last_preview_at: &mut Option<Instant>,
    now: Instant,
) {
    let (max_w, max_h) = target_bounding_box(target_res);
    let Some((dst_w, dst_h)) = scale_rgba_fit(
        &frame.rgba,
        frame.width,
        frame.height,
        max_w,
        max_h,
        &mut scratch.scaled_rgba,
    ) else {
        return;
    };
    if rgba_to_i420(
        &scratch.scaled_rgba,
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
        Some((dst_w, dst_h, scratch.scaled_rgba.as_slice()))
    } else {
        scale_rgba_fit(
            &scratch.scaled_rgba,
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

fn drain_capture_audio(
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

fn frame_interval_for_fps(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(1, 240)))
}

fn spawn_screen_audio_pump(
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

pub(super) struct ActiveScreenShare {
    pub(super) generation: u64,
    pub(super) config: ScreenShareConfig,
    pub(super) capture: CaptureSession,
    pub(super) video: ScreenVideoPublisher,
    pub(super) audio: Option<ScreenAudioPublisher>,
}

pub(super) trait ScreenRoomOps {
    fn publish_screen_video(
        &self,
        track: LocalVideoTrack,
        opts: TrackPublishOptions,
    ) -> impl Future<Output = Result<TrackSid, String>>;
    fn publish_screen_audio(
        &self,
        track: LocalAudioTrack,
        opts: TrackPublishOptions,
    ) -> impl Future<Output = Result<TrackSid, String>>;
    fn unpublish_track(&self, sid: &TrackSid) -> impl Future<Output = Result<(), String>>;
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

#[derive(Default)]
pub(super) struct ScreenShareManager {
    pub(super) gen_tracker: ScreenGenTracker,
    pub(super) active: Option<ActiveScreenShare>,
}

impl ScreenShareManager {
    pub(super) fn has_active_share(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn video_track(&self) -> Option<&LocalVideoTrack> {
        self.active.as_ref().map(|s| &s.video.track)
    }

    pub(super) fn begin_start(
        &mut self,
        config: ScreenShareConfig,
        start_tx: mpsc::UnboundedSender<ScreenStartOutcome>,
    ) -> u64 {
        let generation = self.gen_tracker.next_gen();
        let cfg = config.clone();
        tokio::task::spawn_blocking(move || {
            let result = open_capture_session(&cfg);
            let _ = start_tx.send(ScreenStartOutcome {
                generation,
                config,
                result,
            });
        });
        generation
    }

    pub(super) async fn complete_start<R: ScreenRoomOps>(
        &mut self,
        outcome: ScreenStartOutcome,
        room: Option<&R>,
        disconnected: bool,
        shm_writer: Arc<Mutex<ShmVideoRing>>,
        internal_tx: mpsc::UnboundedSender<ScreenInternalEvent>,
        hw_h264_available: bool,
    ) -> Vec<WorkerEvent> {
        let Some(room) =
            room.filter(|_| !disconnected && self.gen_tracker.is_current(outcome.generation))
        else {
            if let Ok(mut session) = outcome.result {
                let _ = tokio::task::spawn_blocking(move || session.stop()).await;
            }
            return Vec::new();
        };
        let mut session = match outcome.result {
            Ok(session) => session,
            Err(err) => {
                let reason = (!is_portal_cancelled_error(&err)).then(|| err.to_string());
                return vec![WorkerEvent::ScreenShareStopped { reason }];
            }
        };

        let _ = self.stop_active(Some(room)).await;
        let mut events = Vec::new();
        let config = outcome.config;
        let (width, height) = target_bounding_box(config.resolution);
        let fps = screen_fps_value(config.fps);
        let is_screencast = matches!(config.content_type, ScreenContentType::Clarity);
        let video_source = NativeVideoSource::new(VideoResolution { width, height }, is_screencast);

        let video_pub = match publish_screen_video_with_fallback(
            room,
            video_source.clone(),
            config.resolution,
            config.fps,
            config.content_type,
            hw_h264_available,
        )
        .await
        {
            Ok(p) => p,
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || session.stop()).await;
                return vec![WorkerEvent::ScreenShareStopped { reason: Some(err) }];
            }
        };

        let (mut audio_pub, mut audio_src) = (None, None);
        if session.is_audio_active() {
            match publish_screen_audio(room).await {
                Ok((p, s)) => {
                    audio_pub = Some(p);
                    audio_src = Some(s);
                }
                Err(err) => events.push(WorkerEvent::ScreenAudioUnavailable { reason: err }),
            }
        }
        if let Some(reason) = session.take_audio_unavailable_reason() {
            events.push(WorkerEvent::ScreenAudioUnavailable { reason });
        }

        let capture = match CaptureSession::start(
            session,
            &config,
            outcome.generation,
            video_source,
            audio_src,
            shm_writer,
            internal_tx,
        ) {
            Ok(cap) => cap,
            Err(err) => {
                let _ = room.unpublish_track(&video_pub.sid).await;
                if let Some(audio) = audio_pub {
                    let _ = room.unpublish_track(&audio.sid).await;
                }
                return vec![WorkerEvent::ScreenShareStopped { reason: Some(err) }];
            }
        };

        let audio_active = audio_pub.is_some();
        self.active = Some(ActiveScreenShare {
            generation: outcome.generation,
            config,
            capture,
            video: video_pub,
            audio: audio_pub,
        });
        events.push(WorkerEvent::ScreenShareStarted {
            width,
            height,
            fps,
            audio_active,
        });
        events
    }

    /// Update quality/content/audio parameters on the fly without restarting [`CaptureSession`].
    /// Review Focus F1: if video republish fails, stops capture AND unpublishes `screen_audio_sid`.
    pub(super) async fn update_active<R: ScreenRoomOps>(
        &mut self,
        room: &R,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
        hw_h264_available: bool,
    ) -> Vec<WorkerEvent> {
        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        let video_changed = resolution != active.config.resolution
            || fps != active.config.fps
            || content_type != active.config.content_type;
        let audio_changed = audio_mode != active.config.audio_mode;
        let mut events = Vec::new();

        if video_changed {
            active.capture.set_video_sink(None);
            let old_video_sid = active.video.sid.clone();
            let _ = room.unpublish_track(&old_video_sid).await;

            if let Err(err) = active
                .capture
                .update_video_params(resolution, fps, content_type)
                .await
            {
                self.teardown_failed_update(room).await;
                return vec![WorkerEvent::ScreenShareStopped { reason: Some(err) }];
            }

            let (width, height) = target_bounding_box(resolution);
            let is_screencast = matches!(content_type, ScreenContentType::Clarity);
            let new_source =
                NativeVideoSource::new(VideoResolution { width, height }, is_screencast);
            match publish_screen_video_with_fallback(
                room,
                new_source.clone(),
                resolution,
                fps,
                content_type,
                hw_h264_available,
            )
            .await
            {
                Ok(new_pub) => {
                    active.video = new_pub;
                    active.capture.set_video_sink(Some(new_source));
                    active.config.resolution = resolution;
                    active.config.fps = fps;
                    active.config.content_type = content_type;
                }
                Err(err) => {
                    self.teardown_failed_update(room).await;
                    return vec![WorkerEvent::ScreenShareStopped { reason: Some(err) }];
                }
            }
        }

        if audio_changed && let Some(active) = self.active.as_mut() {
            active.capture.set_audio_sink(None);
            if let Some(old_audio) = active.audio.take() {
                let _ = room.unpublish_track(&old_audio.sid).await;
            }
            active.config.audio_mode = audio_mode.clone();
            match active.capture.update_audio_mode(audio_mode).await {
                Ok((audio_active, unavailable_reason)) => {
                    if audio_active {
                        match publish_screen_audio(room).await {
                            Ok((audio_pub, audio_src)) => {
                                active.capture.set_audio_sink(Some(audio_src));
                                active.audio = Some(audio_pub);
                            }
                            Err(err) => {
                                events.push(WorkerEvent::ScreenAudioUnavailable { reason: err });
                            }
                        }
                    }
                    if let Some(reason) = unavailable_reason {
                        events.push(WorkerEvent::ScreenAudioUnavailable { reason });
                    }
                }
                Err(err) => events.push(WorkerEvent::ScreenAudioUnavailable { reason: err }),
            }
        }

        if let Some(active) = self.active.as_ref() {
            let (width, height) = target_bounding_box(active.config.resolution);
            events.push(WorkerEvent::ScreenShareUpdated {
                width,
                height,
                fps: screen_fps_value(active.config.fps),
                audio_active: active.audio.is_some(),
            });
        }
        events
    }

    async fn teardown_failed_update<R: ScreenRoomOps>(&mut self, room: &R) {
        self.gen_tracker.invalidate();
        if let Some(mut active) = self.active.take() {
            active.capture.stop().await;
            if let Some(audio) = active.audio.take() {
                let _ = room.unpublish_track(&audio.sid).await;
            }
        }
    }

    pub(super) async fn handle_internal_event<R: ScreenRoomOps>(
        &mut self,
        room: Option<&R>,
        event: ScreenInternalEvent,
    ) -> Vec<WorkerEvent> {
        match event {
            ScreenInternalEvent::AudioUnavailable { generation, reason } => {
                let Some(active) = self.active.as_mut().filter(|a| a.generation == generation)
                else {
                    return Vec::new();
                };
                active.capture.set_audio_sink(None);
                if let Some(audio) = active.audio.take()
                    && let Some(room) = room
                {
                    let _ = room.unpublish_track(&audio.sid).await;
                }
                let (width, height) = target_bounding_box(active.config.resolution);
                vec![
                    WorkerEvent::ScreenAudioUnavailable { reason },
                    WorkerEvent::ScreenShareUpdated {
                        width,
                        height,
                        fps: screen_fps_value(active.config.fps),
                        audio_active: false,
                    },
                ]
            }
            ScreenInternalEvent::CaptureStopped { generation, reason } => {
                if self
                    .active
                    .as_ref()
                    .is_none_or(|a| a.generation != generation)
                {
                    return Vec::new();
                }
                let _ = self.stop_active(room).await;
                vec![WorkerEvent::ScreenShareStopped { reason }]
            }
        }
    }

    pub(super) async fn stop_active<R: ScreenRoomOps>(&mut self, room: Option<&R>) -> bool {
        self.gen_tracker.invalidate();
        let Some(mut active) = self.active.take() else {
            return false;
        };
        active.capture.stop().await;
        if let Some(room) = room {
            let _ = room.unpublish_track(&active.video.sid).await;
            if let Some(audio) = active.audio.take() {
                let _ = room.unpublish_track(&audio.sid).await;
            }
        }
        true
    }

    pub(super) fn handle_local_track_republished(
        &mut self,
        source: TrackSource,
        previous_sid: &TrackSid,
        new_sid: TrackSid,
    ) -> RepublishAction {
        let mut video_sid = self.active.as_ref().map(|a| a.video.sid.clone());
        let mut audio_sid = self
            .active
            .as_ref()
            .and_then(|a| a.audio.as_ref().map(|au| au.sid.clone()));
        let action = reconcile_local_track_republished(
            source,
            previous_sid,
            new_sid,
            &mut video_sid,
            &mut audio_sid,
        );
        if action == RepublishAction::UpdatedSid
            && let Some(active) = self.active.as_mut()
        {
            if let Some(v) = video_sid {
                active.video.sid = v;
            }
            if let (Some(a), Some(au)) = (audio_sid, active.audio.as_mut()) {
                au.sid = a;
            }
        }
        action
    }
}

async fn publish_screen_video_with_fallback<R: ScreenRoomOps>(
    room: &R,
    source: NativeVideoSource,
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
    content_type: ScreenContentType,
    hw_h264_available: bool,
) -> Result<ScreenVideoPublisher, String> {
    let name = screen_track_name(resolution, fps);
    let opts = build_screen_video_publish_options(resolution, fps, content_type, hw_h264_available);
    let track = LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source.clone()));
    match room.publish_screen_video(track.clone(), opts).await {
        Ok(sid) => Ok(ScreenVideoPublisher {
            _source: source,
            track,
            sid,
        }),
        Err(first_err) if hw_h264_available => {
            tracing::warn!(
                "HW H264 screen publish failed ({first_err}); falling back to VP8 + Auto"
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

async fn publish_screen_audio<R: ScreenRoomOps>(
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
    task: Option<tokio::task::JoinHandle<()>>,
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
        task: Option<tokio::task::JoinHandle<()>>,
    ) {
        if let Some(prev) = self.entries.insert(
            sid,
            RemoteTrackEntry {
                peer_id,
                kind,
                task,
            },
        ) && let Some(handle) = prev.task
        {
            handle.abort();
        }
    }

    pub(super) fn remove_track(
        &mut self,
        sid: &TrackSid,
        audio_state: &Arc<Mutex<SharedAudioState>>,
    ) -> Vec<WorkerEvent> {
        let Some(entry) = self.entries.remove(sid) else {
            return Vec::new();
        };
        if let Some(handle) = entry.task {
            handle.abort();
        }
        let mut events = Vec::new();
        match entry.kind {
            RemoteTrackKind::VoiceAudio => {
                if let Ok(mut st) = audio_state.lock() {
                    st.voice_queues.remove(&(entry.peer_id, sid.clone()));
                }
            }
            RemoteTrackKind::ScreenAudio => {
                if let Ok(mut st) = audio_state.lock() {
                    st.screen_audio_queues.remove(&(entry.peer_id, sid.clone()));
                }
                if !self.has_active_kind(entry.peer_id, RemoteTrackKind::ScreenAudio) {
                    events.push(WorkerEvent::RemoteScreenAudioChanged {
                        user_id: entry.peer_id,
                        active: false,
                    });
                }
            }
            RemoteTrackKind::ScreenVideo
                if !self.has_active_kind(entry.peer_id, RemoteTrackKind::ScreenVideo) =>
            {
                events.push(WorkerEvent::RemoteScreenShareChanged {
                    user_id: entry.peer_id,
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
        audio_state: &Arc<Mutex<SharedAudioState>>,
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
                if let Some(handle) = entry.task {
                    handle.abort();
                }
                had_screen_video |= entry.kind == RemoteTrackKind::ScreenVideo;
                had_screen_audio |= entry.kind == RemoteTrackKind::ScreenAudio;
            }
        }
        if let Ok(mut st) = audio_state.lock() {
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

    pub(super) fn clear_all(&mut self, audio_state: &Arc<Mutex<SharedAudioState>>) {
        for (_, entry) in self.entries.drain() {
            if let Some(handle) = entry.task {
                handle.abort();
            }
        }
        if let Ok(mut st) = audio_state.lock() {
            st.voice_queues.clear();
            st.screen_audio_queues.clear();
        }
    }
}

#[must_use]
pub(super) fn bucket_remote_fps(measured_fps: f64) -> u32 {
    if !measured_fps.is_finite() || measured_fps < 22.5 {
        15
    } else if measured_fps < 45.0 {
        30
    } else {
        60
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

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::traits::{ScreenSourceKind, VoiceMode};
    use rudis_rtc::ipc::SYNTHETIC_SCREEN_ID;
    use rudis_rtc::screen_capture::SYNTHETIC_SCREEN_AUDIO_FAIL_ID;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    fn sid(s: &str) -> TrackSid {
        TrackSid::try_from(s.to_string()).expect("valid TrackSid")
    }

    fn test_rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime")
    }

    fn temp_shm() -> (std::path::PathBuf, Arc<Mutex<ShmVideoRing>>) {
        let path = std::env::temp_dir().join(format!("rudis-t9-{}.shm", Uuid::new_v4()));
        let ring = ShmVideoRing::create(path.clone(), 4, 1920 * 1080 * 4).expect("create shm");
        (path, Arc::new(Mutex::new(ring)))
    }

    fn test_cfg(
        source_id: &str,
        source_kind: ScreenSourceKind,
        audio_mode: ScreenAudioMode,
    ) -> ScreenShareConfig {
        ScreenShareConfig {
            source_id: source_id.to_string(),
            source_kind,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode,
        }
    }

    struct MockRoomOps {
        next_vid: AtomicUsize,
        next_aud: AtomicUsize,
        fail_video_after: Option<usize>,
        published_videos: Mutex<Vec<TrackSid>>,
        published_audios: Mutex<Vec<TrackSid>>,
        unpublished: Mutex<Vec<TrackSid>>,
    }

    impl MockRoomOps {
        fn new(fail_video_after: Option<usize>) -> Self {
            Self {
                next_vid: AtomicUsize::new(1),
                next_aud: AtomicUsize::new(1),
                fail_video_after,
                published_videos: Mutex::new(Vec::new()),
                published_audios: Mutex::new(Vec::new()),
                unpublished: Mutex::new(Vec::new()),
            }
        }
    }

    impl ScreenRoomOps for MockRoomOps {
        async fn publish_screen_video(
            &self,
            _: LocalVideoTrack,
            _: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            let n = self.next_vid.fetch_add(1, Ordering::SeqCst);
            if self.fail_video_after.is_some_and(|limit| n > limit) {
                return Err("mock video publish failure".to_string());
            }
            let s = sid(&format!("TR_VID{n}"));
            self.published_videos.lock().unwrap().push(s.clone());
            Ok(s)
        }

        async fn publish_screen_audio(
            &self,
            _: LocalAudioTrack,
            _: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            let n = self.next_aud.fetch_add(1, Ordering::SeqCst);
            let s = sid(&format!("TR_AUD{n}"));
            self.published_audios.lock().unwrap().push(s.clone());
            Ok(s)
        }

        async fn unpublish_track(&self, s: &TrackSid) -> Result<(), String> {
            self.unpublished.lock().unwrap().push(s.clone());
            Ok(())
        }
    }

    #[test]
    fn screen_publish_options_match_spec_presets_and_flexfec() {
        let cases = [
            (
                ScreenResolution::P720,
                ScreenFrameRate::Fps30,
                ScreenContentType::Smoothness,
                true,
                "screen:720p30",
                2_500_000_u64,
                30.0_f64,
                VideoCodec::H264,
                VideoEncoderBackend::Hardware,
                DegradationPreference::MaintainFramerate,
            ),
            (
                ScreenResolution::P720,
                ScreenFrameRate::Fps60,
                ScreenContentType::Clarity,
                true,
                "screen:720p60",
                4_000_000_u64,
                60.0_f64,
                VideoCodec::H264,
                VideoEncoderBackend::Hardware,
                DegradationPreference::MaintainResolution,
            ),
            (
                ScreenResolution::P1080,
                ScreenFrameRate::Fps30,
                ScreenContentType::Clarity,
                false,
                "screen:1080p30",
                4_500_000_u64,
                30.0_f64,
                VideoCodec::VP8,
                VideoEncoderBackend::Auto,
                DegradationPreference::MaintainResolution,
            ),
            (
                ScreenResolution::P1080,
                ScreenFrameRate::Fps60,
                ScreenContentType::Smoothness,
                false,
                "screen:1080p60",
                7_500_000_u64,
                60.0_f64,
                VideoCodec::VP8,
                VideoEncoderBackend::Auto,
                DegradationPreference::MaintainFramerate,
            ),
        ];

        for (res, fps, content, hw, name_exp, br, fr, codec, backend, deg) in cases {
            let name = screen_track_name(res, fps);
            assert_eq!(name, name_exp);
            assert_eq!(
                parse_screen_track_nominal_fps(name),
                Some(screen_fps_value(fps))
            );
            let opts = build_screen_video_publish_options(res, fps, content, hw);
            assert_eq!(opts.source, TrackSource::Screenshare);
            assert!(!opts.simulcast && opts.fec == FecProtection::adaptive());
            assert_eq!((opts.video_codec, opts.video_encoder), (codec, backend));
            assert_eq!(opts.degradation_preference, Some(deg));
            let enc = opts.video_encoding.expect("video_encoding");
            assert_eq!(enc.max_bitrate, br);
            assert!((enc.max_framerate - fr).abs() < 1e-6);
        }

        assert_eq!(parse_screen_track_nominal_fps("camera"), None);
        assert_eq!(parse_screen_track_nominal_fps("screen:720p0"), None);
        assert_eq!(parse_screen_track_nominal_fps("screen:720p999"), None);
        let audio = build_screen_audio_publish_options();
        assert_eq!(audio.source, TrackSource::ScreenshareAudio);
        assert!(!audio.dtx && audio.red);
        assert_eq!(audio.audio_encoding.unwrap().max_bitrate, 96_000);
    }

    #[test]
    fn update_screen_share_publish_error_tears_down_video_and_audio() {
        test_rt().block_on(async {
            let (shm_path, shm_writer) = temp_shm();
            let (internal_tx, _rx) = mpsc::unbounded_channel();
            let room = MockRoomOps::new(Some(1));
            let mut mgr = ScreenShareManager::default();
            let config = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let generation = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&config).expect("open synthetic");
            let started = mgr
                .complete_start(
                    ScreenStartOutcome {
                        generation,
                        config,
                        result: Ok(session),
                    },
                    Some(&room),
                    false,
                    Arc::clone(&shm_writer),
                    internal_tx,
                    false,
                )
                .await;
            assert!(matches!(
                started.last(),
                Some(WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                })
            ));
            let old_vid = mgr.active.as_ref().unwrap().video.sid.clone();
            let old_aud = mgr
                .active
                .as_ref()
                .unwrap()
                .audio
                .as_ref()
                .unwrap()
                .sid
                .clone();

            let events = mgr
                .update_active(
                    &room,
                    ScreenResolution::P1080,
                    ScreenFrameRate::Fps60,
                    ScreenContentType::Clarity,
                    ScreenAudioMode::System,
                    false,
                )
                .await;
            assert!(!mgr.has_active_share());
            assert!(matches!(
                events.as_slice(),
                [WorkerEvent::ScreenShareStopped { reason: Some(_) }]
            ));
            let unpub = room.unpublished.lock().unwrap();
            assert!(unpub.contains(&old_vid) && unpub.contains(&old_aud));
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn local_track_republished_filters_by_source_and_checks_video_audio_sid_independently() {
        let (mut vid, mut aud) = (Some(sid("TR_VID1")), Some(sid("TR_AUD1")));
        for (src, prev, next) in [
            (TrackSource::Camera, "TR_CAM1", "TR_CAM2"),
            (TrackSource::Microphone, "TR_MIC1", "TR_MIC2"),
        ] {
            assert_eq!(
                reconcile_local_track_republished(src, &sid(prev), sid(next), &mut vid, &mut aud),
                RepublishAction::Ignore
            );
        }
        assert_eq!(
            reconcile_local_track_republished(
                TrackSource::ScreenshareAudio,
                &sid("TR_AUD1"),
                sid("TR_AUD2"),
                &mut vid,
                &mut aud
            ),
            RepublishAction::UpdatedSid
        );
        assert_eq!(
            (vid.clone(), aud.clone()),
            (Some(sid("TR_VID1")), Some(sid("TR_AUD2")))
        );
        assert_eq!(
            reconcile_local_track_republished(
                TrackSource::Screenshare,
                &sid("TR_VID1"),
                sid("TR_VID2"),
                &mut vid,
                &mut aud
            ),
            RepublishAction::UpdatedSid
        );
        assert_eq!(
            (vid.clone(), aud.clone()),
            (Some(sid("TR_VID2")), Some(sid("TR_AUD2")))
        );
        assert_eq!(
            reconcile_local_track_republished(
                TrackSource::Screenshare,
                &sid("TR_VID1"),
                sid("TR_VID_STALE"),
                &mut vid,
                &mut aud
            ),
            RepublishAction::UnpublishStale(sid("TR_VID_STALE"))
        );
        aud = None;
        assert_eq!(
            reconcile_local_track_republished(
                TrackSource::ScreenshareAudio,
                &sid("TR_AUD2"),
                sid("TR_AUD_STALE"),
                &mut vid,
                &mut aud
            ),
            RepublishAction::UnpublishStale(sid("TR_AUD_STALE"))
        );
    }

    #[test]
    fn track_sid_routing_isolates_camera_screen_voice_and_screen_audio() {
        let peer_id = Uuid::new_v4();
        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
        )));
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
        reg.register(cam.clone(), peer_id, RemoteTrackKind::CameraVideo, None);
        assert_eq!(reg.classify(peer_id, TrackSource::Unknown, true), None);
        reg.register(vox.clone(), peer_id, RemoteTrackKind::VoiceAudio, None);
        reg.register(saud.clone(), peer_id, RemoteTrackKind::ScreenAudio, None);
        reg.register(sv1.clone(), peer_id, RemoteTrackKind::ScreenVideo, None);
        reg.register(sv2.clone(), peer_id, RemoteTrackKind::ScreenVideo, None);
        {
            let mut st = audio_state.lock().unwrap();
            st.voice_queues
                .insert((peer_id, vox.clone()), VecDeque::from(vec![100_i16; 8]));
            st.screen_audio_queues
                .insert((peer_id, saud.clone()), VecDeque::from(vec![200_i16; 8]));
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
        assert!(audio_state.lock().unwrap().voice_queues.is_empty());
        assert!(audio_state.lock().unwrap().screen_audio_queues.is_empty());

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
    fn screen_gen_stale_async_outcome_drops_without_publishing() {
        test_rt().block_on(async {
            let (shm_path, shm_writer) = temp_shm();
            let (internal_tx, _rx) = mpsc::unbounded_channel();
            let room = MockRoomOps::new(None);
            let mut mgr = ScreenShareManager::default();
            let config = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::None,
            );
            let stale_gen = mgr.gen_tracker.next_gen();
            mgr.gen_tracker.invalidate();
            let session = open_capture_session(&config).expect("open synthetic");
            let events = mgr
                .complete_start(
                    ScreenStartOutcome {
                        generation: stale_gen,
                        config,
                        result: Ok(session),
                    },
                    Some(&room),
                    false,
                    shm_writer,
                    internal_tx,
                    false,
                )
                .await;
            assert!(events.is_empty() && !mgr.has_active_share());
            assert!(room.published_videos.lock().unwrap().is_empty());
            assert!(room.published_audios.lock().unwrap().is_empty());
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn screen_audio_unavailable_keeps_video_active_without_system_fallback() {
        test_rt().block_on(async {
            let (shm_path, shm_writer) = temp_shm();
            let (internal_tx, _rx) = mpsc::unbounded_channel();
            let room = MockRoomOps::new(None);
            let mut mgr = ScreenShareManager::default();
            let config = test_cfg(
                SYNTHETIC_SCREEN_AUDIO_FAIL_ID,
                ScreenSourceKind::Window,
                ScreenAudioMode::Application {
                    pid: Some(42),
                    stream_id: None,
                    label: Some("Game".to_string()),
                },
            );
            let generation = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&config).expect("open audio-fail synthetic");
            let events = mgr
                .complete_start(
                    ScreenStartOutcome {
                        generation,
                        config,
                        result: Ok(session),
                    },
                    Some(&room),
                    false,
                    shm_writer,
                    internal_tx,
                    false,
                )
                .await;
            assert!(mgr.has_active_share() && mgr.active.as_ref().unwrap().audio.is_none());
            assert_eq!(room.published_videos.lock().unwrap().len(), 1);
            assert!(room.published_audios.lock().unwrap().is_empty());
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, WorkerEvent::ScreenAudioUnavailable { .. }))
            );
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: false,
                    ..
                }
            )));
            let _ = mgr.stop_active(Some(&room)).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }
}
