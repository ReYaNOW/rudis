//! Isolated LiveKit media worker binary (`rudis-media-worker`, Fallback O2).
//!
//! Launched on-demand by [`rudis_rtc::LiveKitMediaEngine`] via `rudis-platform::ManagedChild` for
//! the duration of a call and terminated on `Leave` or `stdin` EOF so 100% of `libwebrtc` memory
//! and OS threads are returned to the OS when idle.

#[path = "media_worker/audio_io.rs"]
mod audio_io;
#[path = "media_worker/logging.rs"]
mod logging;
#[path = "media_worker/lowbw_data.rs"]
mod lowbw_data;
#[path = "media_worker/screen_share.rs"]
mod screen_share;
#[path = "media_worker/screen_share_remote.rs"]
mod screen_share_remote;

use std::collections::HashSet;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::DataPacket;
use livekit::id::TrackSid;
use livekit::options::{
    AudioEncoding, FecProtection, TrackPublishOptions, VideoCodec, VideoEncoderBackend,
    VideoEncoding, VideoPreset,
};
use livekit::prelude::{
    LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
    RoomOptions, TrackSource,
};
use livekit::track::{TrackKind, VideoQuality};
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions};
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nokhwa::pixel_format::RgbFormat;
use rudis_core::traits::{
    CallPipelineTelemetry, DeviceId, RemoteTrackKind as CoreRemoteTrackKind, RemoteVideoQuality,
    VideoSlot, VoiceMode,
};
use rudis_proto::models::{EffectiveNetworkMode, NetworkTransportClass};
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::{
    AudioIoMetrics, AudioWakeSignal, FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE, clamp_peer_gain,
};
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_CAMERA_ID, ShmVideoRing, WorkerCommand, WorkerEvent,
    decode_json_line, encode_json_line,
};
use rudis_rtc::screen_capture::fit_even_dimensions;
use rudis_rtc::stats::{
    InboundLossTracker, PipelineStatsTracker, ScreenBitrateTracker, ScreenEncoderStats,
    WebRtcQualitySample, extract_screen_stats, extract_webrtc_quality, update_active_speakers,
};
use rudis_rtc::video::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, DropOldestFrameQueue, I420Planes,
    MAX_FRAME_QUEUE_DEPTH, generate_synthetic_rgb24_frame, open_camera_720p, rgb24_to_premul_rgba,
};

use self::audio_io::{
    AudioSwitchOutcome, AudioSwitchTracker, AudioThreadControl, SharedAudioState,
    discard_audio_switch_outcome, open_initial_playout_thread, pump_remote_audio_stream,
    spawn_audio_capture_thread,
};
use self::lowbw_data::{
    DataReceivedAction, LowBwDataEngine, OutgoingDataPacket, TILE_PACING_INTERVAL,
};
use self::screen_share::{
    ScreenInternalEvent, ScreenShareManager, ScreenStartOutcome, ScreenUpdateOutcome,
    ScreenUpdateParams, probe_hw_h264_encoder,
};
use self::screen_share_remote::{
    RemoteScreenMetaTracker, RemoteTrackKind, RemoteTrackRegistry, RepublishAction,
    collect_screen_sources_for_ipc, parse_peer_uuid, parse_screen_track_nominal_fps,
    prepare_remote_rgba_for_shm, set_hw_h264_session_disabled,
};

const TARGET_MIXER_BUFFER_SAMPLES: usize = FRAME_SAMPLES_10MS * 2;
const MAX_MIXER_BUFFER_SAMPLES: usize = FRAME_SAMPLES_10MS * 5;
#[cfg(test)]
const TARGET_CAPTURE_PENDING_SAMPLES: usize = FRAME_SAMPLES_10MS;
const MAX_CAPTURE_PENDING_SAMPLES: usize = FRAME_SAMPLES_10MS * 4;
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_APM_STREAM_DELAY_MS: i32 = 40;
const MIC_LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(50);
const SYNTHETIC_TONE_FREQ_HZ: f64 = 440.0;
const SYNTHETIC_TONE_AMPLITUDE: f32 = 0.25;
const SYNTHETIC_CAMERA_WIDTH: u32 = 320;
const SYNTHETIC_CAMERA_HEIGHT: u32 = 240;
const SYNTHETIC_CAMERA_FRAME_INTERVAL: Duration = Duration::from_millis(66);
const STATS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const NATIVE_AUDIO_SOURCE_QUEUE_MS: u32 = 0;
const NATIVE_AUDIO_STREAM_QUEUE_FRAMES: usize = 2;
const MIC_NORMAL_MAX_BITRATE: u64 = 48_000;
const MIC_SURVIVAL_MAX_BITRATE: u64 = 12_000;
const CAMERA_NORMAL_MAX_BITRATE: u64 = 1_200_000;
const CAMERA_NORMAL_MAX_FPS: f64 = 30.0;
const CAMERA_SURVIVAL_WIDTH: u32 = 320;
const CAMERA_SURVIVAL_HEIGHT: u32 = 180;
const CAMERA_SURVIVAL_MAX_BITRATE: u64 = 32_000;
const CAMERA_SURVIVAL_MAX_FPS: f64 = 6.0;
const CAMERA_SURVIVAL_FRAME_INTERVAL: Duration = Duration::from_millis(167);

#[must_use]
fn build_room_options(effective_mode: EffectiveNetworkMode, probe_pending: bool) -> RoomOptions {
    let mut opts = RoomOptions::default();
    opts.dynacast = true;
    opts.auto_subscribe =
        !(probe_pending || matches!(effective_mode, EffectiveNetworkMode::Survival));
    opts
}

#[must_use]
fn build_mic_publish_options(mode: EffectiveNetworkMode) -> TrackPublishOptions {
    let (max_bitrate, red) = match mode {
        EffectiveNetworkMode::Normal => (MIC_NORMAL_MAX_BITRATE, true),
        EffectiveNetworkMode::Survival => (MIC_SURVIVAL_MAX_BITRATE, false),
    };
    TrackPublishOptions {
        source: TrackSource::Microphone,
        dtx: true,
        red,
        audio_encoding: Some(AudioEncoding { max_bitrate }),
        ..Default::default()
    }
}

#[must_use]
fn build_camera_publish_options(
    mode: EffectiveNetworkMode,
    width: u32,
    height: u32,
    hw_h264_available: bool,
) -> TrackPublishOptions {
    match mode {
        EffectiveNetworkMode::Normal => {
            let (video_codec, video_encoder) = if hw_h264_available {
                (VideoCodec::H264, VideoEncoderBackend::Hardware)
            } else {
                (VideoCodec::VP8, VideoEncoderBackend::Auto)
            };
            let max_dim = width.max(height);
            let (simulcast, simulcast_layers) = if max_dim >= 960 {
                (
                    true,
                    Some(vec![
                        VideoPreset {
                            width: 320,
                            height: 180,
                            encoding: VideoEncoding {
                                max_bitrate: 45_000,
                                max_framerate: 8.0,
                            },
                        },
                        VideoPreset {
                            width: 640,
                            height: 360,
                            encoding: VideoEncoding {
                                max_bitrate: 200_000,
                                max_framerate: 15.0,
                            },
                        },
                    ]),
                )
            } else if max_dim >= 480 {
                (
                    true,
                    Some(vec![VideoPreset {
                        width: 320,
                        height: 180,
                        encoding: VideoEncoding {
                            max_bitrate: 45_000,
                            max_framerate: 8.0,
                        },
                    }]),
                )
            } else {
                (false, None)
            };
            TrackPublishOptions {
                source: TrackSource::Camera,
                simulcast,
                simulcast_layers,
                video_codec,
                video_encoder,
                video_encoding: Some(VideoEncoding {
                    max_bitrate: CAMERA_NORMAL_MAX_BITRATE,
                    max_framerate: CAMERA_NORMAL_MAX_FPS,
                }),
                ..Default::default()
            }
        }
        EffectiveNetworkMode::Survival => TrackPublishOptions {
            source: TrackSource::Camera,
            simulcast: false,
            simulcast_layers: None,
            fec: FecProtection::DISABLED,
            video_codec: VideoCodec::AV1,
            video_encoding: Some(VideoEncoding {
                max_bitrate: CAMERA_SURVIVAL_MAX_BITRATE,
                max_framerate: CAMERA_SURVIVAL_MAX_FPS,
            }),
            ..Default::default()
        },
    }
}

fn map_livekit_source(source: TrackSource, kind: TrackKind) -> CoreRemoteTrackKind {
    match source {
        TrackSource::Microphone => CoreRemoteTrackKind::Microphone,
        TrackSource::Camera => CoreRemoteTrackKind::Camera,
        TrackSource::Screenshare => CoreRemoteTrackKind::ScreenShare,
        TrackSource::ScreenshareAudio => CoreRemoteTrackKind::ScreenShareAudio,
        TrackSource::Unknown => match kind {
            TrackKind::Audio => CoreRemoteTrackKind::Microphone,
            TrackKind::Video => CoreRemoteTrackKind::Camera,
        },
    }
}

fn emit_remote_participants_inventory(room: &Room) {
    for participant in room.remote_participants().values() {
        let Some(user_id) = parse_peer_uuid(participant.identity().as_str()) else {
            continue;
        };
        for pub_ in participant.track_publications().values() {
            let source = map_livekit_source(pub_.source(), pub_.kind());
            let dim = pub_.dimension();
            let fps = if matches!(source, CoreRemoteTrackKind::ScreenShare) {
                parse_screen_track_nominal_fps(&pub_.name()).unwrap_or(0)
            } else {
                0
            };
            emit_event(&WorkerEvent::RemoteTrackPublished {
                user_id,
                source,
                track_sid: pub_.sid().to_string(),
                width: dim.0,
                height: dim.1,
                fps,
            });
        }
    }
}

async fn publish_outgoing_data(room: &Room, pkt: OutgoingDataPacket) {
    let packet = DataPacket {
        payload: pkt.payload,
        topic: Some(pkt.topic.to_string()),
        reliable: pkt.reliable,
        destination_identities: pkt
            .destination_identities
            .into_iter()
            .map(|id| id.to_string().into())
            .collect(),
    };
    if let Err(err) = room.local_participant().publish_data(packet).await {
        tracing::debug!("failed to publish LiveKit data packet: {err}");
    }
}

struct CameraPublisherHandle {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
    track_sid: Option<livekit::id::TrackSid>,
}

impl CameraPublisherHandle {
    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CameraPublisherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ActiveCall {
    url: String,
    latest_token: String,
    effective_mode: EffectiveNetworkMode,
    network_transport: NetworkTransportClass,
    probe_pending: bool,
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera_device: Option<DeviceId>,
    camera_enabled: bool,
    disconnected: bool,
    reconnecting: bool,
    pending_profile_republish: bool,
    room: Option<Arc<Room>>,
    audio_source: Option<NativeAudioSource>,
    mic_track_sid: Option<TrackSid>,
    active_speakers: HashSet<Uuid>,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    capture_stop_flag: Arc<AtomicBool>,
    capture_wake: Arc<AudioWakeSignal>,
    playout_stop_flag: Arc<AtomicBool>,
    playout_output_wake: Arc<AudioWakeSignal>,
    capture_thread: Option<JoinHandle<()>>,
    playout_thread: Option<JoinHandle<()>>,
    capture_switch: AudioSwitchTracker,
    playout_switch: AudioSwitchTracker,
    camera_handle: Option<CameraPublisherHandle>,
    remote_tracks: RemoteTrackRegistry,
    screen_share: ScreenShareManager,
    lowbw_data: LowBwDataEngine,
    screen_bitrate_tracker: ScreenBitrateTracker,
    last_screen_stats: ScreenEncoderStats,
    last_quality_transport: String,
    last_quality: Option<WebRtcQualitySample>,
    inbound_loss_tracker: InboundLossTracker,
    pipeline_stats_tracker: PipelineStatsTracker,
}

impl ActiveCall {
    async fn teardown_room_streams(&mut self, disconnect_screen_reason: Option<&str>) {
        if let Some(pending_in) = self.capture_switch.cancel_pending() {
            self.audio_in = pending_in;
        }
        if let Some(pending_out) = self.playout_switch.cancel_pending() {
            self.audio_out = pending_out;
        }
        self.capture_stop_flag.store(true, Ordering::Release);
        self.capture_wake.notify_blocking();
        self.playout_stop_flag.store(true, Ordering::Release);
        self.playout_output_wake.notify_blocking();
        self.audio_state.rx_wake.notify_blocking();
        let was_sharing = self.screen_share.stop_active(self.room.as_deref()).await;
        self.lowbw_data.on_screen_share_stopped();
        if was_sharing && let Some(reason) = disconnect_screen_reason {
            emit_event(&WorkerEvent::ScreenShareStopped {
                reason: Some(reason.to_string()),
            });
        }
        if let Some(mut cam) = self.camera_handle.take() {
            cam.stop();
        }
        self.remote_tracks.clear_all(&self.audio_state);
        if let Some(handle) = self.capture_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
        if let Some(handle) = self.playout_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
        self.audio_source = None;
        self.mic_track_sid = None;
        self.active_speakers.clear();
        self.last_quality_transport.clear();
        self.last_quality = None;
        self.inbound_loss_tracker.reset();
        self.screen_bitrate_tracker.reset();
        self.last_screen_stats = ScreenEncoderStats::default();
        self.pipeline_stats_tracker.reset();
        self.audio_metrics.reset();
        if let Some(room) = self.room.take() {
            let _ = room.close().await;
        }
    }

