//! Screen-share capture lifecycle, LiveKit video/audio publication, `UpdateScreenShare`
//! orchestration, and `LocalTrackRepublished` reconciliation for `rudis-media-worker`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use livekit::id::TrackSid;
use livekit::prelude::{LocalVideoTrack, TrackSource};
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::video_source::VideoResolution;
use livekit::webrtc::video_source::native::NativeVideoSource;
use rudis_core::traits::{
    MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
    ScreenShareConfig,
};
use rudis_proto::models::EffectiveNetworkMode;
use tokio::sync::mpsc;

use rudis_rtc::ipc::{ShmVideoRing, WorkerEvent};
use rudis_rtc::screen_capture::{
    CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
    is_portal_cancelled_error, open_capture_session, target_bounding_box,
};
use rudis_rtc::video::DropOldestFrameQueue;

use super::lowbw_data::TileEncoderHook;
use super::screen_share_remote::{
    CaptureScratch, PendingPublishGuard, RepublishAction, ScreenAudioPublisher, ScreenGenTracker,
    ScreenRoomOps, ScreenVideoPublisher, drain_capture_audio, frame_interval_for_fps,
    publish_paced_screen_frame, publish_screen_audio, publish_screen_audio_with_source,
    publish_screen_video_with_fallback, reconcile_local_track_republished, screen_fps_value,
    spawn_screen_audio_pump, spawn_unpublish_tracks,
};
pub(super) use super::screen_share_remote::{ScreenInternalEvent, probe_hw_h264_encoder};

const SCREEN_FRAME_QUEUE_DEPTH: usize = 2;
const CAPTURE_CTRL_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct ScreenStartOutcome {
    pub(super) generation: u64,
    pub(super) config: ScreenShareConfig,
    pub(super) result: Result<Box<dyn ScreenCaptureSession>, MediaEngineError>,
}

pub(super) struct ScreenUpdateParams {
    pub(super) resolution: ScreenResolution,
    pub(super) fps: ScreenFrameRate,
    pub(super) content_type: ScreenContentType,
    pub(super) audio_mode: ScreenAudioMode,
}

pub(super) struct ScreenUpdateOutcome {
    pub(super) generation: u64,
    pub(super) resolution: ScreenResolution,
    pub(super) fps: ScreenFrameRate,
    pub(super) content_type: ScreenContentType,
    pub(super) audio_mode: ScreenAudioMode,
    pub(super) video_changed: bool,
    pub(super) audio_changed: bool,
    pub(super) video_error: Option<String>,
    pub(super) new_video: Option<(ScreenVideoPublisher, NativeVideoSource)>,
    pub(super) unpublished_video_sid: Option<TrackSid>,
    pub(super) unpublished_audio_sid: Option<TrackSid>,
    pub(super) new_audio: Option<(ScreenAudioPublisher, NativeAudioSource)>,
    pub(super) audio_unavailable_reasons: Vec<String>,
}

impl ScreenUpdateOutcome {
    fn video_failed(
        generation: u64,
        params: ScreenUpdateParams,
        err: String,
        unpublished_video_sid: Option<TrackSid>,
        unpublished_audio_sid: Option<TrackSid>,
    ) -> Self {
        Self {
            generation,
            resolution: params.resolution,
            fps: params.fps,
            content_type: params.content_type,
            audio_mode: params.audio_mode,
            video_changed: true,
            audio_changed: false,
            video_error: Some(err),
            new_video: None,
            unpublished_video_sid,
            unpublished_audio_sid,
            new_audio: None,
            audio_unavailable_reasons: Vec::new(),
        }
    }
}

