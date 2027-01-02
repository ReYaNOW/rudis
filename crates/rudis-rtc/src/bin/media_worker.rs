//! Isolated LiveKit media worker binary (`rudis-media-worker`, Fallback O2).
//!
//! Launched on-demand by [`rudis_rtc::LiveKitMediaEngine`] via `rudis-platform::ManagedChild` for
//! the duration of a call and terminated on `Leave` or `stdin` EOF so 100% of `libwebrtc` memory
//! and OS threads are returned to the OS when idle.

#[path = "media_worker/audio_io.rs"]
mod audio_io;
#[path = "media_worker/logging.rs"]
mod logging;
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
use livekit::options::{FecProtection, TrackPublishOptions};
use livekit::prelude::{
    LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
    RoomOptions, TrackSource,
};
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions};
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nokhwa::pixel_format::RgbFormat;
use rudis_core::traits::{CallPipelineTelemetry, DeviceId, VideoSlot, VoiceMode};
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::{
    AudioIoMetrics, AudioWakeSignal, FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE, clamp_peer_gain,
};
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_CAMERA_ID, ShmVideoRing, WorkerCommand, WorkerEvent,
    decode_json_line, encode_json_line,
};
use rudis_rtc::stats::{
    InboundLossTracker, PipelineStatsTracker, ScreenBitrateTracker, ScreenEncoderStats,
    extract_screen_stats, extract_webrtc_quality, update_active_speakers,
};
use rudis_rtc::video::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, DropOldestFrameQueue, I420Planes,
    MAX_FRAME_QUEUE_DEPTH, generate_synthetic_rgb24_frame, open_camera_720p, rgb24_to_i420,
    rgb24_to_premul_rgba,
};