    async fn reconnect(&mut self) -> Result<mpsc::UnboundedReceiver<RoomEvent>, String> {
        self.teardown_room_streams(None).await;
        let connected = connect_and_publish(ConnectConfig {
            url: &self.url,
            token: &self.latest_token,
            effective_mode: self.effective_mode,
            probe_pending: self.probe_pending,
            audio_in: self.audio_in.clone(),
            camera_enabled: self.camera_enabled,
            camera_device: self.camera_device.clone(),
            audio_state: Arc::clone(&self.audio_state),
            audio_metrics: Arc::clone(&self.audio_metrics),
            shm_writer: Arc::clone(&self.shm_writer),
        })
        .await?;
        let (playout_stop_flag, playout_output_wake, playout_thread) = open_initial_playout_thread(
            self.audio_out.clone(),
            Arc::clone(&self.audio_state),
            Arc::clone(&self.audio_metrics),
        )
        .await;
        self.room = Some(Arc::new(connected.room));
        self.audio_source = Some(connected.audio_source);
        self.mic_track_sid = Some(connected.mic_track_sid);
        self.capture_stop_flag = connected.capture_stop_flag;
        self.capture_wake = connected.capture_wake;
        self.capture_thread = connected.capture_thread;
        self.playout_stop_flag = playout_stop_flag;
        self.playout_output_wake = playout_output_wake;
        self.playout_thread = playout_thread;
        self.camera_handle = connected.camera_handle;
        self.disconnected = false;
        self.reconnecting = false;
        self.pending_profile_republish = false;
        Ok(connected.rx)
    }

    async fn shutdown(mut self) {
        self.teardown_room_streams(None).await;
    }
}

fn emit_event(event: &WorkerEvent) {
    match encode_json_line(event) {
        Ok(line) => {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.flush();
        }
        Err(err) => {
            tracing::warn!("dropping worker IPC event: encode_json_line failed: {err}");
        }
    }
}

fn main() {
    let _ = logging::init_worker_logging();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            emit_event(&WorkerEvent::Error {
                message: format!("failed to build tokio runtime: {err}"),
            });
            std::process::exit(1);
        }
    };

    if let Err(err) = runtime.block_on(async { tokio::spawn(run_worker()).await }) {
        emit_event(&WorkerEvent::Error {
            message: format!("media worker task failed: {err}"),
        });
        std::process::exit(1);
    }
}

async fn run_worker() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCommand>();
    let (switch_tx, mut switch_rx) = mpsc::unbounded_channel::<AudioSwitchOutcome>();
    let (screen_start_tx, mut screen_start_rx) = mpsc::unbounded_channel::<ScreenStartOutcome>();
    let (screen_update_tx, mut screen_update_rx) = mpsc::unbounded_channel::<ScreenUpdateOutcome>();
    let (screen_internal_tx, mut screen_internal_rx) =
        mpsc::unbounded_channel::<ScreenInternalEvent>();
    spawn_stdin_reader(cmd_tx);
    emit_event(&WorkerEvent::Ready);

    let mut active_call: Option<ActiveCall> = None;
    let mut room_events: Option<mpsc::UnboundedReceiver<RoomEvent>> = None;
    let mut stats_interval = tokio::time::interval(STATS_POLL_INTERVAL);
    stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tile_pace_interval = tokio::time::interval(TILE_PACING_INTERVAL);
    tile_pace_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(WorkerCommand::Leave) => {
                        if let Some(call) = active_call.take() {
                            call.shutdown().await;
                        }
                        break;
                    }
                    Some(WorkerCommand::Join {
                        url,
                        token,
                        local_user_id,
                        with_video,
                        audio_in,
                        audio_out,
                        camera,
                        shm_path,
                        voice_mode,
                        mic_muted,
                        deafened,
                        input_gain,
                        master_output_volume,
                        ai_noise_suppression,
                        effective_mode,
                        probe_pending,
                    }) => {
                        room_events = None;
                        if let Some(prev) = active_call.take() {
                            prev.shutdown().await;
                        }
                        let cfg = JoinConfig {
                            url,
                            token,
                            local_user_id,
                            with_video,
                            audio_in,
                            audio_out,
                            camera,
                            shm_path,
                            voice_mode,
                            mic_muted,
                            deafened,
                            input_gain,
                            master_output_volume,
                            ai_noise_suppression,
                            effective_mode,
                            probe_pending,
                        };
                        match Box::pin(start_call(cfg)).await {
                            Ok((call, rx)) => {
                                emit_event(&WorkerEvent::Connected);
                                if let Some(room) = call.room.as_deref() {
                                    emit_remote_participants_inventory(room);
                                }
                                active_call = Some(call);
                                room_events = Some(rx);
                            }
                            Err(msg) => {
                                emit_event(&WorkerEvent::Error { message: msg });
                            }
                        }
                    }
                    Some(WorkerCommand::ListScreenSources) => {
                        tokio::task::spawn_blocking(|| {
                            let (video, audio, video_err) = collect_screen_sources_for_ipc();
                            emit_event(&WorkerEvent::ScreenSourcesUpdated { video, audio });
                            if let Some(message) = video_err {
                                emit_event(&WorkerEvent::Error { message });
                            }
                        });
                    }
                    Some(WorkerCommand::SetHwH264Disabled { disabled }) => {
                        set_hw_h264_session_disabled(disabled);
                    }
                    Some(other) => {
                        if let Some(call) = active_call.as_mut() {
                            Box::pin(handle_runtime_command(
                                call,
                                &mut room_events,
                                &switch_tx,
                                &screen_start_tx,
                                &screen_update_tx,
                                other,
                            ))
                            .await;
                        }
                    }
                }
            }
            Some(outcome) = switch_rx.recv() => {
                if let Some(call) = active_call.as_mut() {
                    call.complete_audio_switch(outcome).await;
                } else {
                    discard_audio_switch_outcome(outcome);
                }
            }
            Some(outcome) = screen_start_rx.recv() => {
                if let Some(call) = active_call.as_mut() {
                    let events = call
                        .screen_share
                        .complete_start(
                            outcome,
                            call.room.as_deref(),
                            call.disconnected,
                            Arc::clone(&call.shm_writer),
                            screen_internal_tx.clone(),
                            probe_hw_h264_encoder(),
                        )
                        .await;
                    if !call.screen_share.has_active_share() {
                        call.lowbw_data.on_screen_share_stopped();
                    }
                    if !events.is_empty() {
                        call.screen_bitrate_tracker.reset();
                        call.last_screen_stats = ScreenEncoderStats::default();
                    }
                    for ev in events {
                        emit_event(&ev);
                    }
                } else if let Ok(mut session) = outcome.result {
                    let _ = tokio::task::spawn_blocking(move || session.stop()).await;
                }
            }
            Some(outcome) = screen_update_rx.recv() => {
                if let Some(call) = active_call.as_mut() {
                    let events = call.screen_share.complete_update(
                        outcome,
                        call.room.clone(),
                        call.disconnected,
                    );
                    if !call.screen_share.has_active_share() {
                        call.lowbw_data.on_screen_share_stopped();
                    }
                    if !events.is_empty() {
                        call.screen_bitrate_tracker.reset();
                        call.last_screen_stats = ScreenEncoderStats::default();
                    }
                    for ev in events {
                        emit_event(&ev);
                    }
                }
            }
            Some(internal_ev) = screen_internal_rx.recv() => {
                if let Some(call) = active_call.as_mut() {
                    let events = call
                        .screen_share
                        .handle_internal_event(call.room.as_deref(), internal_ev)
                        .await;
                    if !call.screen_share.has_active_share() {
                        call.lowbw_data.on_screen_share_stopped();
                        call.screen_bitrate_tracker.reset();
                        call.last_screen_stats = ScreenEncoderStats::default();
                    }
                    for ev in events {
                        emit_event(&ev);
                    }
                }
            }
            ev = recv_room_event(&mut room_events) => {
                let Some(event) = ev else {
                    room_events = None;
                    if let Some(call) = active_call.as_mut()
                        && !call.disconnected
                    {
                        call.teardown_room_streams(Some("Соединение прервано")).await;
                        on_room_disconnected(
                            &mut call.reconnecting,
                            &mut call.disconnected,
                            &mut call.pending_profile_republish,
                        );
                        emit_event(&WorkerEvent::Disconnected {
                            reason: "room_event_channel_closed".to_string(),
                        });
                    }
                    continue;
                };
                if let Some(call) = active_call.as_mut() {
                    let disconnected_reason = Box::pin(handle_room_event(call, event)).await;
                    if let Some(reason) = disconnected_reason {
                        room_events = None;
                        call.teardown_room_streams(Some("Соединение прервано")).await;
                        on_room_disconnected(
                            &mut call.reconnecting,
                            &mut call.disconnected,
                            &mut call.pending_profile_republish,
                        );
                        emit_event(&WorkerEvent::Disconnected { reason });
                    }
                }
            }
            _ = stats_interval.tick(), if active_call.as_ref().is_some_and(|c| c.room.is_some()) => {
                if let Some(call) = active_call.as_mut() {
                    let stats = match call.room.as_ref() {
                        Some(room) => tokio::time::timeout(
                            Duration::from_millis(1500),
                            room.get_stats(),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok),
                        None => None,
                    };
                    if let Some(screen_track) = call.screen_share.video_track().cloned() {
                        if let Some(track_stats) = tokio::time::timeout(
                            Duration::from_millis(1500),
                            screen_track.get_stats(),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        {
                            call.last_screen_stats = extract_screen_stats(
                                &track_stats,
                                &mut call.screen_bitrate_tracker,
                            );
                        }
                    } else {
                        call.last_screen_stats = ScreenEncoderStats::default();
                    }
                    let mut telemetry = if let Some(stats) = stats.as_ref() {
                        if let Some(sample) =
                            extract_webrtc_quality(stats, &mut call.inbound_loss_tracker)
                        {
                            call.last_quality = Some(sample);
                            emit_event(&WorkerEvent::ConnectionQualityChanged {
                                rtt_ms: sample.rtt_ms,
                                jitter_ms: sample.jitter_ms,
                                loss_pct: sample.loss_pct,
                                transport: call.last_quality_transport.clone(),
                                screen_codec: call.last_screen_stats.codec.clone(),
                                screen_hw_encoder: call.last_screen_stats.hw_encoder,
                                screen_bitrate_kbps: call.last_screen_stats.bitrate_kbps,
                                available_incoming_bitrate_kbps: sample
                                    .available_incoming_bitrate_kbps,
                            });
                        }
                        call.pipeline_stats_tracker.extract(stats)
                    } else {
                        CallPipelineTelemetry {
                            video_dropped_frames: call
                                .pipeline_stats_tracker
                                .cumulative_webrtc_video_dropped(),
                            ..CallPipelineTelemetry::default()
                        }
                    };
                    call.audio_metrics.apply_to_telemetry(&mut telemetry);
                    emit_event(&WorkerEvent::PipelineTelemetry { telemetry });
                }
            }
            _ = tile_pace_interval.tick(), if active_call.as_ref().is_some_and(|c| c.room.is_some() && c.lowbw_data.needs_pacing()) => {
                if let Some(call) = active_call.as_mut()
                    && let Some(room) = call.room.as_ref()
                {
                    let speech_active = !call.active_speakers.is_empty();
                    let outgoing = call.lowbw_data.poll_outgoing(speech_active, Instant::now());
                    for pkt in outgoing {
                        publish_outgoing_data(room, pkt).await;
                    }
                }
            }
        }
    }
}