fn clear_slot<T>(slot: &Mutex<Option<T>>) {
    if let Ok(mut guard) = slot.lock() {
        *guard = None;
    }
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

/// Live OS capture session decoupled from LiveKit publishers for in-place parameter updates.
pub(super) struct CaptureSession {
    stop_flag: Arc<AtomicBool>,
    video_sink: Arc<Mutex<Option<NativeVideoSource>>>,
    audio_tx_slot: Arc<Mutex<Option<mpsc::Sender<ScreenAudioPacket>>>>,
    ctrl_tx: std::sync::mpsc::Sender<CaptureControlMsg>,
    capture_thread: Option<JoinHandle<()>>,
    audio_pump_task: Option<tokio::task::JoinHandle<()>>,
}

pub(super) struct CaptureSessionOutputs {
    pub(super) video_source: NativeVideoSource,
    pub(super) audio_source: Option<NativeAudioSource>,
    pub(super) shm_writer: Arc<Mutex<ShmVideoRing>>,
    pub(super) tile_encoder: Option<TileEncoderHook>,
    pub(super) internal_tx: mpsc::UnboundedSender<ScreenInternalEvent>,
}

/// Drain `queue` to the newest buffered frame, returning `(latest_frame, skipped_count)`.
fn pop_latest_frame<T>(queue: &mut DropOldestFrameQueue<T>) -> Option<(T, u64)> {
    let mut latest = queue.pop()?;
    let mut skipped = 0_u64;
    while let Some(newer) = queue.pop() {
        latest = newer;
        skipped = skipped.saturating_add(1);
    }
    Some((latest, skipped))
}

impl CaptureSession {
    pub(super) fn start(
        mut session: Box<dyn ScreenCaptureSession>,
        config: &ScreenShareConfig,
        generation: u64,
        outputs: CaptureSessionOutputs,
    ) -> Result<Self, String> {
        let CaptureSessionOutputs {
            video_source,
            audio_source,
            shm_writer,
            tile_encoder,
            internal_tx,
        } = outputs;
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
                        && let Some((frame, skipped)) = pop_latest_frame(&mut queue)
                    {
                        if skipped > 0 {
                            tracing::trace!(
                                skipped,
                                "screen capture queue drained stale buffered frames to latest"
                            );
                        }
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
                            tile_encoder.as_ref(),
                            &mut scratch,
                            now,
                        );
                    }

                    if audio_tx_t.lock().ok().is_some_and(|g| g.is_some())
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

    fn ctrl_sender(&self) -> std::sync::mpsc::Sender<CaptureControlMsg> {
        self.ctrl_tx.clone()
    }

    pub(super) fn video_sink_handle(&self) -> Arc<Mutex<Option<NativeVideoSource>>> {
        Arc::clone(&self.video_sink)
    }

    pub(super) fn audio_tx_handle(&self) -> Arc<Mutex<Option<mpsc::Sender<ScreenAudioPacket>>>> {
        Arc::clone(&self.audio_tx_slot)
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

async fn send_capture_ctrl<T: Send + 'static>(
    ctrl_tx: &std::sync::mpsc::Sender<CaptureControlMsg>,
    build: impl FnOnce(std::sync::mpsc::SyncSender<Result<T, String>>) -> CaptureControlMsg,
    timeout_msg: &'static str,
) -> Result<T, String> {
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
    ctrl_tx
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

pub(super) struct ActiveScreenShare {
    pub(super) generation: u64,
    pub(super) config: ScreenShareConfig,
    pub(super) capture: CaptureSession,
    pub(super) video: ScreenVideoPublisher,
    pub(super) audio: Option<ScreenAudioPublisher>,
    pub(super) pending_audio_republish_mode: Option<ScreenAudioMode>,
}

#[derive(Debug)]
pub(super) struct ScreenAudioRepublishError {
    pub(super) message: String,
    pub(super) events: Vec<WorkerEvent>,
}

#[derive(Default)]
pub(super) struct ScreenShareManager {
    pub(super) gen_tracker: ScreenGenTracker,
    pub(super) active: Option<ActiveScreenShare>,
    pending_task: Option<tokio::task::JoinHandle<()>>,
    pending_start_gen: Option<u64>,
    pending_start_update: Option<ScreenUpdateParams>,
    pending_update_video_dirty: bool,
    pending_update_audio_dirty: bool,
    pending_audio_torn_down: Arc<AtomicBool>,
    effective_mode: EffectiveNetworkMode,
    tile_encoder: Option<TileEncoderHook>,
}

impl Drop for ScreenShareManager {
    fn drop(&mut self) {
        self.cancel_pending_task();
    }
}

impl ScreenShareManager {
    fn cancel_pending_task(&mut self) {
        if let Some(task) = self.pending_task.take() {
            task.abort();
        }
    }

    fn clear_pending_dirty(&mut self) {
        self.pending_update_video_dirty = false;
        self.pending_update_audio_dirty = false;
        self.pending_audio_torn_down.store(false, Ordering::Release);
    }

    pub(super) fn set_effective_mode(&mut self, mode: EffectiveNetworkMode) {
        self.effective_mode = mode;
    }

    pub(super) async fn republish_audio_for_mode<R: ScreenRoomOps>(
        &mut self,
        room: &R,
        mode: EffectiveNetworkMode,
    ) -> Result<Vec<WorkerEvent>, ScreenAudioRepublishError> {
        self.effective_mode = mode;
        if self.pending_update_audio_dirty {
            return Ok(Vec::new());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(Vec::new());
        };
        if let Some(old_audio) = active.audio.take() {
            active.pending_audio_republish_mode = None;
            let old_sid = old_audio.sid.clone();
            let source = old_audio.source.clone();
            let _ = room.unpublish_track(&old_sid).await;
            return match publish_screen_audio_with_source(room, source, mode).await {
                Ok(new_pub) => {
                    active.audio = Some(new_pub);
                    Ok(Vec::new())
                }
                Err(err) => {
                    active.capture.set_audio_sink(None);
                    let previous_audio_mode =
                        std::mem::replace(&mut active.config.audio_mode, ScreenAudioMode::None);
                    active.pending_audio_republish_mode =
                        (!matches!(previous_audio_mode, ScreenAudioMode::None))
                            .then_some(previous_audio_mode);
                    let ctrl_tx = active.capture.ctrl_sender();
                    if let Err(rollback_err) = send_capture_ctrl(
                        &ctrl_tx,
                        |reply| CaptureControlMsg::UpdateAudio {
                            audio_mode: ScreenAudioMode::None,
                            reply,
                        },
                        "timed out rolling back screen capture audio mode",
                    )
                    .await
                    {
                        tracing::warn!(
                            "failed to roll back screen capture audio mode after republish error: {rollback_err}"
                        );
                    }
                    let (width, height) = target_bounding_box(active.config.resolution);
                    let events = vec![WorkerEvent::ScreenShareUpdated {
                        width,
                        height,
                        fps: screen_fps_value(active.config.fps),
                        audio_active: false,
                    }];
                    Err(ScreenAudioRepublishError {
                        message: err,
                        events,
                    })
                }
            };
        }

        let Some(restore_mode) = active.pending_audio_republish_mode.take() else {
            return Ok(Vec::new());
        };
        let ctrl_tx = active.capture.ctrl_sender();
        let restore_for_ctrl = restore_mode.clone();
        match send_capture_ctrl(
            &ctrl_tx,
            |reply| CaptureControlMsg::UpdateAudio {
                audio_mode: restore_for_ctrl,
                reply,
            },
            "timed out restoring screen capture audio mode",
        )
        .await
        {
            Ok((true, unavailable_reason)) => match publish_screen_audio(room, mode).await {
                Ok((audio_pub, audio_src)) => {
                    active.capture.set_audio_sink(Some(audio_src));
                    active.audio = Some(audio_pub);
                    active.config.audio_mode = restore_mode;
                    let mut events = Vec::new();
                    if let Some(reason) = unavailable_reason {
                        events.push(WorkerEvent::ScreenAudioUnavailable { reason });
                    }
                    let (width, height) = target_bounding_box(active.config.resolution);
                    events.push(WorkerEvent::ScreenShareUpdated {
                        width,
                        height,
                        fps: screen_fps_value(active.config.fps),
                        audio_active: true,
                    });
                    Ok(events)
                }
                Err(err) => {
                    active.pending_audio_republish_mode = Some(restore_mode);
                    if let Err(rollback_err) = send_capture_ctrl(
                        &ctrl_tx,
                        |reply| CaptureControlMsg::UpdateAudio {
                            audio_mode: ScreenAudioMode::None,
                            reply,
                        },
                        "timed out rolling back screen capture audio mode",
                    )
                    .await
                    {
                        tracing::warn!(
                            "failed to roll back screen capture audio mode after restore publish error: {rollback_err}"
                        );
                    }
                    Err(ScreenAudioRepublishError {
                        message: err,
                        events: Vec::new(),
                    })
                }
            },
            Ok((false, unavailable_reason)) => {
                let mut events = Vec::new();
                if let Some(reason) = unavailable_reason {
                    events.push(WorkerEvent::ScreenAudioUnavailable { reason });
                }
                Ok(events)
            }
            Err(err) => Ok(vec![WorkerEvent::ScreenAudioUnavailable { reason: err }]),
        }
    }

    pub(super) fn set_tile_encoder(&mut self, hook: TileEncoderHook) {
        self.tile_encoder = Some(hook);
    }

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
        self.cancel_pending_task();
        self.clear_pending_dirty();
        self.pending_start_update = None;
        let generation = self.gen_tracker.next_gen();
        self.pending_start_gen = Some(generation);
        let cfg = config.clone();
        self.pending_task = Some(tokio::task::spawn_blocking(move || {
            let result = open_capture_session(&cfg);
            let _ = start_tx.send(ScreenStartOutcome {
                generation,
                config,
                result,
            });
        }));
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
        self.pending_task = None;
        self.pending_start_gen = None;
        self.clear_pending_dirty();
        let queued_update = self.pending_start_update.take();
        let mut session = match outcome.result {
            Ok(session) => session,
            Err(err) => {
                let reason = (!is_portal_cancelled_error(&err)).then(|| err.to_string());
                return vec![WorkerEvent::ScreenShareStopped { reason }];
            }
        };

        let _ = self.stop_active(Some(room)).await;
        let mut events = Vec::new();
        let mut config = outcome.config;
        if let Some(upd) = queued_update {
            let video_changed = upd.resolution != config.resolution
                || upd.fps != config.fps
                || upd.content_type != config.content_type;
            let want_audio = !matches!(upd.audio_mode, ScreenAudioMode::None);
            let audio_changed =
                upd.audio_mode != config.audio_mode || want_audio != session.is_audio_active();
            if video_changed {
                if let Err(err) =
                    session.update_video_params(upd.resolution, upd.fps, upd.content_type)
                {
                    let _ = tokio::task::spawn_blocking(move || session.stop()).await;
                    return vec![WorkerEvent::ScreenShareStopped {
                        reason: Some(err.to_string()),
                    }];
                }
                config.resolution = upd.resolution;
                config.fps = upd.fps;
                config.content_type = upd.content_type;
            }
            if audio_changed {
                match session.update_audio_mode(upd.audio_mode.clone()) {
                    Ok(audio_active) => {
                        config.audio_mode = if audio_active {
                            upd.audio_mode
                        } else {
                            ScreenAudioMode::None
                        };
                    }
                    Err(err) => {
                        tracing::warn!(
                            "failed to apply queued screen capture audio mode during start: {err}"
                        );
                        events.push(WorkerEvent::ScreenAudioUnavailable {
                            reason: err.to_string(),
                        });
                        config.audio_mode = ScreenAudioMode::None;
                    }
                }
            }
        }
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
            match publish_screen_audio(room, self.effective_mode).await {
                Ok((p, s)) => (audio_pub, audio_src) = (Some(p), Some(s)),
                Err(err) => {
                    if let Err(rollback_err) = session.update_audio_mode(ScreenAudioMode::None) {
                        tracing::warn!(
                            "failed to roll back screen capture audio mode after publish error: {rollback_err}"
                        );
                    }
                    events.push(WorkerEvent::ScreenAudioUnavailable { reason: err });
                }
            }
        }
        if let Some(reason) = session.take_audio_unavailable_reason() {
            events.push(WorkerEvent::ScreenAudioUnavailable { reason });
        }

        let capture = match CaptureSession::start(
            session,
            &config,
            outcome.generation,
            CaptureSessionOutputs {
                video_source,
                audio_source: audio_src,
                shm_writer,
                tile_encoder: self.tile_encoder.clone(),
                internal_tx,
            },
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
        if !audio_active {
            config.audio_mode = ScreenAudioMode::None;
        }
        self.active = Some(ActiveScreenShare {
            generation: outcome.generation,
            config,
            capture,
            video: video_pub,
            audio: audio_pub,
            pending_audio_republish_mode: None,
        });
        events.push(WorkerEvent::ScreenShareStarted {
            width,
            height,
            fps,
            audio_active,
        });
        events
    }

    /// Spawn a cancellable background task for capture-thread parameter updates and LiveKit
    /// track republishing so `tokio::select!` in `media_worker` never blocks on network `.await`.
    pub(super) fn begin_update<R: ScreenRoomOps>(
        &mut self,
        room: Arc<R>,
        params: ScreenUpdateParams,
        hw_h264_available: bool,
        update_tx: mpsc::UnboundedSender<ScreenUpdateOutcome>,
    ) -> Option<u64> {
        if self.active.is_none() {
            if let Some(pending_gen) = self.pending_start_gen {
                tracing::debug!(
                    generation = pending_gen,
                    "queuing UpdateScreenShare until pending start completes"
                );
                self.pending_start_update = Some(params);
                return Some(pending_gen);
            }
            return None;
        }
        self.cancel_pending_task();
        let generation = self.gen_tracker.next_gen();
        let gen_atomic = self.gen_tracker.shared();

        let active = self.active.as_ref()?;
        let ScreenUpdateParams {
            resolution,
            fps,
            content_type,
            mut audio_mode,
        } = params;
        let video_changed = self.pending_update_video_dirty
            || resolution != active.config.resolution
            || fps != active.config.fps
            || content_type != active.config.content_type;
        let audio_torn_down = self.pending_audio_torn_down.load(Ordering::Acquire);
        let audio_active = active.audio.is_some();
        let want_audio = !matches!(audio_mode, ScreenAudioMode::None);
        let audio_changed = self.pending_update_audio_dirty
            || audio_torn_down
            || audio_mode != active.config.audio_mode
            || want_audio != audio_active;
        let ctrl_tx = active.capture.ctrl_sender();
        let video_sink = active.capture.video_sink_handle();
        let audio_tx_slot = active.capture.audio_tx_handle();
        let old_video_sid = active.video.sid.clone();
        let mut old_audio_sid = active.audio.as_ref().map(|a| a.sid.clone());
        let pending_audio_torn_down = Arc::clone(&self.pending_audio_torn_down);
        let effective_mode = self.effective_mode;
        self.pending_update_video_dirty = video_changed;
        self.pending_update_audio_dirty = audio_changed;
        if audio_changed && let Some(active) = self.active.as_mut() {
            active.pending_audio_republish_mode = None;
        }
        self.pending_task = Some(tokio::spawn(async move {
            let is_current = || gen_atomic.load(Ordering::Acquire) == generation;
            let mut guard = PendingPublishGuard::new(Arc::clone(&room));
            let mut unpublished_video_sid = None;
            let mut unpublished_audio_sid = None;
            let mut new_video = None;
            let mut new_audio = None;
            let mut audio_unavailable_reasons = Vec::new();
            let disabling_audio = audio_changed && matches!(audio_mode, ScreenAudioMode::None);

            // When disabling audio (including alongside video reconfiguration), detach and stop
            // capture audio and unpublish the old audio track BEFORE network video republishing so
            // old audio never leaks while video is being reconfigured.
            if disabling_audio {
                if old_audio_sid.is_some() {
                    pending_audio_torn_down.store(true, Ordering::Release);
                }
                clear_slot(&audio_tx_slot);
                let audio_ctrl_res = send_capture_ctrl(
                    &ctrl_tx,
                    |reply| CaptureControlMsg::UpdateAudio {
                        audio_mode: ScreenAudioMode::None,
                        reply,
                    },
                    "timed out updating screen capture audio mode",
                )
                .await;
                if !is_current() {
                    return;
                }
                if let Some(old_aud) = old_audio_sid.take() {
                    let _ = room.unpublish_track(&old_aud).await;
                    unpublished_audio_sid = Some(old_aud);
                }
                if !is_current() {
                    return;
                }
                match audio_ctrl_res {
                    Ok((_, unavailable_reason)) => {
                        if let Some(reason) = unavailable_reason {
                            audio_unavailable_reasons.push(reason);
                        }
                    }
                    Err(err) => {
                        audio_unavailable_reasons.push(err);
                    }
                }
            }

            if video_changed {
                let video_ctrl_res = send_capture_ctrl(
                    &ctrl_tx,
                    |reply| CaptureControlMsg::UpdateVideo {
                        resolution,
                        fps,
                        content_type,
                        reply,
                    },
                    "timed out updating screen capture video parameters",
                )
                .await;
                if !is_current() {
                    return;
                }
                if let Err(err) = video_ctrl_res {
                    clear_slot(&video_sink);
                    if old_audio_sid.is_some() {
                        pending_audio_torn_down.store(true, Ordering::Release);
                    }
                    clear_slot(&audio_tx_slot);
                    let _ = room.unpublish_track(&old_video_sid).await;
                    unpublished_video_sid = Some(old_video_sid);
                    if let Some(old_aud) = old_audio_sid.take() {
                        let _ = room.unpublish_track(&old_aud).await;
                        unpublished_audio_sid = Some(old_aud);
                    }
                    let failed_params = ScreenUpdateParams {
                        resolution,
                        fps,
                        content_type,
                        audio_mode,
                    };
                    let _ = update_tx.send(ScreenUpdateOutcome::video_failed(
                        generation,
                        failed_params,
                        err,
                        unpublished_video_sid,
                        unpublished_audio_sid,
                    ));
                    return;
                }

                clear_slot(&video_sink);
                let _ = room.unpublish_track(&old_video_sid).await;
                unpublished_video_sid = Some(old_video_sid);
                if !is_current() {
                    return;
                }

                let (width, height) = target_bounding_box(resolution);
                let is_screencast = matches!(content_type, ScreenContentType::Clarity);
                let new_source =
                    NativeVideoSource::new(VideoResolution { width, height }, is_screencast);
                match publish_screen_video_with_fallback(
                    room.as_ref(),
                    new_source.clone(),
                    resolution,
                    fps,
                    content_type,
                    hw_h264_available,
                )
                .await
                {
                    Ok(new_pub) => {
                        guard.video_sid = Some(new_pub.sid.clone());
                        new_video = Some((new_pub, new_source));
                    }
                    Err(err) => {
                        if is_current() {
                            if old_audio_sid.is_some() {
                                pending_audio_torn_down.store(true, Ordering::Release);
                            }
                            clear_slot(&audio_tx_slot);
                            if let Some(old_aud) = old_audio_sid.take() {
                                let _ = room.unpublish_track(&old_aud).await;
                                unpublished_audio_sid = Some(old_aud);
                            }
                            let failed_params = ScreenUpdateParams {
                                resolution,
                                fps,
                                content_type,
                                audio_mode,
                            };
                            let _ = update_tx.send(ScreenUpdateOutcome::video_failed(
                                generation,
                                failed_params,
                                err,
                                unpublished_video_sid,
                                unpublished_audio_sid,
                            ));
                        }
                        return;
                    }
                }
                if !is_current() {
                    return;
                }
            }

            if audio_changed && !disabling_audio {
                let mode_for_ctrl = audio_mode.clone();
                let audio_ctrl_res = send_capture_ctrl(
                    &ctrl_tx,
                    |reply| CaptureControlMsg::UpdateAudio {
                        audio_mode: mode_for_ctrl,
                        reply,
                    },
                    "timed out updating screen capture audio mode",
                )
                .await;
                if !is_current() {
                    return;
                }
                if old_audio_sid.is_some() {
                    pending_audio_torn_down.store(true, Ordering::Release);
                }
                clear_slot(&audio_tx_slot);
                if let Some(old_aud) = old_audio_sid.take() {
                    let _ = room.unpublish_track(&old_aud).await;
                    unpublished_audio_sid = Some(old_aud);
                }
                if !is_current() {
                    return;
                }
                match audio_ctrl_res {
                    Ok((audio_active, unavailable_reason)) => {
                        if audio_active {
                            match publish_screen_audio(room.as_ref(), effective_mode).await {
                                Ok((audio_pub, audio_src)) => {
                                    guard.audio_sid = Some(audio_pub.sid.clone());
                                    new_audio = Some((audio_pub, audio_src));
                                }
                                Err(err) => {
                                    audio_mode = ScreenAudioMode::None;
                                    if let Err(rollback_err) = send_capture_ctrl(
                                        &ctrl_tx,
                                        |reply| CaptureControlMsg::UpdateAudio {
                                            audio_mode: ScreenAudioMode::None,
                                            reply,
                                        },
                                        "timed out rolling back screen capture audio mode",
                                    )
                                    .await
                                    {
                                        tracing::warn!(
                                            "failed to roll back screen capture audio mode after publish error: {rollback_err}"
                                        );
                                    }
                                    audio_unavailable_reasons.push(err);
                                }
                            }
                        }
                        if let Some(reason) = unavailable_reason {
                            audio_unavailable_reasons.push(reason);
                        }
                    }
                    Err(err) => {
                        audio_unavailable_reasons.push(err);
                    }
                }
            }

            if !is_current() {
                return;
            }
            if update_tx
                .send(ScreenUpdateOutcome {
                    generation,
                    resolution,
                    fps,
                    content_type,
                    audio_mode,
                    video_changed,
                    audio_changed,
                    video_error: None,
                    new_video,
                    unpublished_video_sid,
                    unpublished_audio_sid,
                    new_audio,
                    audio_unavailable_reasons,
                })
                .is_ok()
            {
                guard.disarm();
            }
        }));
        Some(generation)
    }

    /// Complete a non-blocking `UpdateScreenShare` synchronously on the main loop (zero network `.await`).
    /// Stale outcomes spawn fire-and-forget cleanup for any newly published tracks.
    pub(super) fn complete_update<R: ScreenRoomOps>(
        &mut self,
        outcome: ScreenUpdateOutcome,
        room: Option<Arc<R>>,
        disconnected: bool,
    ) -> Vec<WorkerEvent> {
        let is_current = !disconnected
            && room.is_some()
            && self.gen_tracker.is_current(outcome.generation)
            && self.active.is_some();
        if !is_current {
            if let Some(room) = room {
                let stale_video = outcome.new_video.map(|(p, _)| p.sid);
                let stale_audio = outcome.new_audio.map(|(p, _)| p.sid);
                spawn_unpublish_tracks(room, stale_video, stale_audio);
            }
            return Vec::new();
        }
        let audio_torn_down = self.pending_audio_torn_down.load(Ordering::Acquire);
        self.pending_task = None;
        self.clear_pending_dirty();

        if let Some(err) = outcome.video_error {
            if let Some(room) = room {
                self.teardown_failed_update(
                    room,
                    outcome.unpublished_video_sid.as_ref(),
                    outcome.unpublished_audio_sid.as_ref(),
                );
            }
            return vec![WorkerEvent::ScreenShareStopped { reason: Some(err) }];
        }

        let mut events = Vec::new();
        if let Some(active) = self.active.as_mut() {
            if outcome.video_changed
                && let Some((new_pub, new_source)) = outcome.new_video
            {
                active.video = new_pub;
                active.capture.set_video_sink(Some(new_source));
                active.config.resolution = outcome.resolution;
                active.config.fps = outcome.fps;
                active.config.content_type = outcome.content_type;
            }

            if outcome.audio_changed {
                active.pending_audio_republish_mode = None;
                active.config.audio_mode = if outcome.new_audio.is_some() {
                    outcome.audio_mode
                } else {
                    ScreenAudioMode::None
                };
                match outcome.new_audio {
                    Some((audio_pub, audio_src)) => {
                        active.capture.set_audio_sink(Some(audio_src));
                        active.audio = Some(audio_pub);
                    }
                    None => {
                        active.capture.set_audio_sink(None);
                        active.audio = None;
                    }
                }
                for reason in outcome.audio_unavailable_reasons {
                    events.push(WorkerEvent::ScreenAudioUnavailable { reason });
                }
            } else if audio_torn_down {
                active.pending_audio_republish_mode = None;
                active.capture.set_audio_sink(None);
                active.audio = None;
                active.config.audio_mode = ScreenAudioMode::None;
                let (reply_tx, _reply_rx) = std::sync::mpsc::sync_channel(1);
                let _ = active
                    .capture
                    .ctrl_sender()
                    .send(CaptureControlMsg::UpdateAudio {
                        audio_mode: ScreenAudioMode::None,
                        reply: reply_tx,
                    });
            }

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

    fn teardown_failed_update<R: ScreenRoomOps>(
        &mut self,
        room: Arc<R>,
        already_unpublished_video: Option<&TrackSid>,
        already_unpublished_audio: Option<&TrackSid>,
    ) {
        self.cancel_pending_task();
        self.pending_start_gen = None;
        self.pending_start_update = None;
        self.clear_pending_dirty();
        self.gen_tracker.invalidate();
        if let Some(mut active) = self.active.take() {
            let video_sid = (already_unpublished_video != Some(&active.video.sid))
                .then_some(active.video.sid.clone());
            let audio_sid = active
                .audio
                .take()
                .map(|a| a.sid)
                .filter(|sid| already_unpublished_audio != Some(sid));
            if let Some(handle) = active.capture.detach_sinks_and_signal_stop() {
                tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                });
            }
            spawn_unpublish_tracks(room, video_sid, audio_sid);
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
                active.config.audio_mode = ScreenAudioMode::None;
                active.pending_audio_republish_mode = None;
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
        self.cancel_pending_task();
        self.pending_start_gen = None;
        self.pending_start_update = None;
        self.clear_pending_dirty();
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

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::options::TrackPublishOptions;
    use livekit::prelude::LocalAudioTrack;
    use rudis_core::traits::ScreenSourceKind;
    use rudis_rtc::ipc::SYNTHETIC_SCREEN_ID;
    use rudis_rtc::screen_capture::SYNTHETIC_SCREEN_AUDIO_FAIL_ID;
    use std::sync::atomic::AtomicUsize;
    use uuid::Uuid;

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
        published_audio_opts: Mutex<Vec<TrackPublishOptions>>,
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
                published_audio_opts: Mutex::new(Vec::new()),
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
            opts: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            let n = self.next_aud.fetch_add(1, Ordering::SeqCst);
            let s = sid(&format!("TR_AUD{n}"));
            self.published_audios.lock().unwrap().push(s.clone());
            self.published_audio_opts.lock().unwrap().push(opts);
            Ok(s)
        }

        async fn unpublish_track(&self, s: &TrackSid) -> Result<(), String> {
            self.unpublished.lock().unwrap().push(s.clone());
            Ok(())
        }
    }

    fn run_async<F: std::future::Future<Output = ()>>(f: F) {
        test_rt().block_on(f);
    }

    async fn start_mgr(
        mgr: &mut ScreenShareManager,
        room: &MockRoomOps,
        generation: u64,
        config: ScreenShareConfig,
        session: Box<dyn ScreenCaptureSession>,
        shm: Arc<Mutex<ShmVideoRing>>,
        tx: mpsc::UnboundedSender<ScreenInternalEvent>,
    ) -> Vec<WorkerEvent> {
        let outcome = ScreenStartOutcome {
            generation,
            config,
            result: Ok(session),
        };
        mgr.complete_start(outcome, Some(room), false, shm, tx, false)
            .await
    }

    fn upd_params(
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
    ) -> ScreenUpdateParams {
        ScreenUpdateParams {
            resolution,
            fps,
            content_type,
            audio_mode,
        }
    }

    async fn recv_outcome(
        rx: &mut mpsc::UnboundedReceiver<ScreenUpdateOutcome>,
    ) -> ScreenUpdateOutcome {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("update outcome timeout")
            .expect("update channel closed")
    }

    #[test]
    fn update_screen_share_publish_error_tears_down_video_and_audio() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(Some(1)));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let started = start_mgr(
                &mut mgr,
                room.as_ref(),
                gen_id,
                cfg,
                session,
                Arc::clone(&shm),
                tx,
            )
            .await;
            assert!(matches!(
                started.last(),
                Some(WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                })
            ));
            let active = mgr.active.as_ref().unwrap();
            let (old_vid, old_aud) = (
                active.video.sid.clone(),
                active.audio.as_ref().unwrap().sid.clone(),
            );
            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let upd_gen = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("begin_update");
            let outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(outcome.generation, upd_gen);
            let events = mgr.complete_update(outcome, Some(Arc::clone(&room)), false);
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
    fn screen_gen_stale_update_outcome_drops_without_mutating_share() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::None,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let started = start_mgr(
                &mut mgr,
                room.as_ref(),
                gen_id,
                cfg,
                session,
                Arc::clone(&shm),
                tx,
            )
            .await;
            assert!(
                started
                    .iter()
                    .any(|e| matches!(e, WorkerEvent::ScreenShareStarted { .. }))
            );

            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let stale_gen = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("begin_update");
            let stale_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(stale_outcome.generation, stale_gen);
            let stale_vid = stale_outcome.new_video.as_ref().map(|(p, _)| p.sid.clone());
            let stale_aud = stale_outcome.new_audio.as_ref().map(|(p, _)| p.sid.clone());
            assert!(stale_vid.is_some() && stale_aud.is_some());

            // Simulate StopScreenShare / newer UpdateScreenShare / StartScreenShare advancing gen.
            mgr.gen_tracker.invalidate();
            let events = mgr.complete_update(stale_outcome, Some(Arc::clone(&room)), false);
            assert!(events.is_empty());
            assert_eq!(
                mgr.active.as_ref().unwrap().config.resolution,
                ScreenResolution::P720
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
            {
                let unpub = room.unpublished.lock().unwrap();
                assert!(unpub.contains(stale_vid.as_ref().unwrap()));
                assert!(unpub.contains(stale_aud.as_ref().unwrap()));
            }
            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn screen_gen_stale_async_outcome_drops_without_publishing() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let (room, mut mgr) = (MockRoomOps::new(None), ScreenShareManager::default());
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::None,
            );
            let stale_gen = mgr.gen_tracker.next_gen();
            mgr.gen_tracker.invalidate();
            let sess = open_capture_session(&cfg).expect("open synthetic");
            let events = start_mgr(&mut mgr, &room, stale_gen, cfg, sess, shm, tx).await;
            assert!(events.is_empty() && !mgr.has_active_share());
            assert!(room.published_videos.lock().unwrap().is_empty());
            assert!(room.published_audios.lock().unwrap().is_empty());
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn screen_audio_unavailable_keeps_video_active_without_system_fallback() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let (room, mut mgr) = (MockRoomOps::new(None), ScreenShareManager::default());
            let mode = ScreenAudioMode::Application {
                pid: Some(42),
                stream_id: None,
                label: Some("Game".into()),
            };
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_AUDIO_FAIL_ID,
                ScreenSourceKind::Window,
                mode,
            );
            let g = mgr.gen_tracker.next_gen();
            let sess = open_capture_session(&cfg).expect("open audio-fail synthetic");
            let events = start_mgr(&mut mgr, &room, g, cfg, sess, shm, tx).await;
            assert!(mgr.has_active_share() && mgr.active.as_ref().unwrap().audio.is_none());
            assert_eq!(room.published_videos.lock().unwrap().len(), 1);
            assert!(room.published_audios.lock().unwrap().is_empty());
            let has_unavail = events
                .iter()
                .any(|e| matches!(e, WorkerEvent::ScreenAudioUnavailable { .. }));
            let has_started = events.iter().any(|e| {
                matches!(
                    e,
                    WorkerEvent::ScreenShareStarted {
                        audio_active: false,
                        ..
                    }
                )
            });
            assert!(has_unavail && has_started);
            let _ = mgr.stop_active(Some(&room)).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    struct RuntimeAudioDropSession(Arc<AtomicBool>, Arc<AtomicUsize>);
    impl ScreenCaptureSession for RuntimeAudioDropSession {
        fn source_id(&self) -> &str {
            "mock-drop"
        }
        fn next_video_frame(
            &mut self,
            t: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            thread::sleep(t);
            Ok(None)
        }
        fn next_audio_packet(
            &mut self,
            _: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            self.1.fetch_add(1, Ordering::AcqRel);
            if self.0.swap(false, Ordering::AcqRel) {
                Ok(None)
            } else {
                Err(ScreenCaptureError::AudioUnavailable("app exited".into()))
            }
        }
        fn is_audio_active(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            None
        }
        fn update_video_params(
            &mut self,
            _: ScreenResolution,
            _: ScreenFrameRate,
            _: ScreenContentType,
        ) -> Result<(), rudis_core::traits::MediaEngineError> {
            Ok(())
        }
        fn update_audio_mode(
            &mut self,
            _: ScreenAudioMode,
        ) -> Result<bool, rudis_core::traits::MediaEngineError> {
            Ok(false)
        }
        fn stop(&mut self) {}
    }

    #[test]
    fn runtime_audio_drop_delivers_audio_unavailable_when_inactive() {
        test_rt().block_on(async {
            let (shm_path, shm_writer) = temp_shm();
            let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();
            let room = MockRoomOps::new(None);
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg("mock-drop", ScreenSourceKind::Window, ScreenAudioMode::System);
            let gen_id = mgr.gen_tracker.next_gen();
            let (active, polls) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicUsize::new(0)));
            let session = Box::new(RuntimeAudioDropSession(Arc::clone(&active), Arc::clone(&polls)));
            let started = start_mgr(&mut mgr, &room, gen_id, cfg, session, shm_writer, internal_tx).await;
            assert!(started.iter().any(|e| matches!(e, WorkerEvent::ScreenShareStarted { audio_active: true, .. })));
            let ev = tokio::time::timeout(Duration::from_secs(2), internal_rx.recv())
                .await
                .expect("timed out waiting for AudioUnavailable")
                .expect("internal channel closed");
            assert!(matches!(ev, ScreenInternalEvent::AudioUnavailable { generation, ref reason } if generation == gen_id && reason == "app exited"));
            assert!(!active.load(Ordering::Acquire));
            assert!(mgr.active.as_ref().unwrap().capture.audio_tx_slot.lock().unwrap().is_none());
            let polls_at_err = polls.load(Ordering::Acquire);
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert_eq!(polls.load(Ordering::Acquire), polls_at_err);
            let handled = mgr.handle_internal_event(Some(&room), ev).await;
            assert!(handled.iter().any(|e| matches!(e, WorkerEvent::ScreenAudioUnavailable { reason } if reason == "app exited")));
            assert!(handled.iter().any(|e| matches!(e, WorkerEvent::ScreenShareUpdated { audio_active: false, .. })));
            assert_eq!(room.unpublished.lock().unwrap().len(), 1);
            let _ = mgr.stop_active(Some(&room)).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    struct FailVideoUpdateSession;
    impl ScreenCaptureSession for FailVideoUpdateSession {
        fn source_id(&self) -> &str {
            "mock-fail-video-update"
        }
        fn next_video_frame(
            &mut self,
            t: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            thread::sleep(t);
            Ok(None)
        }
        fn next_audio_packet(
            &mut self,
            _: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            Ok(None)
        }
        fn is_audio_active(&self) -> bool {
            true
        }
        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            None
        }
        fn update_video_params(
            &mut self,
            _: ScreenResolution,
            _: ScreenFrameRate,
            _: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            Err(MediaEngineError::OperationFailed(
                "video params rejected".into(),
            ))
        }
        fn update_audio_mode(&mut self, _: ScreenAudioMode) -> Result<bool, MediaEngineError> {
            Ok(true)
        }
        fn stop(&mut self) {}
    }

    #[test]
    fn update_video_capture_error_unpublishes_video_and_audio_sids() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                "mock-fail-video-update",
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let started = start_mgr(
                &mut mgr,
                room.as_ref(),
                gen_id,
                cfg,
                Box::new(FailVideoUpdateSession),
                Arc::clone(&shm),
                tx,
            )
            .await;
            assert!(matches!(
                started.last(),
                Some(WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                })
            ));
            let active = mgr.active.as_ref().unwrap();
            let (old_vid, old_aud) = (
                active.video.sid.clone(),
                active.audio.as_ref().unwrap().sid.clone(),
            );
            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let upd_gen = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("begin_update");
            let outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(outcome.generation, upd_gen);
            let events = mgr.complete_update(outcome, Some(Arc::clone(&room)), false);
            assert!(!mgr.has_active_share());
            assert!(matches!(
                events.as_slice(),
                [WorkerEvent::ScreenShareStopped { reason: Some(_) }]
            ));
            let unpub = room.unpublished.lock().unwrap();
            assert!(unpub.contains(&old_vid) && unpub.contains(&old_aud));
            assert_eq!(room.published_videos.lock().unwrap().len(), 1);
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn two_consecutive_audio_only_updates_keep_video_unchanged() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::None,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let started = start_mgr(
                &mut mgr,
                room.as_ref(),
                gen_id,
                cfg,
                session,
                Arc::clone(&shm),
                tx,
            )
            .await;
            assert!(
                started
                    .iter()
                    .any(|e| matches!(e, WorkerEvent::ScreenShareStarted { .. }))
            );
            let initial_vid = mgr.active.as_ref().unwrap().video.sid.clone();
            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let _gen1 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P720,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx.clone(),
                )
                .expect("first audio-only begin_update");
            let gen2 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P720,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::None,
                    ),
                    false,
                    upd_tx,
                )
                .expect("second audio-only begin_update");

            let outcome = loop {
                let next = recv_outcome(&mut upd_rx).await;
                if next.generation == gen2 {
                    break next;
                }
                let _ = mgr.complete_update(next, Some(Arc::clone(&room)), false);
            };
            assert!(!outcome.video_changed && outcome.audio_changed);
            let events = mgr.complete_update(outcome, Some(Arc::clone(&room)), false);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, WorkerEvent::ScreenShareUpdated { .. }))
            );
            assert_eq!(mgr.active.as_ref().unwrap().video.sid, initial_vid);
            assert_eq!(room.published_videos.lock().unwrap().len(), 1);
            assert!(!room.unpublished.lock().unwrap().contains(&initial_vid));
            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    struct OrderedUpdateSession {
        events: Arc<Mutex<Vec<&'static str>>>,
        audio_active: bool,
    }

    impl ScreenCaptureSession for OrderedUpdateSession {
        fn source_id(&self) -> &str {
            "mock-ordered-update"
        }
        fn next_video_frame(
            &mut self,
            t: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            thread::sleep(t);
            Ok(None)
        }
        fn next_audio_packet(
            &mut self,
            _: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            Ok(None)
        }
        fn is_audio_active(&self) -> bool {
            self.audio_active
        }
        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            None
        }
        fn update_video_params(
            &mut self,
            _: ScreenResolution,
            _: ScreenFrameRate,
            _: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            self.events.lock().unwrap().push("capture:update_video");
            Ok(())
        }
        fn update_audio_mode(&mut self, mode: ScreenAudioMode) -> Result<bool, MediaEngineError> {
            let is_none = matches!(mode, ScreenAudioMode::None);
            self.audio_active = !is_none;
            self.events.lock().unwrap().push(if is_none {
                "capture:update_audio_none"
            } else {
                "capture:update_audio_other"
            });
            Ok(self.audio_active)
        }
        fn stop(&mut self) {}
    }

    struct OrderedRoomOps {
        next_vid: AtomicUsize,
        next_aud: AtomicUsize,
        fail_video_on: Option<usize>,
        fail_audio_on: Option<usize>,
        published_audios: Mutex<Vec<TrackSid>>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl OrderedRoomOps {
        fn new(
            events: Arc<Mutex<Vec<&'static str>>>,
            fail_video_on: Option<usize>,
            fail_audio_on: Option<usize>,
        ) -> Self {
            Self {
                next_vid: AtomicUsize::new(1),
                next_aud: AtomicUsize::new(1),
                fail_video_on,
                fail_audio_on,
                published_audios: Mutex::new(Vec::new()),
                events,
            }
        }
    }

    impl ScreenRoomOps for OrderedRoomOps {
        async fn publish_screen_video(
            &self,
            _: LocalVideoTrack,
            _: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            let n = self.next_vid.fetch_add(1, Ordering::SeqCst);
            self.events.lock().unwrap().push("room:publish_video");
            if self.fail_video_on == Some(n) {
                return Err("mock single video publish failure".to_string());
            }
            Ok(sid(&format!("TR_VID{n}")))
        }

        async fn publish_screen_audio(
            &self,
            _: LocalAudioTrack,
            _: TrackPublishOptions,
        ) -> Result<TrackSid, String> {
            let n = self.next_aud.fetch_add(1, Ordering::SeqCst);
            self.events.lock().unwrap().push("room:publish_audio");
            if self.fail_audio_on == Some(n) {
                return Err("mock single audio publish failure".to_string());
            }
            let s = sid(&format!("TR_AUD{n}"));
            self.published_audios.lock().unwrap().push(s.clone());
            Ok(s)
        }

        async fn unpublish_track(&self, s: &TrackSid) -> Result<(), String> {
            let is_audio = self.published_audios.lock().unwrap().contains(s);
            self.events.lock().unwrap().push(if is_audio {
                "room:unpublish_audio"
            } else {
                "room:unpublish_video"
            });
            Ok(())
        }
    }

    #[test]
    fn update_video_and_disable_audio_stops_audio_before_video_republish() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), None, None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                "mock-ordered-update",
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = Box::new(OrderedUpdateSession {
                events: Arc::clone(&log),
                audio_active: true,
            });
            let outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let started = mgr
                .complete_start(outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            assert!(started.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                }
            )));
            log.lock().unwrap().clear();

            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let upd_gen = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::None,
                    ),
                    false,
                    upd_tx,
                )
                .expect("begin_update");
            let upd_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(upd_outcome.generation, upd_gen);
            let events = mgr.complete_update(upd_outcome, Some(Arc::clone(&room)), false);
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: false,
                    ..
                }
            )));
            assert!(mgr.active.as_ref().unwrap().audio.is_none());

            let order = log.lock().unwrap().clone();
            let pos_audio_ctrl = order
                .iter()
                .position(|&e| e == "capture:update_audio_none")
                .expect("capture:update_audio_none recorded");
            let pos_audio_unpub = order
                .iter()
                .position(|&e| e == "room:unpublish_audio")
                .expect("room:unpublish_audio recorded");
            let pos_video_unpub = order
                .iter()
                .position(|&e| e == "room:unpublish_video")
                .expect("room:unpublish_video recorded");
            let pos_video_pub = order
                .iter()
                .position(|&e| e == "room:publish_video")
                .expect("room:publish_video recorded");
            assert!(pos_audio_ctrl < pos_video_unpub);
            assert!(pos_audio_ctrl < pos_video_pub);
            assert!(pos_audio_unpub < pos_video_pub);

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn cancelled_failed_video_only_update_does_not_leave_false_audio_active() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            // Fail video publish #2 (gen1) and fail audio publish #2 (gen2 audio recovery)
            // to prove gen2 cannot report a stale audio_active: true after gen1 tore down audio.
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), Some(2), Some(2)));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let start_outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let started = mgr
                .complete_start(start_outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            assert!(started.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                }
            )));

            // gen1: video-only update that fails on publish_screen_video #2 and tears down audio.
            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let gen1 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx.clone(),
                )
                .expect("gen1 begin_update");
            let failed_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(failed_outcome.generation, gen1);
            assert!(failed_outcome.video_error.is_some());
            assert!(failed_outcome.unpublished_audio_sid.is_some());

            // gen2: another video-only update cancels gen1 BEFORE failed_outcome is processed.
            let gen2 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("gen2 begin_update");

            // Drop stale gen1 outcome, then apply gen2 outcome.
            let stale_events = mgr.complete_update(failed_outcome, Some(Arc::clone(&room)), false);
            assert!(stale_events.is_empty());

            let gen2_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(gen2_outcome.generation, gen2);
            assert!(gen2_outcome.audio_changed);
            let events = mgr.complete_update(gen2_outcome, Some(Arc::clone(&room)), false);
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: false,
                    ..
                }
            )));
            let active = mgr.active.as_ref().unwrap();
            assert!(active.audio.is_none());
            assert!(active.capture.audio_tx_slot.lock().unwrap().is_none());

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn cancelled_failed_video_only_update_republishes_audio_when_available() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            // Fail video publish #2 (gen1); allow video #3 and audio #2 to succeed in gen2.
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), Some(2), None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let start_outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let _ = mgr
                .complete_start(start_outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            let old_aud = mgr
                .active
                .as_ref()
                .unwrap()
                .audio
                .as_ref()
                .unwrap()
                .sid
                .clone();

            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let gen1 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx.clone(),
                )
                .expect("gen1 begin_update");
            let failed_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(failed_outcome.generation, gen1);

            let gen2 = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("gen2 begin_update");

            let _ = mgr.complete_update(failed_outcome, Some(Arc::clone(&room)), false);
            let gen2_outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(gen2_outcome.generation, gen2);
            let events = mgr.complete_update(gen2_outcome, Some(Arc::clone(&room)), false);
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: true,
                    ..
                }
            )));
            let active = mgr.active.as_ref().unwrap();
            let new_aud = &active.audio.as_ref().unwrap().sid;
            assert_ne!(new_aud, &old_aud);
            assert!(active.capture.audio_tx_slot.lock().unwrap().is_some());

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn complete_update_audio_torn_down_safeguard_resets_mode_and_notifies_capture() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), None, None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                "mock-ordered-update",
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = Box::new(OrderedUpdateSession {
                events: Arc::clone(&log),
                audio_active: true,
            });
            let start_outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let started = mgr
                .complete_start(start_outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            assert!(started.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                }
            )));
            log.lock().unwrap().clear();

            // Simulate a late teardown flag from a cancelled predecessor while the current
            // outcome has audio_changed == false.
            let update_gen = mgr.gen_tracker.next_gen();
            mgr.pending_audio_torn_down.store(true, Ordering::Release);
            let outcome = ScreenUpdateOutcome {
                generation: update_gen,
                resolution: ScreenResolution::P1080,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Smoothness,
                audio_mode: ScreenAudioMode::System,
                video_changed: false,
                audio_changed: false,
                video_error: None,
                new_video: None,
                unpublished_video_sid: None,
                unpublished_audio_sid: None,
                new_audio: None,
                audio_unavailable_reasons: Vec::new(),
            };
            let events = mgr.complete_update(outcome, Some(Arc::clone(&room)), false);
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: false,
                    ..
                }
            )));
            let active = mgr.active.as_ref().unwrap();
            assert!(active.audio.is_none());
            assert!(active.capture.audio_tx_slot.lock().unwrap().is_none());
            assert_eq!(active.config.audio_mode, ScreenAudioMode::None);

            // Wait for the capture thread to process the best-effort UpdateAudio(None).
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if log.lock().unwrap().contains(&"capture:update_audio_none") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                log.lock().unwrap().contains(&"capture:update_audio_none"),
                "capture thread must receive best-effort UpdateAudio(None) in audio_torn_down safeguard"
            );

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn update_during_pending_start_is_queued_and_applied_on_complete_start() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (internal_tx, _internal_rx) = mpsc::unbounded_channel();
            let (start_tx, mut start_rx) = mpsc::unbounded_channel();
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(None));
            let mut mgr = ScreenShareManager::default();

            // Calling begin_update with neither active share nor pending start returns None.
            assert!(
                mgr.begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx.clone(),
                )
                .is_none()
            );

            // Start synthetic screen share asynchronously (720p / 30fps / Smoothness / no audio).
            let initial_cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::None,
            );
            let start_gen = mgr.begin_start(initial_cfg, start_tx);
            assert!(mgr.active.is_none());

            // Queue two updates before complete_start runs; the newer one must win.
            assert_eq!(
                mgr.begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::None,
                    ),
                    false,
                    upd_tx.clone(),
                ),
                Some(start_gen)
            );
            assert_eq!(
                mgr.begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P1080,
                        ScreenFrameRate::Fps60,
                        ScreenContentType::Clarity,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                ),
                Some(start_gen)
            );

            let start_outcome = tokio::time::timeout(Duration::from_secs(10), start_rx.recv())
                .await
                .expect("start outcome timeout")
                .expect("start channel closed");
            assert_eq!(start_outcome.generation, start_gen);

            let events = mgr
                .complete_start(
                    start_outcome,
                    Some(room.as_ref()),
                    false,
                    shm,
                    internal_tx,
                    false,
                )
                .await;
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    audio_active: true,
                }
            )));

            let active = mgr.active.as_ref().expect("active screen share");
            assert_eq!(active.config.resolution, ScreenResolution::P1080);
            assert_eq!(active.config.fps, ScreenFrameRate::Fps60);
            assert_eq!(active.config.content_type, ScreenContentType::Clarity);
            assert_eq!(active.config.audio_mode, ScreenAudioMode::System);
            assert!(active.audio.is_some());

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn retry_system_audio_after_start_degraded_to_video_only_reconfigures_and_publishes() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), None, None));
            let mut mgr = ScreenShareManager::default();
            let cfg = test_cfg(
                "mock-degraded-start",
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            // Simulate start-time audio degradation to video-only (audio_active = false despite
            // requesting ScreenAudioMode::System).
            let session = Box::new(OrderedUpdateSession {
                events: Arc::clone(&log),
                audio_active: false,
            });
            let start_outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let started = mgr
                .complete_start(start_outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            assert!(started.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: false,
                    ..
                }
            )));
            {
                let active = mgr.active.as_ref().expect("active screen share");
                assert!(active.audio.is_none());
                assert_eq!(active.config.audio_mode, ScreenAudioMode::None);
            }

            // Even if cached audio_mode remained System while audio track is absent, retrying
            // System audio must still trigger reconfiguration and publish an audio track.
            mgr.active.as_mut().expect("active").config.audio_mode = ScreenAudioMode::System;

            let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();
            let upd_gen = mgr
                .begin_update(
                    Arc::clone(&room),
                    upd_params(
                        ScreenResolution::P720,
                        ScreenFrameRate::Fps30,
                        ScreenContentType::Smoothness,
                        ScreenAudioMode::System,
                    ),
                    false,
                    upd_tx,
                )
                .expect("begin_update");
            let outcome = recv_outcome(&mut upd_rx).await;
            assert_eq!(outcome.generation, upd_gen);
            assert!(outcome.audio_changed);
            assert!(outcome.new_audio.is_some());

            let events = mgr.complete_update(outcome, Some(Arc::clone(&room)), false);
            assert!(events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: true,
                    ..
                }
            )));
            let active = mgr.active.as_ref().expect("active screen share");
            assert!(active.audio.is_some());
            assert_eq!(active.config.audio_mode, ScreenAudioMode::System);
            assert!(log.lock().unwrap().contains(&"capture:update_audio_other"));

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn republish_audio_for_mode_switches_bitrate_and_dtx_on_active_share() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let room = Arc::new(MockRoomOps::new(None));
            let mut mgr = ScreenShareManager::default();
            mgr.set_effective_mode(EffectiveNetworkMode::Normal);
            let cfg = test_cfg(
                SYNTHETIC_SCREEN_ID,
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = open_capture_session(&cfg).expect("open synthetic");
            let started = start_mgr(
                &mut mgr,
                room.as_ref(),
                gen_id,
                cfg,
                session,
                Arc::clone(&shm),
                tx,
            )
            .await;
            assert!(matches!(
                started.last(),
                Some(WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                })
            ));
            let first_aud_sid = mgr
                .active
                .as_ref()
                .and_then(|a| a.audio.as_ref())
                .expect("active audio")
                .sid
                .clone();

            {
                let opts = room.published_audio_opts.lock().unwrap();
                assert_eq!(opts.len(), 1);
                assert!(opts[0].dtx);
                assert!(opts[0].red);
                assert_eq!(opts[0].audio_encoding.as_ref().unwrap().max_bitrate, 96_000);
            }

            // Transition Normal -> Survival must unpublish old track and republish at 24k DTX.
            mgr.republish_audio_for_mode(room.as_ref(), EffectiveNetworkMode::Survival)
                .await
                .expect("republish to Survival");

            let second_aud_sid = mgr
                .active
                .as_ref()
                .and_then(|a| a.audio.as_ref())
                .expect("active audio after Survival republish")
                .sid
                .clone();
            assert_ne!(second_aud_sid, first_aud_sid);
            assert!(room.unpublished.lock().unwrap().contains(&first_aud_sid));
            {
                let opts = room.published_audio_opts.lock().unwrap();
                assert_eq!(opts.len(), 2);
                assert!(opts[1].dtx);
                assert!(!opts[1].red);
                assert_eq!(opts[1].audio_encoding.as_ref().unwrap().max_bitrate, 16_000);
            }

            // Transition Survival -> Normal must republish back at 96k without DTX.
            mgr.republish_audio_for_mode(room.as_ref(), EffectiveNetworkMode::Normal)
                .await
                .expect("republish to Normal");
            assert!(room.unpublished.lock().unwrap().contains(&second_aud_sid));
            {
                let opts = room.published_audio_opts.lock().unwrap();
                assert_eq!(opts.len(), 3);
                assert!(opts[2].dtx);
                assert!(opts[2].red);
                assert_eq!(opts[2].audio_encoding.as_ref().unwrap().max_bitrate, 96_000);
            }

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn republish_audio_for_mode_failure_cleans_up_capture_emits_updated_and_recovers_on_retry() {
        run_async(async {
            let (shm_path, shm) = temp_shm();
            let (tx, _rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            let room = Arc::new(OrderedRoomOps::new(Arc::clone(&log), None, Some(2)));
            let mut mgr = ScreenShareManager::default();
            mgr.set_effective_mode(EffectiveNetworkMode::Normal);
            let cfg = test_cfg(
                "mock-republish-fail",
                ScreenSourceKind::Monitor,
                ScreenAudioMode::System,
            );
            let gen_id = mgr.gen_tracker.next_gen();
            let session = Box::new(OrderedUpdateSession {
                events: Arc::clone(&log),
                audio_active: true,
            });
            let start_outcome = ScreenStartOutcome {
                generation: gen_id,
                config: cfg,
                result: Ok(session),
            };
            let started = mgr
                .complete_start(start_outcome, Some(room.as_ref()), false, shm, tx, false)
                .await;
            assert!(started.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareStarted {
                    audio_active: true,
                    ..
                }
            )));

            // 2nd audio publish fails (simulating mid-reconnect failure): must roll back capture
            // audio with UpdateAudio(None), clear active.audio/config, and emit ScreenShareUpdated.
            let err = mgr
                .republish_audio_for_mode(room.as_ref(), EffectiveNetworkMode::Survival)
                .await
                .expect_err("second audio publish must fail");
            assert!(err.events.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: false,
                    ..
                }
            )));
            assert!(
                log.lock().unwrap().contains(&"capture:update_audio_none"),
                "failed republish must send UpdateAudio(None) to capture session"
            );
            {
                let active = mgr.active.as_ref().expect("active screen share");
                assert!(active.audio.is_none());
                assert_eq!(active.config.audio_mode, ScreenAudioMode::None);
                assert_eq!(
                    active.pending_audio_republish_mode,
                    Some(ScreenAudioMode::System)
                );
            }

            // Subsequent retry (e.g. on RoomEvent::Reconnected) must restore screen-share audio.
            let recovered = mgr
                .republish_audio_for_mode(room.as_ref(), EffectiveNetworkMode::Survival)
                .await
                .expect("retry after reconnect must succeed");
            assert!(recovered.iter().any(|e| matches!(
                e,
                WorkerEvent::ScreenShareUpdated {
                    audio_active: true,
                    ..
                }
            )));
            assert!(
                log.lock().unwrap().contains(&"capture:update_audio_other"),
                "retry must re-enable capture audio mode"
            );
            {
                let active = mgr.active.as_ref().expect("active screen share");
                assert!(active.audio.is_some());
                assert_eq!(active.config.audio_mode, ScreenAudioMode::System);
                assert_eq!(active.pending_audio_republish_mode, None);
            }

            let _ = mgr.stop_active(Some(room.as_ref())).await;
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn pop_latest_frame_drains_to_newest_and_counts_skipped() {
        let mut queue: DropOldestFrameQueue<u32> =
            DropOldestFrameQueue::new(SCREEN_FRAME_QUEUE_DEPTH);
        assert_eq!(pop_latest_frame(&mut queue), None);

        assert!(!queue.push(1));
        assert_eq!(pop_latest_frame(&mut queue), Some((1, 0)));
        assert!(queue.is_empty());

        assert!(!queue.push(10));
        assert!(!queue.push(20));
        assert_eq!(pop_latest_frame(&mut queue), Some((20, 1)));
        assert!(queue.is_empty());

        assert!(!queue.push(100));
        assert!(!queue.push(200));
        assert!(queue.push(300));
        assert_eq!(queue.dropped_count(), 1);
        assert_eq!(pop_latest_frame(&mut queue), Some((300, 1)));
        assert!(queue.is_empty());
    }
}