use self::audio_io::{
    AudioSwitchOutcome, AudioSwitchTracker, AudioThreadControl, SharedAudioState,
    discard_audio_switch_outcome, open_initial_playout_thread, pump_remote_audio_stream,
    spawn_audio_capture_thread,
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
const NATIVE_AUDIO_STREAM_QUEUE_FRAMES: usize = 3;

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
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera_device: Option<DeviceId>,
    camera_enabled: bool,
    disconnected: bool,
    room: Option<Arc<Room>>,
    audio_source: Option<NativeAudioSource>,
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
    screen_bitrate_tracker: ScreenBitrateTracker,
    last_screen_stats: ScreenEncoderStats,
    last_quality_transport: String,
    last_quality: Option<(u32, u32, f32)>,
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
        self.capture_stop_flag = connected.capture_stop_flag;
        self.capture_wake = connected.capture_wake;
        self.capture_thread = connected.capture_thread;
        self.playout_stop_flag = playout_stop_flag;
        self.playout_output_wake = playout_output_wake;
        self.playout_thread = playout_thread;
        self.camera_handle = connected.camera_handle;
        self.disconnected = false;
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

    runtime.block_on(run_worker());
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
                        local_user_id: _,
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
                    }) => {
                        room_events = None;
                        if let Some(prev) = active_call.take() {
                            prev.shutdown().await;
                        }
                        let cfg = JoinConfig {
                            url,
                            token,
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
                        };
                        match start_call(cfg).await {
                            Ok((call, rx)) => {
                                active_call = Some(call);
                                room_events = Some(rx);
                                emit_event(&WorkerEvent::Connected);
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
                            handle_runtime_command(
                                call,
                                &mut room_events,
                                &switch_tx,
                                &screen_start_tx,
                                &screen_update_tx,
                                other,
                            )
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
                        call.disconnected = true;
                        emit_event(&WorkerEvent::Disconnected {
                            reason: "room_event_channel_closed".to_string(),
                        });
                    }
                    continue;
                };
                if let Some(call) = active_call.as_mut() {
                    let disconnected_reason = handle_room_event(call, event).await;
                    if let Some(reason) = disconnected_reason {
                        room_events = None;
                        call.teardown_room_streams(Some("Соединение прервано")).await;
                        call.disconnected = true;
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
                        if let Some((rtt_ms, jitter_ms, loss_pct)) =
                            extract_webrtc_quality(stats, &mut call.inbound_loss_tracker)
                        {
                            call.last_quality = Some((rtt_ms, jitter_ms, loss_pct));
                            emit_event(&WorkerEvent::ConnectionQualityChanged {
                                rtt_ms,
                                jitter_ms,
                                loss_pct,
                                transport: call.last_quality_transport.clone(),
                                screen_codec: call.last_screen_stats.codec.clone(),
                                screen_hw_encoder: call.last_screen_stats.hw_encoder,
                                screen_bitrate_kbps: call.last_screen_stats.bitrate_kbps,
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
}

struct ConnectConfig<'a> {
    url: &'a str,
    token: &'a str,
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
    capture_stop_flag: Arc<AtomicBool>,
    capture_wake: Arc<AudioWakeSignal>,
    capture_thread: Option<JoinHandle<()>>,
    camera_handle: Option<CameraPublisherHandle>,
}

async fn connect_and_publish(cfg: ConnectConfig<'_>) -> Result<ConnectedStreams, String> {
    let (room, rx) = Room::connect(cfg.url, cfg.token, RoomOptions::default())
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
    let publish_opts = TrackPublishOptions {
        source: TrackSource::Microphone,
        ..Default::default()
    };
    if let Err(err) = room
        .local_participant()
        .publish_track(LocalTrack::Audio(local_audio), publish_opts)
        .await
    {
        let _ = room.close().await;
        return Err(format!("failed to publish local audio track: {err}"));
    }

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

    Ok((
        ActiveCall {
            url,
            latest_token: token,
            audio_in,
            audio_out,
            camera_device: camera,
            camera_enabled: with_video,
            disconnected: false,
            room: Some(Arc::new(connected.room)),
            audio_source: Some(connected.audio_source),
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
            screen_share: ScreenShareManager::default(),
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
                    }
                    Err(msg) => {
                        *room_events = None;
                        call.disconnected = true;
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
        WorkerCommand::SetHwH264Disabled { disabled } => {
            set_hw_h264_session_disabled(disabled);
        }
        WorkerCommand::ForcePttRelease => {
            if let Ok(mut gate) = call.audio_state.voice_gate.lock() {
                gate.force_release();
            }
        }
        WorkerCommand::Join { .. } | WorkerCommand::Leave | WorkerCommand::ListScreenSources => {}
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

async fn handle_room_event(call: &mut ActiveCall, event: RoomEvent) -> Option<String> {
    match event {
        RoomEvent::Connected { .. } | RoomEvent::Reconnected => {
            emit_event(&WorkerEvent::Connected);
        }
        RoomEvent::Reconnecting => {
            emit_event(&WorkerEvent::Reconnecting);
        }
        RoomEvent::TokenRefreshed { token } => {
            call.latest_token = token.clone();
            emit_event(&WorkerEvent::TokenRefreshed { token });
        }
        RoomEvent::Disconnected { reason } => {
            return Some(format!("{reason:?}"));
        }
        RoomEvent::LocalTrackRepublished {
            previous_sid,
            publication,
            ..
        } => {
            let action = call.screen_share.handle_local_track_republished(
                publication.source(),
                &previous_sid,
                publication.sid(),
            );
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
                    publication.set_fec_protection(FecProtection::adaptive());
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
        RoomEvent::TrackUnsubscribed { publication, .. }
        | RoomEvent::TrackUnpublished { publication, .. } => {
            for ev in call
                .remote_tracks
                .remove_track(&publication.sid(), &call.audio_state)
            {
                emit_event(&ev);
            }
        }
        RoomEvent::ConnectionQualityChanged {
            quality,
            participant: Participant::Local(_),
        } => {
            call.last_quality_transport = format!("{quality:?}");
            if let Some((rtt_ms, jitter_ms, loss_pct)) = call.last_quality {
                emit_event(&WorkerEvent::ConnectionQualityChanged {
                    rtt_ms,
                    jitter_ms,
                    loss_pct,
                    transport: call.last_quality_transport.clone(),
                    screen_codec: call.last_screen_stats.codec.clone(),
                    screen_hw_encoder: call.last_screen_stats.hw_encoder,
                    screen_bitrate_kbps: call.last_screen_stats.bitrate_kbps,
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
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
    rgba_buf: Vec<u8>,
}

fn publish_rgb24_frame(
    raw: &[u8],
    width: u32,
    height: u32,
    source: &NativeVideoSource,
    shm_writer: &Arc<Mutex<ShmVideoRing>>,
    scratch: &mut CameraScratch,
) {
    if rgb24_to_i420(
        raw,
        width,
        height,
        &mut scratch.y_buf,
        &mut scratch.u_buf,
        &mut scratch.v_buf,
    ) {
        let mut i420 = I420Buffer::new(width, height);
        let (dy, du, dv) = i420.data_mut();
        let y_copy = dy.len().min(scratch.y_buf.len());
        let u_copy = du.len().min(scratch.u_buf.len());
        let v_copy = dv.len().min(scratch.v_buf.len());
        dy[..y_copy].copy_from_slice(&scratch.y_buf[..y_copy]);
        du[..u_copy].copy_from_slice(&scratch.u_buf[..u_copy]);
        dv[..v_copy].copy_from_slice(&scratch.v_buf[..v_copy]);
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
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    audio_metrics: Arc<AudioIoMetrics>,
) -> Result<CameraPublisherHandle, String> {
    let is_synthetic = device_id.as_deref() == Some(SYNTHETIC_CAMERA_ID);
    let (init_w, init_h) = if is_synthetic {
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
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

    let join_handle = thread::Builder::new()
        .name("rudis-worker-camera".to_string())
        .spawn(move || {
            let mut scratch = CameraScratch {
                y_buf: Vec::new(),
                u_buf: Vec::new(),
                v_buf: Vec::new(),
                rgba_buf: Vec::new(),
            };
            if is_synthetic {
                let _ = init_tx.send(Ok(()));
                let mut rgb_buf = Vec::new();
                let mut frame_idx = 0_u64;
                while !stop_for_thread.load(Ordering::Acquire) {
                    let t_cap = Instant::now();
                    generate_synthetic_rgb24_frame(
                        SYNTHETIC_CAMERA_WIDTH,
                        SYNTHETIC_CAMERA_HEIGHT,
                        frame_idx,
                        &mut rgb_buf,
                    );
                    frame_idx = frame_idx.wrapping_add(1);
                    publish_rgb24_frame(
                        &rgb_buf,
                        SYNTHETIC_CAMERA_WIDTH,
                        SYNTHETIC_CAMERA_HEIGHT,
                        &source_for_thread,
                        &shm_writer,
                        &mut scratch,
                    );
                    AudioIoMetrics::store_opt_ms(
                        &audio_metrics.video_capture_ms_bits,
                        t_cap.elapsed().as_secs_f32() * 1000.0,
                    );
                    thread::sleep(SYNTHETIC_CAMERA_FRAME_INTERVAL);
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
            let _ = init_tx.send(Ok(()));

            while !stop_for_thread.load(Ordering::Acquire) {
                match camera.frame() {
                    Ok(frame) => {
                        let t_cap = Instant::now();
                        let res = frame.resolution();
                        if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                            publish_rgb24_frame(
                                decoded.as_raw(),
                                res.width(),
                                res.height(),
                                &source_for_thread,
                                &shm_writer,
                                &mut scratch,
                            );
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

    match init_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = join_handle.join();
            return Err(err);
        }
        Err(_) => {
            let _ = join_handle.join();
            return Err("camera thread exited during initialization".to_string());
        }
    }

    let local_video =
        LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(video_source));
    let publish_opts = TrackPublishOptions {
        source: TrackSource::Camera,
        ..Default::default()
    };
    let pub_handle = match room
        .local_participant()
        .publish_track(LocalTrack::Video(local_video), publish_opts)
        .await
    {
        Ok(h) => h,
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
                audio_in: Some("mic-A".to_string()),
                audio_out: Some("spk-A".to_string()),
                camera_device: None,
                camera_enabled: false,
                disconnected: false,
                room: None,
                audio_source: None,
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
}