async fn recv_room_event(rx: &mut Option<mpsc::UnboundedReceiver<RoomEvent>>) -> Option<RoomEvent> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

enum IpcLineRead {
    Eof,
    Line,
    Oversized,
}

fn read_bounded_ipc_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<IpcLineRead> {
    buf.clear();
    let limit = (MAX_IPC_LINE_BYTES + 1) as u64;
    let n = reader.by_ref().take(limit).read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(IpcLineRead::Eof);
    }
    if buf.len() > MAX_IPC_LINE_BYTES {
        if !buf.ends_with(b"\n") {
            loop {
                let chunk = match reader.fill_buf() {
                    Ok(chunk) => chunk,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                };
                if chunk.is_empty() {
                    break;
                }
                if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = chunk.len();
                reader.consume(len);
            }
        }
        return Ok(IpcLineRead::Oversized);
    }
    Ok(IpcLineRead::Line)
}

fn spawn_stdin_reader(cmd_tx: mpsc::UnboundedSender<WorkerCommand>) {
    let _ = thread::Builder::new()
        .name("rudis-worker-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut buf = Vec::new();
            loop {
                match read_bounded_ipc_line(&mut reader, &mut buf) {
                    Ok(IpcLineRead::Eof) => break,
                    Ok(IpcLineRead::Oversized) => {
                        emit_event(&WorkerEvent::Error {
                            message: format!(
                                "invalid IPC command: line exceeds {MAX_IPC_LINE_BYTES} bytes"
                            ),
                        });
                    }
                    Ok(IpcLineRead::Line) => match std::str::from_utf8(&buf) {
                        Ok(line) => match decode_json_line::<WorkerCommand>(line) {
                            Ok(cmd) => {
                                let is_leave = matches!(cmd, WorkerCommand::Leave);
                                if cmd_tx.send(cmd).is_err() || is_leave {
                                    break;
                                }
                            }
                            Err(err) => {
                                emit_event(&WorkerEvent::Error {
                                    message: format!("invalid IPC command: {err}"),
                                });
                            }
                        },
                        Err(err) => {
                            emit_event(&WorkerEvent::Error {
                                message: format!("invalid IPC command: {err}"),
                            });
                        }
                    },
                    Err(_) => break,
                }
            }
        });
}

struct JoinConfig {
    url: String,
    token: String,
    local_user_id: Uuid,
    with_video: bool,
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera: Option<DeviceId>,
    shm_path: String,
    voice_mode: VoiceMode,
    mic_muted: bool,
    deafened: bool,
    input_gain: f32,
    master_output_volume: f32,
    ai_noise_suppression: bool,
    effective_mode: EffectiveNetworkMode,
    probe_pending: bool,
}

struct ConnectConfig<'a> {
    url: &'a str,
    token: &'a str,
    effective_mode: EffectiveNetworkMode,
    probe_pending: bool,
    audio_in: Option<DeviceId>,
    camera_enabled: bool,
    camera_device: Option<DeviceId>,
    audio_state: Arc<SharedAudioState>,
    audio_metrics: Arc<AudioIoMetrics>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
}

struct ConnectedStreams {
    room: Room,
    rx: mpsc::UnboundedReceiver<RoomEvent>,
    audio_source: NativeAudioSource,
    mic_track_sid: TrackSid,
    capture_stop_flag: Arc<AtomicBool>,
    capture_wake: Arc<AudioWakeSignal>,
    capture_thread: Option<JoinHandle<()>>,
    camera_handle: Option<CameraPublisherHandle>,
}

async fn connect_and_publish(cfg: ConnectConfig<'_>) -> Result<ConnectedStreams, String> {
    let room_opts = build_room_options(cfg.effective_mode, cfg.probe_pending);
    let (room, rx) = Room::connect(cfg.url, cfg.token, room_opts)
        .await
        .map_err(|err| format!("LiveKit connect failed: {err}"))?;

    let audio_source = NativeAudioSource::new(
        AudioSourceOptions::default(),
        TARGET_SAMPLE_RATE,
        1,
        NATIVE_AUDIO_SOURCE_QUEUE_MS,
    );
    let local_audio = LocalAudioTrack::create_audio_track(
        "microphone",
        RtcAudioSource::Native(audio_source.clone()),
    );
    let publish_opts = build_mic_publish_options(cfg.effective_mode);
    let mic_pub = match room
        .local_participant()
        .publish_track(LocalTrack::Audio(local_audio), publish_opts)
        .await
    {
        Ok(pub_handle) => pub_handle,
        Err(err) => {
            let _ = room.close().await;
            return Err(format!("failed to publish local audio track: {err}"));
        }
    };
    let mic_track_sid = mic_pub.sid();

    let capture_stop_flag = Arc::new(AtomicBool::new(false));
    let capture_wake = Arc::new(AudioWakeSignal::new());
    let capture_stop_for_open = Arc::clone(&capture_stop_flag);
    let capture_wake_for_open = Arc::clone(&capture_wake);
    let audio_source_for_open = audio_source.clone();
    let audio_metrics_for_cap = Arc::clone(&cfg.audio_metrics);
    let rt_handle = tokio::runtime::Handle::current();
    let capture_thread = match tokio::task::spawn_blocking(move || {
        spawn_audio_capture_thread(
            cfg.audio_in,
            audio_source_for_open,
            cfg.audio_state,
            audio_metrics_for_cap,
            AudioThreadControl {
                stop_flag: capture_stop_for_open,
                activate_flag: Arc::new(AtomicBool::new(true)),
                wake: capture_wake_for_open,
            },
            rt_handle,
        )
    })
    .await
    {
        Ok(Ok(handle)) => Some(handle),
        Ok(Err(err)) => {
            tracing::warn!("initial audio capture stream unavailable: {err}");
            None
        }
        Err(err) => {
            tracing::warn!("initial audio capture task panicked: {err}");
            None
        }
    };

    let camera_handle = if cfg.camera_enabled {
        match start_camera_publisher(
            &room,
            cfg.camera_device,
            cfg.effective_mode,
            cfg.shm_writer,
            Arc::clone(&cfg.audio_metrics),
        )
        .await
        {
            Ok(handle) => Some(handle),
            Err(msg) => {
                emit_event(&WorkerEvent::Error { message: msg });
                None
            }
        }
    } else {
        None
    };

    Ok(ConnectedStreams {
        room,
        rx,
        audio_source,
        mic_track_sid,
        capture_stop_flag,
        capture_wake,
        capture_thread,
        camera_handle,
    })
}

async fn start_call(
    cfg: JoinConfig,
) -> Result<(ActiveCall, mpsc::UnboundedReceiver<RoomEvent>), String> {
    let JoinConfig {
        url,
        token,
        local_user_id,
        with_video,
        audio_in,
        audio_out,
        camera,
        shm_path,
        voice_mode,
        mic_muted,
        deafened,
        input_gain,
        master_output_volume,
        ai_noise_suppression,
        effective_mode,
        probe_pending,
    } = cfg;
    let shm_ring = ShmVideoRing::open(Path::new(&shm_path))
        .map_err(|err| format!("failed to open shm video ring '{shm_path}': {err}"))?;
    let shm_writer = Arc::new(Mutex::new(shm_ring));

    let audio_state = Arc::new(SharedAudioState::new(
        voice_mode,
        mic_muted,
        deafened,
        input_gain,
        master_output_volume,
        ai_noise_suppression,
    ));
    let audio_metrics = Arc::new(AudioIoMetrics::new());
    let connected = connect_and_publish(ConnectConfig {
        url: &url,
        token: &token,
        effective_mode,
        probe_pending,
        audio_in: audio_in.clone(),
        camera_enabled: with_video,
        camera_device: camera.clone(),
        audio_state: Arc::clone(&audio_state),
        audio_metrics: Arc::clone(&audio_metrics),
        shm_writer: Arc::clone(&shm_writer),
    })
    .await?;

    let (playout_stop_flag, playout_output_wake, playout_thread) = open_initial_playout_thread(
        audio_out.clone(),
        Arc::clone(&audio_state),
        Arc::clone(&audio_metrics),
    )
    .await;

    let lowbw_data = LowBwDataEngine::new(local_user_id);
    let mut screen_share = ScreenShareManager::default();
    screen_share.set_effective_mode(effective_mode);
    screen_share.set_tile_encoder(lowbw_data.encoder_hook());

    Ok((
        ActiveCall {
            url,
            latest_token: token,
            effective_mode,
            network_transport: NetworkTransportClass::Unknown,
            probe_pending,
            audio_in,
            audio_out,
            camera_device: camera,
            camera_enabled: with_video,
            disconnected: false,
            reconnecting: false,
            pending_profile_republish: false,
            room: Some(Arc::new(connected.room)),
            audio_source: Some(connected.audio_source),
            mic_track_sid: Some(connected.mic_track_sid),
            active_speakers: HashSet::new(),
            audio_state,
            audio_metrics,
            shm_writer,
            capture_stop_flag: connected.capture_stop_flag,
            capture_wake: connected.capture_wake,
            playout_stop_flag,
            playout_output_wake,
            capture_thread: connected.capture_thread,
            playout_thread,
            capture_switch: AudioSwitchTracker::default(),
            playout_switch: AudioSwitchTracker::default(),
            camera_handle: connected.camera_handle,
            remote_tracks: RemoteTrackRegistry::default(),
            screen_share,
            lowbw_data,
            screen_bitrate_tracker: ScreenBitrateTracker::default(),
            last_screen_stats: ScreenEncoderStats::default(),
            last_quality_transport: String::new(),
            last_quality: None,
            inbound_loss_tracker: InboundLossTracker::default(),
            pipeline_stats_tracker: PipelineStatsTracker::new(),
        },
        connected.rx,
    ))
}

async fn handle_runtime_command(
    call: &mut ActiveCall,
    room_events: &mut Option<mpsc::UnboundedReceiver<RoomEvent>>,
    switch_tx: &mpsc::UnboundedSender<AudioSwitchOutcome>,
    screen_start_tx: &mpsc::UnboundedSender<ScreenStartOutcome>,
    screen_update_tx: &mpsc::UnboundedSender<ScreenUpdateOutcome>,
    cmd: WorkerCommand,
) {
    match cmd {
        WorkerCommand::RefreshToken { token } => {
            call.latest_token = token;
            if call.disconnected {
                match call.reconnect().await {
                    Ok(new_rx) => {
                        *room_events = Some(new_rx);
                        emit_event(&WorkerEvent::Connected);
                        if let Some(room) = call.room.as_deref() {
                            emit_remote_participants_inventory(room);
                            if let Some(pkt) = call.lowbw_data.resend_active_subscription() {
                                publish_outgoing_data(room, pkt).await;
                            }
                        }
                    }
                    Err(msg) => {
                        *room_events = None;
                        on_room_disconnected(
                            &mut call.reconnecting,
                            &mut call.disconnected,
                            &mut call.pending_profile_republish,
                        );
                        emit_event(&WorkerEvent::Error {
                            message: format!("reconnect after token refresh failed: {msg}"),
                        });
                    }
                }
            }
        }
        WorkerCommand::SetMicMuted { muted } => {
            call.audio_state.set_mic_muted(muted);
        }
        WorkerCommand::SetDeafened { deafened } => {
            call.audio_state.set_deafened(deafened);
        }
        WorkerCommand::SetVoiceMode { mode } => {
            if let Ok(mut gate) = call.audio_state.voice_gate.lock() {
                gate.set_mode(mode);
            }
        }
        WorkerCommand::SetInputGain { gain } => {
            call.audio_state.set_input_gain(gain);
        }
        WorkerCommand::SetMasterOutputVolume { gain } => {
            call.audio_state.set_master_output_volume(gain);
        }
        WorkerCommand::SetAiNoiseSuppression { enabled } => {
            call.audio_state.set_ai_noise_suppression(enabled);
        }
        WorkerCommand::SetPeerVolume { user_id, gain } => {
            if let Ok(mut mixer) = call.audio_state.rx_mixer.lock() {
                mixer.peer_volumes.insert(user_id, clamp_peer_gain(gain));
            }
        }
        WorkerCommand::SetCameraEnabled { enabled, device_id } => {
            call.camera_enabled = enabled;
            let resolved_device = update_camera_device(&mut call.camera_device, device_id);
            if let Some(mut existing) = call.camera_handle.take() {
                existing.stop();
                if let Some(sid) = &existing.track_sid
                    && let Some(room) = call.room.as_ref()
                {
                    let _ = room.local_participant().unpublish_track(sid).await;
                }
            }
            if enabled && let Some(room) = call.room.as_deref() {
                match start_camera_publisher(
                    room,
                    resolved_device,
                    call.effective_mode,
                    Arc::clone(&call.shm_writer),
                    Arc::clone(&call.audio_metrics),
                )
                .await
                {
                    Ok(handle) => call.camera_handle = Some(handle),
                    Err(msg) => emit_event(&WorkerEvent::Error { message: msg }),
                }
            }
        }
        WorkerCommand::SetAudioInput { device_id } => {
            call.begin_audio_capture_switch(device_id, switch_tx.clone());
        }
        WorkerCommand::SetAudioOutput { device_id } => {
            call.begin_audio_playout_switch(device_id, switch_tx.clone());
        }
        WorkerCommand::StartScreenShare { config } => {
            let _ = call.screen_share.stop_active(call.room.as_deref()).await;
            call.lowbw_data.on_screen_share_stopped();
            call.screen_bitrate_tracker.reset();
            call.last_screen_stats = ScreenEncoderStats::default();
            if call.disconnected || call.room.is_none() {
                emit_event(&WorkerEvent::ScreenShareStopped {
                    reason: Some("Нет активного подключения к звонку".to_string()),
                });
                return;
            }
            let _ = call
                .screen_share
                .begin_start(config, screen_start_tx.clone());
        }
        WorkerCommand::UpdateScreenShare {
            resolution,
            fps,
            content_type,
            audio_mode,
        } => {
            if let Some(room) = call.room.clone()
                && !call.disconnected
                && call
                    .screen_share
                    .begin_update(
                        room,
                        ScreenUpdateParams {
                            resolution,
                            fps,
                            content_type,
                            audio_mode,
                        },
                        probe_hw_h264_encoder(),
                        screen_update_tx.clone(),
                    )
                    .is_none()
            {
                tracing::warn!("ignoring UpdateScreenShare: no active or pending screen share");
            }
        }
        WorkerCommand::StopScreenShare => {
            let stopped = call.screen_share.stop_active(call.room.as_deref()).await;
            call.lowbw_data.on_screen_share_stopped();
            call.screen_bitrate_tracker.reset();
            call.last_screen_stats = ScreenEncoderStats::default();
            if stopped {
                emit_event(&WorkerEvent::ScreenShareStopped { reason: None });
            }
        }
        WorkerCommand::SetScreenShareVolume { user_id, gain } => {
            if let Ok(mut mixer) = call.audio_state.rx_mixer.lock() {
                mixer.screen_volumes.insert(user_id, clamp_peer_gain(gain));
            }
        }
        WorkerCommand::ForcePttRelease => {
            if let Ok(mut gate) = call.audio_state.voice_gate.lock() {
                gate.force_release();
            }
        }
        WorkerCommand::SetNetworkProfile {
            mode,
            transport,
            probe_pending,
        } => {
            call.network_transport = transport;
            call.probe_pending = probe_pending;
            call.screen_share.set_effective_mode(mode);

            if let ProfileRepublishDecision::Republish(target_mode) = plan_set_network_profile(
                &mut call.effective_mode,
                call.reconnecting,
                call.disconnected,
                &mut call.pending_profile_republish,
                mode,
            ) {
                republish_tracks_for_mode(call, target_mode).await;
            }
        }
        WorkerCommand::SetRemoteTrackSubscription {
            user_id,
            track_sid,
            subscribed,
            quality,
            disable_fec,
        } => {
            if let Some(room) = call.room.as_deref() {
                for participant in room.remote_participants().values() {
                    if parse_peer_uuid(participant.identity().as_str()) != Some(user_id) {
                        continue;
                    }
                    for pub_ in participant.track_publications().values() {
                        if pub_.sid().as_str() != track_sid {
                            continue;
                        }
                        pub_.set_subscribed(subscribed);
                        if pub_.kind() == TrackKind::Video {
                            if let Some(q) = quality {
                                let lk_q = match q {
                                    RemoteVideoQuality::Low => VideoQuality::Low,
                                    RemoteVideoQuality::Medium => VideoQuality::Medium,
                                    RemoteVideoQuality::High => VideoQuality::High,
                                };
                                pub_.set_video_quality(lk_q);
                            }
                            pub_.set_fec_protection(if disable_fec {
                                FecProtection::DISABLED
                            } else {
                                FecProtection::adaptive()
                            });
                        }
                    }
                }
            }
        }
        WorkerCommand::SetTileScreenSubscription { subscription } => {
            let outgoing = call.lowbw_data.set_tile_subscription(subscription);
            if let Some(room) = call.room.as_deref() {
                for pkt in outgoing {
                    publish_outgoing_data(room, pkt).await;
                }
            }
        }
        WorkerCommand::SendRoomData {
            topic,
            payload,
            reliable,
            destination_identities,
        } => {
            if let Some(room) = call.room.as_deref() {
                let packet = DataPacket {
                    payload,
                    topic: Some(topic),
                    reliable,
                    destination_identities: destination_identities
                        .into_iter()
                        .map(|id| id.to_string().into())
                        .collect(),
                };
                if let Err(err) = room.local_participant().publish_data(packet).await {
                    tracing::debug!("failed to send room data: {err}");
                }
            }
        }
        WorkerCommand::Join { .. }
        | WorkerCommand::Leave
        | WorkerCommand::ListScreenSources
        | WorkerCommand::SetHwH264Disabled { .. } => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileRepublishDecision {
    None,
    Republish(EffectiveNetworkMode),
}

fn plan_set_network_profile(
    effective_mode: &mut EffectiveNetworkMode,
    reconnecting: bool,
    disconnected: bool,
    pending_profile_republish: &mut bool,
    new_mode: EffectiveNetworkMode,
) -> ProfileRepublishDecision {
    let mode_changed = *effective_mode != new_mode;
    *effective_mode = new_mode;
    if disconnected {
        *pending_profile_republish = false;
        return ProfileRepublishDecision::None;
    }
    if reconnecting {
        if mode_changed {
            *pending_profile_republish = true;
        }
        return ProfileRepublishDecision::None;
    }
    if mode_changed {
        *pending_profile_republish = false;
        ProfileRepublishDecision::Republish(new_mode)
    } else {
        ProfileRepublishDecision::None
    }
}

fn on_room_reconnecting(reconnecting: &mut bool) {
    *reconnecting = true;
}

fn on_room_reconnected(
    effective_mode: EffectiveNetworkMode,
    reconnecting: &mut bool,
    disconnected: bool,
    pending_profile_republish: &mut bool,
) -> ProfileRepublishDecision {
    *reconnecting = false;
    if !disconnected && *pending_profile_republish {
        *pending_profile_republish = false;
        ProfileRepublishDecision::Republish(effective_mode)
    } else {
        *pending_profile_republish = false;
        ProfileRepublishDecision::None
    }
}

fn on_room_disconnected(
    reconnecting: &mut bool,
    disconnected: &mut bool,
    pending_profile_republish: &mut bool,
) {
    *reconnecting = false;
    *disconnected = true;
    *pending_profile_republish = false;
}

fn on_profile_republish_failed(disconnected: bool, pending_profile_republish: &mut bool) {
    if !disconnected {
        *pending_profile_republish = true;
    }
}

async fn republish_tracks_for_mode(call: &mut ActiveCall, mode: EffectiveNetworkMode) {
    let mut had_failure = false;

    // Controlled microphone republish ONLY when effective_mode actually changes or recovering.
    if let (Some(room), Some(audio_source)) = (call.room.as_deref(), call.audio_source.clone()) {
        if let Some(old_sid) = call.mic_track_sid.take() {
            let _ = room.local_participant().unpublish_track(&old_sid).await;
        }
        let local_audio =
            LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(audio_source));
        let opts = build_mic_publish_options(mode);
        match room
            .local_participant()
            .publish_track(LocalTrack::Audio(local_audio), opts)
            .await
        {
            Ok(pub_handle) => call.mic_track_sid = Some(pub_handle.sid()),
            Err(err) => {
                had_failure = true;
                emit_event(&WorkerEvent::Error {
                    message: format!("failed to republish microphone for {mode:?}: {err}"),
                });
            }
        }
    }

    // Republish local camera with new profile if currently enabled.
    if call.camera_enabled
        && let Some(room) = call.room.as_deref()
    {
        if let Some(mut existing) = call.camera_handle.take() {
            existing.stop();
            if let Some(sid) = &existing.track_sid {
                let _ = room.local_participant().unpublish_track(sid).await;
            }
        }
        match start_camera_publisher(
            room,
            call.camera_device.clone(),
            mode,
            Arc::clone(&call.shm_writer),
            Arc::clone(&call.audio_metrics),
        )
        .await
        {
            Ok(handle) => call.camera_handle = Some(handle),
            Err(msg) => {
                had_failure = true;
                emit_event(&WorkerEvent::Error { message: msg });
            }
        }
    }

    // Republish active screen-share audio with the new network profile
    // (96 kbps dtx=true red=true on Normal, 16 kbps dtx=true red=false on Survival).
    if let Some(room) = call.room.as_deref() {
        match call.screen_share.republish_audio_for_mode(room, mode).await {
            Ok(events) => {
                for ev in events {
                    emit_event(&ev);
                }
            }
            Err(err) => {
                had_failure = true;
                for ev in err.events {
                    emit_event(&ev);
                }
                emit_event(&WorkerEvent::Error {
                    message: format!(
                        "failed to republish screen-share audio for {mode:?}: {}",
                        err.message
                    ),
                });
            }
        }
    }

    if had_failure {
        on_profile_republish_failed(call.disconnected, &mut call.pending_profile_republish);
    }
}

fn update_camera_device(
    current: &mut Option<DeviceId>,
    device_id: Option<DeviceId>,
) -> Option<DeviceId> {
    if device_id.is_some() {
        *current = device_id;
    }
    current.clone()
}

fn resync_local_track_sid(
    mic_track_sid: &mut Option<TrackSid>,
    camera_track_sid: Option<&mut Option<TrackSid>>,
    source: TrackSource,
    previous_sid: &TrackSid,
    new_sid: TrackSid,
) {
    match source {
        TrackSource::Microphone if mic_track_sid.as_ref() == Some(previous_sid) => {
            *mic_track_sid = Some(new_sid);
        }
        TrackSource::Camera => {
            if let Some(cam_sid) = camera_track_sid
                && cam_sid.as_ref() == Some(previous_sid)
            {
                *cam_sid = Some(new_sid);
            }
        }
        _ => {}
    }
}

async fn handle_room_event(call: &mut ActiveCall, event: RoomEvent) -> Option<String> {
    match event {
        RoomEvent::Connected { .. } => {
            call.reconnecting = false;
            emit_event(&WorkerEvent::Connected);
            if let Some(room) = call.room.as_deref() {
                emit_remote_participants_inventory(room);
            }
        }
        RoomEvent::Reconnected => {
            let republish_decision = on_room_reconnected(
                call.effective_mode,
                &mut call.reconnecting,
                call.disconnected,
                &mut call.pending_profile_republish,
            );
            emit_event(&WorkerEvent::Connected);
            if let Some(room) = call.room.as_deref() {
                emit_remote_participants_inventory(room);
                if let Some(pkt) = call.lowbw_data.resend_active_subscription() {
                    publish_outgoing_data(room, pkt).await;
                }
            }
            if let ProfileRepublishDecision::Republish(target_mode) = republish_decision {
                republish_tracks_for_mode(call, target_mode).await;
            }
        }
        RoomEvent::Reconnecting => {
            on_room_reconnecting(&mut call.reconnecting);
            emit_event(&WorkerEvent::Reconnecting);
        }
        RoomEvent::TokenRefreshed { token } => {
            call.latest_token = token.clone();
            emit_event(&WorkerEvent::TokenRefreshed { token });
        }
        RoomEvent::Disconnected { reason } => {
            on_room_disconnected(
                &mut call.reconnecting,
                &mut call.disconnected,
                &mut call.pending_profile_republish,
            );
            return Some(format!("{reason:?}"));
        }
        RoomEvent::LocalTrackRepublished {
            previous_sid,
            publication,
            ..
        } => {
            let source = publication.source();
            let new_sid = publication.sid();
            resync_local_track_sid(
                &mut call.mic_track_sid,
                call.camera_handle.as_mut().map(|cam| &mut cam.track_sid),
                source,
                &previous_sid,
                new_sid.clone(),
            );
            let action =
                call.screen_share
                    .handle_local_track_republished(source, &previous_sid, new_sid);
            if let RepublishAction::UnpublishStale(stale_sid) = action
                && let Some(room) = call.room.as_ref()
            {
                let _ = room.local_participant().unpublish_track(&stale_sid).await;
            }
        }
        RoomEvent::ActiveSpeakersChanged { speakers } => {
            let next_speakers: HashSet<Uuid> = speakers
                .into_iter()
                .filter_map(|participant| parse_peer_uuid(participant.identity().as_str()))
                .collect();
            let delta = update_active_speakers(&mut call.active_speakers, next_speakers);
            for user_id in delta.started {
                emit_event(&WorkerEvent::SpeakingChanged {
                    user_id,
                    speaking: true,
                });
            }
            for user_id in delta.stopped {
                emit_event(&WorkerEvent::SpeakingChanged {
                    user_id,
                    speaking: false,
                });
            }
        }
        RoomEvent::ParticipantDisconnected(participant) => {
            if let Some(user_id) = parse_peer_uuid(participant.identity().as_str()) {
                call.lowbw_data.on_participant_disconnected(user_id);
                if call.active_speakers.remove(&user_id) {
                    emit_event(&WorkerEvent::SpeakingChanged {
                        user_id,
                        speaking: false,
                    });
                }
                for ev in call
                    .remote_tracks
                    .remove_participant(user_id, &call.audio_state)
                {
                    emit_event(&ev);
                }
                emit_event(&WorkerEvent::ParticipantDisconnected { user_id });
            }
        }
        RoomEvent::TrackPublished {
            publication,
            participant,
        } => {
            if let Some(user_id) = parse_peer_uuid(participant.identity().as_str()) {
                let source = map_livekit_source(publication.source(), publication.kind());
                let dim = publication.dimension();
                let fps = if matches!(source, CoreRemoteTrackKind::ScreenShare) {
                    parse_screen_track_nominal_fps(&publication.name()).unwrap_or(0)
                } else {
                    0
                };
                emit_event(&WorkerEvent::RemoteTrackPublished {
                    user_id,
                    source,
                    track_sid: publication.sid().to_string(),
                    width: dim.0,
                    height: dim.1,
                    fps,
                });
            }
        }
        RoomEvent::DataReceived {
            payload,
            topic,
            participant,
            ..
        } => {
            let sender_identity = participant
                .as_ref()
                .map(|p| p.identity().as_str().to_string());
            if let DataReceivedAction::ForwardToCore(ev) = call.lowbw_data.on_data_received(
                sender_identity.as_deref(),
                topic.as_deref(),
                payload.as_slice(),
                &call.shm_writer,
                call.screen_share.has_active_share(),
                Instant::now(),
            ) {
                emit_event(&ev);
            }
        }
        RoomEvent::TrackSubscribed {
            track,
            publication,
            participant,
        } => {
            let peer_id = parse_peer_uuid(participant.identity().as_str())?;
            let sid = publication.sid();
            let source = publication.source();
            let is_video = matches!(track, RemoteTrack::Video(_));
            let kind = call.remote_tracks.classify(peer_id, source, is_video)?;
            match (track, kind) {
                (
                    RemoteTrack::Audio(audio_track),
                    RemoteTrackKind::VoiceAudio | RemoteTrackKind::ScreenAudio,
                ) => {
                    let is_screen = matches!(kind, RemoteTrackKind::ScreenAudio);
                    if is_screen {
                        emit_event(&WorkerEvent::RemoteScreenAudioChanged {
                            user_id: peer_id,
                            active: true,
                        });
                    }
                    let stream = NativeAudioStream::with_options(
                        audio_track.rtc_track(),
                        TARGET_SAMPLE_RATE as i32,
                        1,
                        NativeAudioStreamOptions {
                            queue_size_frames: Some(NATIVE_AUDIO_STREAM_QUEUE_FRAMES),
                        },
                    );
                    let audio_state = Arc::clone(&call.audio_state);
                    let audio_metrics = Arc::clone(&call.audio_metrics);
                    let sid_for_task = sid.clone();
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let cancelled_for_task = Arc::clone(&cancelled);
                    let task = tokio::spawn(async move {
                        pump_remote_audio_stream(
                            peer_id,
                            sid_for_task,
                            stream,
                            audio_state,
                            audio_metrics,
                            is_screen,
                            cancelled_for_task,
                        )
                        .await;
                    });
                    call.remote_tracks
                        .register(sid, peer_id, kind, cancelled, Some(task));
                }
                (RemoteTrack::Video(video_track), RemoteTrackKind::CameraVideo) => {
                    let stream = NativeVideoStream::new(video_track.rtc_track());
                    let shm_writer = Arc::clone(&call.shm_writer);
                    let audio_metrics = Arc::clone(&call.audio_metrics);
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let cancelled_for_task = Arc::clone(&cancelled);
                    let task = tokio::spawn(async move {
                        pump_remote_video_stream(
                            peer_id,
                            VideoSlot::Remote(peer_id),
                            None,
                            stream,
                            shm_writer,
                            cancelled_for_task,
                            audio_metrics,
                        )
                        .await;
                    });
                    call.remote_tracks
                        .register(sid, peer_id, kind, cancelled, Some(task));
                }
                (RemoteTrack::Video(video_track), RemoteTrackKind::ScreenVideo) => {
                    publication.set_fec_protection(
                        if matches!(call.effective_mode, EffectiveNetworkMode::Survival) {
                            FecProtection::DISABLED
                        } else {
                            FecProtection::adaptive()
                        },
                    );
                    let nominal_fps = parse_screen_track_nominal_fps(&publication.name());
                    emit_event(&WorkerEvent::RemoteScreenShareChanged {
                        user_id: peer_id,
                        active: true,
                        width: 0,
                        height: 0,
                        fps: nominal_fps.unwrap_or(0),
                    });
                    let stream = NativeVideoStream::new(video_track.rtc_track());
                    let shm_writer = Arc::clone(&call.shm_writer);
                    let audio_metrics = Arc::clone(&call.audio_metrics);
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let cancelled_for_task = Arc::clone(&cancelled);
                    let task = tokio::spawn(async move {
                        pump_remote_video_stream(
                            peer_id,
                            VideoSlot::RemoteScreen(peer_id),
                            Some(nominal_fps),
                            stream,
                            shm_writer,
                            cancelled_for_task,
                            audio_metrics,
                        )
                        .await;
                    });
                    call.remote_tracks
                        .register(sid, peer_id, kind, cancelled, Some(task));
                }
                _ => {}
            }
        }
        RoomEvent::TrackUnsubscribed { publication, .. } => {
            for ev in call
                .remote_tracks
                .remove_track(&publication.sid(), &call.audio_state)
            {
                emit_event(&ev);
            }
        }
        RoomEvent::TrackUnpublished {
            publication,
            participant,
        } => {
            for ev in call
                .remote_tracks
                .remove_track(&publication.sid(), &call.audio_state)
            {
                emit_event(&ev);
            }
            if let Some(user_id) = parse_peer_uuid(participant.identity().as_str()) {
                let source = map_livekit_source(publication.source(), publication.kind());
                emit_event(&WorkerEvent::RemoteTrackUnpublished {
                    user_id,
                    source,
                    track_sid: publication.sid().to_string(),
                });
            }
        }
        RoomEvent::ConnectionQualityChanged {
            quality,
            participant: Participant::Local(_),
        } => {
            call.last_quality_transport = format!("{quality:?}");
            if let Some(sample) = call.last_quality {
                emit_event(&WorkerEvent::ConnectionQualityChanged {
                    rtt_ms: sample.rtt_ms,
                    jitter_ms: sample.jitter_ms,
                    loss_pct: sample.loss_pct,
                    transport: call.last_quality_transport.clone(),
                    screen_codec: call.last_screen_stats.codec.clone(),
                    screen_hw_encoder: call.last_screen_stats.hw_encoder,
                    screen_bitrate_kbps: call.last_screen_stats.bitrate_kbps,
                    available_incoming_bitrate_kbps: sample.available_incoming_bitrate_kbps,
                });
            }
        }
        _ => {}
    }
    None
}

async fn pump_remote_video_stream(
    peer_id: Uuid,
    slot: VideoSlot,
    screen_nominal_fps: Option<Option<u32>>,
    mut stream: NativeVideoStream,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    cancelled: Arc<AtomicBool>,
    audio_metrics: Arc<AudioIoMetrics>,
) {
    let mut queue: DropOldestFrameQueue<I420Buffer> =
        DropOldestFrameQueue::new(MAX_FRAME_QUEUE_DEPTH);
    let mut decode_scratch = Vec::new();
    let mut scaled_scratch = Vec::new();
    let mut meta_tracker =
        screen_nominal_fps.map(|nominal| RemoteScreenMetaTracker::new(nominal, Instant::now()));

    while let Some(frame) = stream.next().await {
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        let i420 = frame.buffer.to_i420();
        if queue.push(i420) {
            audio_metrics
                .video_dropped_frames
                .fetch_add(1, Ordering::Relaxed);
        }

        while let Some(buf) = queue.pop() {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let width = buf.width();
            let height = buf.height();
            let (stride_y, stride_u, stride_v) = buf.strides();
            let (y, u, v) = buf.data();
            let planes = I420Planes {
                width,
                height,
                y,
                stride_y: stride_y as usize,
                u,
                stride_u: stride_u as usize,
                v,
                stride_v: stride_v as usize,
            };
            if let Some((out_w, out_h, used_scaled)) =
                prepare_remote_rgba_for_shm(&planes, &mut decode_scratch, &mut scaled_scratch)
            {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let pixels = if used_scaled {
                    scaled_scratch.as_slice()
                } else {
                    decode_scratch.as_slice()
                };
                if let Ok(mut writer) = shm_writer.lock() {
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = writer.write_frame(slot, out_w, out_h, pixels);
                }
                if !cancelled.load(Ordering::Acquire)
                    && let Some(tracker) = meta_tracker.as_mut()
                    && let Some((w, h, fps)) = tracker.on_frame(out_w, out_h, Instant::now())
                {
                    emit_event(&WorkerEvent::RemoteScreenShareChanged {
                        user_id: peer_id,
                        active: true,
                        width: w,
                        height: h,
                        fps,
                    });
                }
            }
        }
    }
}

struct CameraScratch {
    rgba_buf: Vec<u8>,
    scaled_rgb: Vec<u8>,
}

fn rgb24_to_i420_into_buffer(rgb: &[u8], width: u32, height: u32) -> Option<I420Buffer> {
    let rgba_len = rudis_rtc::video::checked_rgba_len(width, height)?;
    let w = usize::try_from(width).ok()?;
    let h = usize::try_from(height).ok()?;
    let expected_rgb = (rgba_len / 4).checked_mul(3)?;
    let src = rgb.get(..expected_rgb)?;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);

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

    for row in 0..h {
        let src_row = row * w;
        let dst_row = row * sy;
        for col in 0..w {
            let p = (src_row + col) * 3;
            let r = i32::from(src[p]);
            let g = i32::from(src[p + 1]);
            let b = i32::from(src[p + 2]);
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            dst_y[dst_row + col] = y.clamp(0, 255) as u8;
        }
    }

    for crow in 0..ch {
        let r0 = crow * 2;
        let r1 = (r0 + 1).min(h - 1);
        let u_row = crow * su;
        let v_row = crow * sv;
        for ccol in 0..cw {
            let c0 = ccol * 2;
            let c1 = (c0 + 1).min(w - 1);
            let coords = [(r0, c0), (r0, c1), (r1, c0), (r1, c1)];
            let (mut r_sum, mut g_sum, mut b_sum) = (0_i32, 0_i32, 0_i32);
            for (r, c) in coords {
                let p = (r * w + c) * 3;
                r_sum += i32::from(src[p]);
                g_sum += i32::from(src[p + 1]);
                b_sum += i32::from(src[p + 2]);
            }
            let r = r_sum / 4;
            let g = g_sum / 4;
            let b = b_sum / 4;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            dst_u[u_row + ccol] = u.clamp(0, 255) as u8;
            dst_v[v_row + ccol] = v.clamp(0, 255) as u8;
        }
    }

    Some(i420)
}

fn downscale_rgb24_fit(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    dst: &mut Vec<u8>,
) -> Option<(u32, u32)> {
    let (dst_w, dst_h) = fit_even_dimensions(src_w, src_h, max_w, max_h)?;
    let expected_src = (src_w as usize)
        .checked_mul(src_h as usize)?
        .checked_mul(3)?;
    if src.len() < expected_src {
        return None;
    }
    let dst_len = (dst_w as usize)
        .checked_mul(dst_h as usize)?
        .checked_mul(3)?;
    dst.resize(dst_len, 0);
    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * u64::from(src_h)) / u64::from(dst_h))
            .min(u64::from(src_h.saturating_sub(1))) as usize;
        let src_row = sy.saturating_mul(src_w as usize).saturating_mul(3);
        let dst_row = (dy as usize)
            .saturating_mul(dst_w as usize)
            .saturating_mul(3);
        for dx in 0..dst_w {
            let sx = ((u64::from(dx) * u64::from(src_w)) / u64::from(dst_w))
                .min(u64::from(src_w.saturating_sub(1))) as usize;
            let si = src_row.saturating_add(sx.saturating_mul(3));
            let di = dst_row.saturating_add((dx as usize).saturating_mul(3));
            if let (Some(sp), Some(dp)) = (src.get(si..si + 3), dst.get_mut(di..di + 3)) {
                dp.copy_from_slice(sp);
            }
        }
    }
    Some((dst_w, dst_h))
}

fn publish_rgb24_frame(
    raw: &[u8],
    width: u32,
    height: u32,
    source: &NativeVideoSource,
    shm_writer: &Arc<Mutex<ShmVideoRing>>,
    scratch: &mut CameraScratch,
) {
    if let Some(i420) = rgb24_to_i420_into_buffer(raw, width, height) {
        let vf = VideoFrame::new(VideoRotation::VideoRotation0, i420);
        let _ = source.capture_frame(&vf);
    }
    if let Some(rgba_len) = rudis_rtc::video::checked_rgba_len(width, height) {
        scratch.rgba_buf.resize(rgba_len, 0);
        if rgb24_to_premul_rgba(raw, width, height, &mut scratch.rgba_buf)
            && let Ok(mut writer) = shm_writer.lock()
        {
            let _ = writer.write_frame(VideoSlot::LocalPreview, width, height, &scratch.rgba_buf);
        }
    }
}

async fn start_camera_publisher(
    room: &Room,
    device_id: Option<DeviceId>,
    effective_mode: EffectiveNetworkMode,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    audio_metrics: Arc<AudioIoMetrics>,
) -> Result<CameraPublisherHandle, String> {
    let is_synthetic = device_id.as_deref() == Some(SYNTHETIC_CAMERA_ID);
    let is_survival = matches!(effective_mode, EffectiveNetworkMode::Survival);
    let (init_w, init_h) = if is_survival {
        (CAMERA_SURVIVAL_WIDTH, CAMERA_SURVIVAL_HEIGHT)
    } else if is_synthetic {
        (SYNTHETIC_CAMERA_WIDTH, SYNTHETIC_CAMERA_HEIGHT)
    } else {
        (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)
    };
    let video_source = NativeVideoSource::new(
        VideoResolution {
            width: init_w,
            height: init_h,
        },
        false,
    );

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop_flag);
    let source_for_thread = video_source.clone();
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(u32, u32), String>>(1);

    let join_handle = thread::Builder::new()
        .name("rudis-worker-camera".to_string())
        .spawn(move || {
            let mut scratch = CameraScratch {
                rgba_buf: Vec::new(),
                scaled_rgb: Vec::new(),
            };
            if is_synthetic {
                let (w, h) = if is_survival {
                    (CAMERA_SURVIVAL_WIDTH, CAMERA_SURVIVAL_HEIGHT)
                } else {
                    (SYNTHETIC_CAMERA_WIDTH, SYNTHETIC_CAMERA_HEIGHT)
                };
                let _ = init_tx.send(Ok((w, h)));
                let mut rgb_buf = Vec::new();
                let mut frame_idx = 0_u64;
                let interval = if is_survival {
                    CAMERA_SURVIVAL_FRAME_INTERVAL
                } else {
                    SYNTHETIC_CAMERA_FRAME_INTERVAL
                };
                while !stop_for_thread.load(Ordering::Acquire) {
                    let t_cap = Instant::now();
                    generate_synthetic_rgb24_frame(w, h, frame_idx, &mut rgb_buf);
                    frame_idx = frame_idx.wrapping_add(1);
                    publish_rgb24_frame(
                        &rgb_buf,
                        w,
                        h,
                        &source_for_thread,
                        &shm_writer,
                        &mut scratch,
                    );
                    AudioIoMetrics::store_opt_ms(
                        &audio_metrics.video_capture_ms_bits,
                        t_cap.elapsed().as_secs_f32() * 1000.0,
                    );
                    thread::sleep(interval);
                }
                return;
            }

            let mut camera = match open_camera_720p(device_id.as_deref()) {
                Ok(cam) => cam,
                Err(err) => {
                    let _ = init_tx.send(Err(format!("camera open failed: {err}")));
                    return;
                }
            };
            if let Err(err) = camera.open_stream() {
                let _ = init_tx.send(Err(format!("camera stream failed: {err}")));
                return;
            }
            let cam_res = camera.resolution();
            let actual_w = if cam_res.width() > 0 {
                cam_res.width()
            } else {
                DEFAULT_CAPTURE_WIDTH
            };
            let actual_h = if cam_res.height() > 0 {
                cam_res.height()
            } else {
                DEFAULT_CAPTURE_HEIGHT
            };
            let _ = init_tx.send(Ok((actual_w, actual_h)));

            let mut last_survival_sent_at: Option<Instant> = None;
            while !stop_for_thread.load(Ordering::Acquire) {
                match camera.frame() {
                    Ok(frame) => {
                        let now = Instant::now();
                        if is_survival
                            && !last_survival_sent_at.is_none_or(|prev| {
                                now.saturating_duration_since(prev)
                                    >= CAMERA_SURVIVAL_FRAME_INTERVAL
                            })
                        {
                            continue;
                        }
                        let t_cap = Instant::now();
                        let res = frame.resolution();
                        if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                            if is_survival
                                && (res.width() > CAMERA_SURVIVAL_WIDTH
                                    || res.height() > CAMERA_SURVIVAL_HEIGHT)
                            {
                                let mut scaled = std::mem::take(&mut scratch.scaled_rgb);
                                if let Some((sw, sh)) = downscale_rgb24_fit(
                                    decoded.as_raw(),
                                    res.width(),
                                    res.height(),
                                    CAMERA_SURVIVAL_WIDTH,
                                    CAMERA_SURVIVAL_HEIGHT,
                                    &mut scaled,
                                ) {
                                    publish_rgb24_frame(
                                        &scaled,
                                        sw,
                                        sh,
                                        &source_for_thread,
                                        &shm_writer,
                                        &mut scratch,
                                    );
                                    last_survival_sent_at = Some(now);
                                }
                                scratch.scaled_rgb = scaled;
                            } else {
                                publish_rgb24_frame(
                                    decoded.as_raw(),
                                    res.width(),
                                    res.height(),
                                    &source_for_thread,
                                    &shm_writer,
                                    &mut scratch,
                                );
                                if is_survival {
                                    last_survival_sent_at = Some(now);
                                }
                            }
                            AudioIoMetrics::store_opt_ms(
                                &audio_metrics.video_capture_ms_bits,
                                t_cap.elapsed().as_secs_f32() * 1000.0,
                            );
                        } else {
                            audio_metrics
                                .video_dropped_frames
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            let _ = camera.stop_stream();
        })
        .map_err(|err| format!("failed to spawn camera thread: {err}"))?;

    let (actual_w, actual_h) = match init_rx.recv() {
        Ok(Ok(dims)) => dims,
        Ok(Err(err)) => {
            let _ = join_handle.join();
            return Err(err);
        }
        Err(_) => {
            let _ = join_handle.join();
            return Err("camera thread exited during initialization".to_string());
        }
    };

    let use_hw_h264 =
        matches!(effective_mode, EffectiveNetworkMode::Normal) && probe_hw_h264_encoder();
    let local_video =
        LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(video_source.clone()));
    let publish_opts =
        build_camera_publish_options(effective_mode, actual_w, actual_h, use_hw_h264);
    let pub_handle = match room
        .local_participant()
        .publish_track(LocalTrack::Video(local_video), publish_opts)
        .await
    {
        Ok(h) => h,
        Err(first_err) if use_hw_h264 => {
            set_hw_h264_session_disabled(true);
            tracing::warn!(
                "HW H264 camera publish failed ({first_err}); disabling HW H264 for this session and falling back to VP8 + Auto"
            );
            let fb_opts = build_camera_publish_options(effective_mode, actual_w, actual_h, false);
            let fb_track =
                LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(video_source));
            match room
                .local_participant()
                .publish_track(LocalTrack::Video(fb_track), fb_opts)
                .await
            {
                Ok(h) => h,
                Err(err) => {
                    stop_flag.store(true, Ordering::Release);
                    let _ = join_handle.join();
                    return Err(format!("failed to publish local video track: {err}"));
                }
            }
        }
        Err(err) => {
            stop_flag.store(true, Ordering::Release);
            let _ = join_handle.join();
            return Err(format!("failed to publish local video track: {err}"));
        }
    };

    Ok(CameraPublisherHandle {
        stop_flag,
        join_handle: Some(join_handle),
        track_sid: Some(pub_handle.sid()),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::audio_io::AudioSwitchKind;
    use super::*;
    use rudis_rtc::audio::{playout_samples_for_ms, push_bounded_drop_oldest};

    #[test]
    fn bounded_audio_queue_drops_oldest_on_overflow() {
        let mut q = VecDeque::new();
        push_bounded_drop_oldest(&mut q, &[1_i16, 2, 3, 4, 5, 6], 10);
        push_bounded_drop_oldest(&mut q, &[7, 8, 9, 10, 11, 12], 10);
        let items: Vec<i16> = q.iter().copied().collect();
        assert_eq!(items, vec![3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);

        push_bounded_drop_oldest(&mut q, &[100, 101, 102, 103, 104], 3);
        let items: Vec<i16> = q.iter().copied().collect();
        assert_eq!(items, vec![102, 103, 104]);

        push_bounded_drop_oldest(&mut q, &[1, 2], 0);
        assert!(q.is_empty());
    }

    #[test]
    fn playout_samples_for_ms_scales_with_rate_and_channels() {
        assert_eq!(
            playout_samples_for_ms(48_000, 1, 40),
            FRAME_SAMPLES_10MS * 4
        );
        assert_eq!(
            playout_samples_for_ms(48_000, 1, 150),
            FRAME_SAMPLES_10MS * 15
        );
        assert_eq!(
            playout_samples_for_ms(48_000, 2, 40),
            FRAME_SAMPLES_10MS * 8
        );
        assert_eq!(
            playout_samples_for_ms(48_000, 2, 150),
            FRAME_SAMPLES_10MS * 30
        );
    }

    #[test]
    fn update_camera_device_preserves_saved_device_when_none() {
        let mut saved = Some("cam-1".to_string());
        assert_eq!(
            update_camera_device(&mut saved, None),
            Some("cam-1".to_string())
        );
        assert_eq!(saved.as_deref(), Some("cam-1"));

        assert_eq!(
            update_camera_device(&mut saved, Some("cam-2".to_string())),
            Some("cam-2".to_string())
        );
        assert_eq!(saved.as_deref(), Some("cam-2"));
    }

    #[test]
    fn teardown_room_streams_preserves_pending_audio_devices_for_reconnect() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            let shm_path =
                std::env::temp_dir().join(format!("rudis-worker-f3-{}.shm", Uuid::new_v4()));
            let shm_ring =
                ShmVideoRing::create(shm_path.clone(), 1, 64).expect("create temp shm ring");
            let mut call = ActiveCall {
                url: "wss://example.invalid".to_string(),
                latest_token: "tok".to_string(),
                effective_mode: EffectiveNetworkMode::Normal,
                network_transport: NetworkTransportClass::Unknown,
                probe_pending: false,
                audio_in: Some("mic-A".to_string()),
                audio_out: Some("spk-A".to_string()),
                camera_device: None,
                camera_enabled: false,
                disconnected: false,
                reconnecting: false,
                pending_profile_republish: false,
                room: None,
                audio_source: None,
                mic_track_sid: None,
                active_speakers: HashSet::new(),
                audio_state: Arc::new(SharedAudioState::new(
                    VoiceMode::default(),
                    false,
                    false,
                    1.0,
                    1.0,
                    true,
                )),
                audio_metrics: Arc::new(AudioIoMetrics::new()),
                shm_writer: Arc::new(Mutex::new(shm_ring)),
                capture_stop_flag: Arc::new(AtomicBool::new(false)),
                capture_wake: Arc::new(AudioWakeSignal::new()),
                playout_stop_flag: Arc::new(AtomicBool::new(false)),
                playout_output_wake: Arc::new(AudioWakeSignal::new()),
                capture_thread: None,
                playout_thread: None,
                capture_switch: AudioSwitchTracker::default(),
                playout_switch: AudioSwitchTracker::default(),
                camera_handle: None,
                remote_tracks: RemoteTrackRegistry::default(),
                screen_share: ScreenShareManager::default(),
                lowbw_data: LowBwDataEngine::new(Uuid::new_v4()),
                screen_bitrate_tracker: ScreenBitrateTracker::default(),
                last_screen_stats: ScreenEncoderStats::default(),
                last_quality_transport: String::new(),
                last_quality: None,
                inbound_loss_tracker: InboundLossTracker::default(),
                pipeline_stats_tracker: PipelineStatsTracker::new(),
            };

            let (in_gen, in_stop, in_act, in_wake) =
                call.capture_switch.start(Some("mic-B".to_string()));
            let (out_gen, out_stop, out_act, out_wake) =
                call.playout_switch.start(Some("spk-B".to_string()));

            call.teardown_room_streams(None).await;
            call.disconnected = true;

            assert_eq!(
                call.audio_in.as_deref(),
                Some("mic-B"),
                "pending audio_in must be preserved across disconnect/teardown"
            );
            assert_eq!(
                call.audio_out.as_deref(),
                Some("spk-B"),
                "pending audio_out must be preserved across disconnect/teardown"
            );
            assert!(in_stop.load(Ordering::Acquire));
            assert!(out_stop.load(Ordering::Acquire));
            assert!(!in_act.load(Ordering::Acquire));
            assert!(!out_act.load(Ordering::Acquire));

            // Late outcomes from the cancelled switches must be rejected without activation.
            call.complete_audio_switch(AudioSwitchOutcome {
                kind: AudioSwitchKind::Input,
                generation: in_gen,
                device_id: Some("mic-B".to_string()),
                stop_flag: Arc::clone(&in_stop),
                activate_flag: Arc::clone(&in_act),
                wake: Arc::clone(&in_wake),
                rx_wake: None,
                result: Err("cancelled".to_string()),
            })
            .await;
            call.complete_audio_switch(AudioSwitchOutcome {
                kind: AudioSwitchKind::Output,
                generation: out_gen,
                device_id: Some("spk-B".to_string()),
                stop_flag: Arc::clone(&out_stop),
                activate_flag: Arc::clone(&out_act),
                wake: Arc::clone(&out_wake),
                rx_wake: Some(Arc::clone(&call.audio_state.rx_wake)),
                result: Err("cancelled".to_string()),
            })
            .await;
            assert!(!in_act.load(Ordering::Acquire));
            assert!(!out_act.load(Ordering::Acquire));

            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn camera_publish_options_normal_uses_hw_h264_and_1200k_30fps_cap_with_simulcast_layers() {
        // HD (>= 960) with HW H.264 available: H264 + Hardware, top cap 1.2 Mbps @ 30 fps,
        // and 2 lower simulcast layers (320x180@45k/8fps, 640x360@200k/15fps).
        let hd = build_camera_publish_options(EffectiveNetworkMode::Normal, 1280, 720, true);
        assert_eq!(hd.source, TrackSource::Camera);
        assert!(hd.simulcast);
        assert_eq!(hd.video_codec, VideoCodec::H264);
        assert_eq!(hd.video_encoder, VideoEncoderBackend::Hardware);
        let hd_enc = hd.video_encoding.expect("HD normal camera encoding");
        assert_eq!(hd_enc.max_bitrate, 1_200_000);
        assert!((hd_enc.max_framerate - 30.0).abs() < 1e-6);
        let hd_layers = hd.simulcast_layers.expect("HD simulcast_layers");
        assert_eq!(hd_layers.len(), 2);
        assert_eq!((hd_layers[0].width, hd_layers[0].height), (320, 180));
        assert_eq!(hd_layers[0].encoding.max_bitrate, 45_000);
        assert!((hd_layers[0].encoding.max_framerate - 8.0).abs() < 1e-6);
        assert_eq!((hd_layers[1].width, hd_layers[1].height), (640, 360));
        assert_eq!(hd_layers[1].encoding.max_bitrate, 200_000);
        assert!((hd_layers[1].encoding.max_framerate - 15.0).abs() < 1e-6);
        assert!(hd_layers[1].encoding.max_bitrate < hd_enc.max_bitrate);

        // VGA (480 <= max < 960): 1 non-empty layer (320x180@45k/8fps), never Some(vec![]).
        let vga = build_camera_publish_options(EffectiveNetworkMode::Normal, 640, 480, true);
        assert!(vga.simulcast);
        assert_eq!(vga.video_codec, VideoCodec::H264);
        assert_eq!(vga.video_encoder, VideoEncoderBackend::Hardware);
        let vga_enc = vga.video_encoding.expect("VGA normal camera encoding");
        assert_eq!(vga_enc.max_bitrate, 1_200_000);
        assert!((vga_enc.max_framerate - 30.0).abs() < 1e-6);
        let vga_layers = vga.simulcast_layers.expect("VGA simulcast_layers");
        assert_eq!(vga_layers.len(), 1);
        assert_eq!((vga_layers[0].width, vga_layers[0].height), (320, 180));

        // Small (< 480): simulcast disabled, simulcast_layers None (never Some(vec![])).
        let tiny = build_camera_publish_options(EffectiveNetworkMode::Normal, 320, 240, true);
        assert!(!tiny.simulcast);
        assert!(tiny.simulcast_layers.is_none());
        assert_eq!(tiny.video_codec, VideoCodec::H264);
        assert_eq!(tiny.video_encoder, VideoEncoderBackend::Hardware);
        let tiny_enc = tiny.video_encoding.expect("tiny normal camera encoding");
        assert_eq!(tiny_enc.max_bitrate, 1_200_000);
        assert!((tiny_enc.max_framerate - 30.0).abs() < 1e-6);
    }

    #[test]
    fn camera_publish_options_normal_falls_back_to_vp8_auto_when_hw_h264_unavailable_or_disabled() {
        let hd = build_camera_publish_options(EffectiveNetworkMode::Normal, 1280, 720, false);
        assert_eq!(hd.source, TrackSource::Camera);
        assert!(hd.simulcast);
        assert_eq!(hd.video_codec, VideoCodec::VP8);
        assert_eq!(hd.video_encoder, VideoEncoderBackend::Auto);
        let enc = hd.video_encoding.expect("fallback normal camera encoding");
        assert_eq!(enc.max_bitrate, 1_200_000);
        assert!((enc.max_framerate - 30.0).abs() < 1e-6);
        let layers = hd.simulcast_layers.expect("fallback HD simulcast_layers");
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].encoding.max_bitrate, 45_000);
        assert_eq!(layers[1].encoding.max_bitrate, 200_000);
    }

    #[test]
    fn camera_publish_options_survival_uses_320x180_6fps_32k_no_simulcast_no_fec_av1() {
        assert_eq!((CAMERA_SURVIVAL_WIDTH, CAMERA_SURVIVAL_HEIGHT), (320, 180));
        assert_eq!(CAMERA_SURVIVAL_FRAME_INTERVAL, Duration::from_millis(167));
        for hw_h264_available in [false, true] {
            let opts = build_camera_publish_options(
                EffectiveNetworkMode::Survival,
                1280,
                720,
                hw_h264_available,
            );
            assert_eq!(opts.source, TrackSource::Camera);
            assert!(!opts.simulcast);
            assert!(opts.simulcast_layers.is_none());
            assert_eq!(opts.fec, FecProtection::DISABLED);
            assert_eq!(opts.video_codec, VideoCodec::AV1);
            assert_eq!(opts.video_encoder, VideoEncoderBackend::Auto);
            let enc = opts.video_encoding.expect("survival camera encoding");
            assert_eq!(enc.max_bitrate, 32_000);
            assert!((enc.max_framerate - 6.0).abs() < 1e-6);
        }
    }

    #[test]
    fn room_options_disables_auto_subscribe_in_probe_and_survival_and_enables_dynacast() {
        let normal = build_room_options(EffectiveNetworkMode::Normal, false);
        assert!(normal.dynacast);
        assert!(normal.auto_subscribe);

        let probe = build_room_options(EffectiveNetworkMode::Normal, true);
        assert!(probe.dynacast);
        assert!(!probe.auto_subscribe);

        let survival = build_room_options(EffectiveNetworkMode::Survival, false);
        assert!(survival.dynacast);
        assert!(!survival.auto_subscribe);

        let survival_probe = build_room_options(EffectiveNetworkMode::Survival, true);
        assert!(survival_probe.dynacast);
        assert!(!survival_probe.auto_subscribe);
    }

    #[test]
    fn mic_and_screen_audio_bitrate_profiles_normal_vs_survival() {
        let mic_normal = build_mic_publish_options(EffectiveNetworkMode::Normal);
        assert_eq!(mic_normal.source, TrackSource::Microphone);
        assert!(mic_normal.dtx);
        assert!(mic_normal.red);
        assert_eq!(
            mic_normal.audio_encoding.expect("mic normal").max_bitrate,
            48_000
        );

        let mic_survival = build_mic_publish_options(EffectiveNetworkMode::Survival);
        assert_eq!(mic_survival.source, TrackSource::Microphone);
        assert!(mic_survival.dtx);
        assert!(!mic_survival.red);
        assert_eq!(
            mic_survival
                .audio_encoding
                .expect("mic survival")
                .max_bitrate,
            12_000
        );

        let screen_normal =
            screen_share_remote::build_screen_audio_publish_options(EffectiveNetworkMode::Normal);
        assert!(screen_normal.dtx);
        assert!(screen_normal.red);
        assert_eq!(
            screen_normal
                .audio_encoding
                .expect("screen normal")
                .max_bitrate,
            96_000
        );

        let screen_survival =
            screen_share_remote::build_screen_audio_publish_options(EffectiveNetworkMode::Survival);
        assert!(screen_survival.dtx);
        assert!(!screen_survival.red);
        assert_eq!(
            screen_survival
                .audio_encoding
                .expect("screen survival")
                .max_bitrate,
            16_000
        );
    }

    #[test]
    fn teardown_room_streams_clears_tile_encoder_subscribers() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            let local_user_id = Uuid::new_v4();
            let viewer_id = Uuid::new_v4();
            let shm_path =
                std::env::temp_dir().join(format!("rudis-worker-i1-{}.shm", Uuid::new_v4()));
            let shm_ring =
                ShmVideoRing::create(shm_path.clone(), 1, 64).expect("create temp shm ring");
            let mut call = ActiveCall {
                url: "wss://example.invalid".to_string(),
                latest_token: "tok".to_string(),
                effective_mode: EffectiveNetworkMode::Normal,
                network_transport: NetworkTransportClass::Unknown,
                probe_pending: false,
                audio_in: None,
                audio_out: None,
                camera_device: None,
                camera_enabled: false,
                disconnected: false,
                reconnecting: false,
                pending_profile_republish: false,
                room: None,
                audio_source: None,
                mic_track_sid: None,
                active_speakers: HashSet::new(),
                audio_state: Arc::new(SharedAudioState::new(
                    VoiceMode::default(),
                    false,
                    false,
                    1.0,
                    1.0,
                    true,
                )),
                audio_metrics: Arc::new(AudioIoMetrics::new()),
                shm_writer: Arc::new(Mutex::new(shm_ring)),
                capture_stop_flag: Arc::new(AtomicBool::new(false)),
                capture_wake: Arc::new(AudioWakeSignal::new()),
                playout_stop_flag: Arc::new(AtomicBool::new(false)),
                playout_output_wake: Arc::new(AudioWakeSignal::new()),
                capture_thread: None,
                playout_thread: None,
                capture_switch: AudioSwitchTracker::default(),
                playout_switch: AudioSwitchTracker::default(),
                camera_handle: None,
                remote_tracks: RemoteTrackRegistry::default(),
                screen_share: ScreenShareManager::default(),
                lowbw_data: LowBwDataEngine::new(local_user_id),
                screen_bitrate_tracker: ScreenBitrateTracker::default(),
                last_screen_stats: ScreenEncoderStats::default(),
                last_quality_transport: String::new(),
                last_quality: None,
                inbound_loss_tracker: InboundLossTracker::default(),
                pipeline_stats_tracker: PipelineStatsTracker::new(),
            };

            let payload =
                serde_json::to_vec(&rudis_proto::lowbw::LowBwControlMessage::WantScreenTiles {
                    target_user_id: local_user_id,
                    max_w: 320,
                    max_h: 180,
                    budget_kbps: 100,
                })
                .expect("serialize WantScreenTiles");
            let viewer_str = viewer_id.to_string();
            let _ = call.lowbw_data.on_data_received(
                Some(&viewer_str),
                Some(rudis_proto::lowbw::LOWBW_DATA_TOPIC),
                &payload,
                &call.shm_writer,
                true,
                Instant::now(),
            );
            assert!(
                call.lowbw_data.encoder_hook().has_subscribers(),
                "precondition: subscriber registered"
            );

            call.teardown_room_streams(None).await;

            assert!(
                !call.lowbw_data.encoder_hook().has_subscribers(),
                "teardown_room_streams must clear TileEncoderHook subscribers"
            );
            assert!(
                !call.lowbw_data.needs_pacing(),
                "teardown_room_streams must stop tile pacing"
            );
            let _ = std::fs::remove_file(&shm_path);
        });
    }

    #[test]
    fn resync_local_track_sid_updates_matching_mic_and_camera_and_ignores_mismatch() {
        let sid = |s: &str| TrackSid::try_from(s.to_string()).expect("valid TrackSid");

        let mut mic_sid = Some(sid("TR_mic_old"));
        let mut cam_sid = Some(sid("TR_cam_old"));

        resync_local_track_sid(
            &mut mic_sid,
            Some(&mut cam_sid),
            TrackSource::Microphone,
            &sid("TR_mic_other"),
            sid("TR_mic_new"),
        );
        assert_eq!(mic_sid, Some(sid("TR_mic_old")));

        resync_local_track_sid(
            &mut mic_sid,
            Some(&mut cam_sid),
            TrackSource::Camera,
            &sid("TR_cam_other"),
            sid("TR_cam_new"),
        );
        assert_eq!(cam_sid, Some(sid("TR_cam_old")));

        resync_local_track_sid(
            &mut mic_sid,
            Some(&mut cam_sid),
            TrackSource::Screenshare,
            &sid("TR_mic_old"),
            sid("TR_screen_new"),
        );
        assert_eq!(mic_sid, Some(sid("TR_mic_old")));
        assert_eq!(cam_sid, Some(sid("TR_cam_old")));

        resync_local_track_sid(
            &mut mic_sid,
            Some(&mut cam_sid),
            TrackSource::Microphone,
            &sid("TR_mic_old"),
            sid("TR_mic_new"),
        );
        assert_eq!(mic_sid, Some(sid("TR_mic_new")));
        assert_eq!(cam_sid, Some(sid("TR_cam_old")));

        resync_local_track_sid(
            &mut mic_sid,
            Some(&mut cam_sid),
            TrackSource::Camera,
            &sid("TR_cam_old"),
            sid("TR_cam_new"),
        );
        assert_eq!(mic_sid, Some(sid("TR_mic_new")));
        assert_eq!(cam_sid, Some(sid("TR_cam_new")));

        resync_local_track_sid(
            &mut mic_sid,
            None,
            TrackSource::Camera,
            &sid("TR_cam_new"),
            sid("TR_cam_newer"),
        );
        assert_eq!(mic_sid, Some(sid("TR_mic_new")));
    }

    #[test]
    fn on_screen_share_stopped_clears_subscribers_buffers_and_pacing() {
        let local_user_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let shm_path = std::env::temp_dir().join(format!("rudis-worker-i2-{}.shm", Uuid::new_v4()));
        let shm_ring = ShmVideoRing::create(shm_path.clone(), 1, 64).expect("create temp shm ring");
        let shm_writer = Arc::new(Mutex::new(shm_ring));
        let mut engine = LowBwDataEngine::new(local_user_id);
        let now = Instant::now();

        let payload =
            serde_json::to_vec(&rudis_proto::lowbw::LowBwControlMessage::WantScreenTiles {
                target_user_id: local_user_id,
                max_w: 320,
                max_h: 180,
                budget_kbps: 100,
            })
            .expect("serialize WantScreenTiles");
        let viewer_str = viewer_id.to_string();
        let _ = engine.on_data_received(
            Some(&viewer_str),
            Some(rudis_proto::lowbw::LOWBW_DATA_TOPIC),
            &payload,
            &shm_writer,
            true,
            now,
        );

        let rgba = vec![0x7fu8; 64 * 64 * 4];
        engine.encoder_hook().push_frame_rgba(&rgba, 64, 64, now);
        assert!(
            engine.encoder_hook().has_subscribers(),
            "precondition: subscriber registered"
        );
        assert!(
            engine.needs_pacing(),
            "precondition: tile pacing active while subscriber registered"
        );

        engine.on_screen_share_stopped();

        assert!(
            !engine.encoder_hook().has_subscribers(),
            "on_screen_share_stopped must clear TileEncoderHook subscribers"
        );
        assert!(
            !engine.needs_pacing(),
            "on_screen_share_stopped must stop tile pacing"
        );
        assert!(
            engine
                .poll_outgoing(false, now + Duration::from_millis(100))
                .is_empty(),
            "on_screen_share_stopped must leave no pending tile packets"
        );

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn rgb24_to_i420_into_buffer_matches_reference_for_even_and_odd_dims() {
        for (w, h) in [(8_u32, 6_u32), (5_u32, 3_u32)] {
            let mut rgb = Vec::with_capacity((w * h * 3) as usize);
            for i in 0..(w * h) {
                rgb.push(((i * 37) % 256) as u8);
                rgb.push(((i * 73 + 11) % 256) as u8);
                rgb.push(((i * 19 + 127) % 256) as u8);
            }
            let mut ref_y = Vec::new();
            let mut ref_u = Vec::new();
            let mut ref_v = Vec::new();
            assert!(rudis_rtc::video::rgb24_to_i420(
                &rgb, w, h, &mut ref_y, &mut ref_u, &mut ref_v
            ));

            let buf = rgb24_to_i420_into_buffer(&rgb, w, h)
                .expect("valid rgb24 frame must convert directly into I420Buffer");
            let (sy, su, sv) = buf.strides();
            let (y, u, v) = buf.data();
            let wu = w as usize;
            let hu = h as usize;
            let cw = wu.div_ceil(2);
            let ch = hu.div_ceil(2);
            for row in 0..hu {
                assert_eq!(
                    &y[row * sy as usize..row * sy as usize + wu],
                    &ref_y[row * wu..(row + 1) * wu]
                );
            }
            for row in 0..ch {
                assert_eq!(
                    &u[row * su as usize..row * su as usize + cw],
                    &ref_u[row * cw..(row + 1) * cw]
                );
                assert_eq!(
                    &v[row * sv as usize..row * sv as usize + cw],
                    &ref_v[row * cw..(row + 1) * cw]
                );
            }
        }
        assert!(rgb24_to_i420_into_buffer(&[], 0, 4).is_none());
        assert!(rgb24_to_i420_into_buffer(&[0_u8; 6], 4, 4).is_none());
    }

    #[test]
    fn profile_republish_defers_during_reconnecting_and_applies_latest_on_reconnected() {
        let mut mode = EffectiveNetworkMode::Normal;
        let mut reconnecting = false;
        let disconnected = false;
        let mut pending = false;

        // Connected: mode change republishes immediately.
        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Survival,
            ),
            ProfileRepublishDecision::Republish(EffectiveNetworkMode::Survival)
        );
        assert_eq!(mode, EffectiveNetworkMode::Survival);
        assert!(!pending);

        // Same mode while connected: no-op.
        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Survival,
            ),
            ProfileRepublishDecision::None
        );

        // Enter Reconnecting: multiple profile changes defer and apply only the latest on Reconnected.
        on_room_reconnecting(&mut reconnecting);
        assert!(reconnecting);

        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Normal,
            ),
            ProfileRepublishDecision::None
        );
        assert!(pending);
        assert_eq!(mode, EffectiveNetworkMode::Normal);

        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Survival,
            ),
            ProfileRepublishDecision::None
        );
        assert!(pending);
        assert_eq!(mode, EffectiveNetworkMode::Survival);

        assert_eq!(
            on_room_reconnected(mode, &mut reconnecting, disconnected, &mut pending),
            ProfileRepublishDecision::Republish(EffectiveNetworkMode::Survival)
        );
        assert!(!reconnecting);
        assert!(!pending);

        // Reconnect without any pending profile change must not trigger a republish.
        on_room_reconnecting(&mut reconnecting);
        assert_eq!(
            on_room_reconnected(mode, &mut reconnecting, disconnected, &mut pending),
            ProfileRepublishDecision::None
        );
        assert!(!reconnecting);
        assert!(!pending);
    }

    #[test]
    fn profile_republish_during_reconnecting_then_disconnected_does_not_republish() {
        let mut mode = EffectiveNetworkMode::Normal;
        let mut reconnecting = false;
        let mut disconnected = false;
        let mut pending = false;

        on_room_reconnecting(&mut reconnecting);
        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Survival,
            ),
            ProfileRepublishDecision::None
        );
        assert!(pending);

        on_room_disconnected(&mut reconnecting, &mut disconnected, &mut pending);
        assert!(!reconnecting);
        assert!(disconnected);
        assert!(!pending);

        // Profile update while disconnected updates desired mode without scheduling republish.
        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Normal,
            ),
            ProfileRepublishDecision::None
        );
        assert_eq!(mode, EffectiveNetworkMode::Normal);
        assert!(!pending);

        // Even if Reconnected were delivered while disconnected, it must not republish.
        assert_eq!(
            on_room_reconnected(mode, &mut reconnecting, disconnected, &mut pending),
            ProfileRepublishDecision::None
        );
    }

    #[test]
    fn profile_republish_failure_schedules_retry_on_reconnected_unless_disconnected() {
        let mut mode = EffectiveNetworkMode::Normal;
        let mut reconnecting = false;
        let mut disconnected = false;
        let mut pending = false;

        assert_eq!(
            plan_set_network_profile(
                &mut mode,
                reconnecting,
                disconnected,
                &mut pending,
                EffectiveNetworkMode::Survival,
            ),
            ProfileRepublishDecision::Republish(EffectiveNetworkMode::Survival)
        );
        // Simulate publish_track failure right before RoomEvent::Reconnecting arrives.
        on_profile_republish_failed(disconnected, &mut pending);
        assert!(pending);

        on_room_reconnecting(&mut reconnecting);
        assert_eq!(
            on_room_reconnected(mode, &mut reconnecting, disconnected, &mut pending),
            ProfileRepublishDecision::Republish(EffectiveNetworkMode::Survival)
        );
        assert!(!pending);

        // If disconnected, a failure must not schedule a pending republish.
        disconnected = true;
        on_profile_republish_failed(disconnected, &mut pending);
        assert!(!pending);
    }
}
