//! Isolated LiveKit media worker binary (`rudis-media-worker`, Fallback O2).
//!
//! Launched on-demand by [`rudis_rtc::LiveKitMediaEngine`] via `rudis-platform::ManagedChild` for
//! the duration of a call and terminated on `Leave` or `stdin` EOF so 100% of `libwebrtc` memory
//! and OS threads are returned to the OS when idle.

#[path = "media_worker/audio_io.rs"]
mod audio_io;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::options::TrackPublishOptions;
use livekit::prelude::{
    LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
    RoomOptions, TrackSource,
};
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::native::apm::AudioProcessingModule;
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nokhwa::pixel_format::RgbFormat;
use rudis_core::traits::{DeviceId, VideoSlot, VoiceMode};
use tokio::sync::mpsc;
use uuid::Uuid;

use rudis_rtc::audio::{
    FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE, VoiceGate, clamp_peer_gain, compute_rms_and_db,
};
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_CAMERA_ID, ShmVideoRing, WorkerCommand, WorkerEvent,
    decode_json_line, encode_json_line,
};
use rudis_rtc::stats::{InboundLossTracker, extract_webrtc_quality, update_active_speakers};
use rudis_rtc::video::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, DropOldestFrameQueue, I420Planes,
    MAX_FRAME_QUEUE_DEPTH, generate_synthetic_rgb24_frame, i420_to_premul_rgba, open_camera_720p,
    rgb24_to_i420, rgb24_to_premul_rgba,
};

use self::audio_io::{
    AudioSwitchKind, AudioSwitchOutcome, AudioSwitchTracker, discard_audio_switch_outcome,
    spawn_audio_capture_thread, spawn_audio_playout_thread,
};

const MAX_MIXER_BUFFER_SAMPLES: usize = TARGET_SAMPLE_RATE as usize / 2;
const MAX_CAPTURE_PENDING_SAMPLES: usize = FRAME_SAMPLES_10MS * 15;
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_APM_STREAM_DELAY_MS: i32 = 40;
const MIC_LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(50);
const SYNTHETIC_TONE_FREQ_HZ: f64 = 440.0;
const SYNTHETIC_TONE_AMPLITUDE: f32 = 0.25;
const SYNTHETIC_CAMERA_WIDTH: u32 = 320;
const SYNTHETIC_CAMERA_HEIGHT: u32 = 240;
const SYNTHETIC_CAMERA_FRAME_INTERVAL: Duration = Duration::from_millis(66);
const STATS_POLL_INTERVAL: Duration = Duration::from_secs(2);

struct SharedAudioState {
    voice_gate: VoiceGate,
    mic_muted: bool,
    deafened: bool,
    peer_volumes: HashMap<Uuid, f32>,
    peer_queues: HashMap<Uuid, VecDeque<i16>>,
    apm: AudioProcessingModule,
    #[cfg(test)]
    capture_frames_published: usize,
}

impl SharedAudioState {
    fn new(voice_mode: VoiceMode, mic_muted: bool, deafened: bool) -> Self {
        let mut apm = AudioProcessingModule::new(true, true, true, true);
        let _ = apm.set_stream_delay_ms(DEFAULT_APM_STREAM_DELAY_MS);
        Self {
            voice_gate: VoiceGate::new(voice_mode),
            mic_muted: mic_muted || deafened,
            deafened,
            peer_volumes: HashMap::new(),
            peer_queues: HashMap::new(),
            apm,
            #[cfg(test)]
            capture_frames_published: 0,
        }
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
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera_device: Option<DeviceId>,
    camera_enabled: bool,
    disconnected: bool,
    room: Option<Room>,
    audio_source: Option<NativeAudioSource>,
    active_speakers: HashSet<Uuid>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    capture_stop_flag: Arc<AtomicBool>,
    playout_stop_flag: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    playout_thread: Option<JoinHandle<()>>,
    capture_switch: AudioSwitchTracker,
    playout_switch: AudioSwitchTracker,
    camera_handle: Option<CameraPublisherHandle>,
    remote_tasks: Vec<tokio::task::JoinHandle<()>>,
    last_quality_transport: String,
    last_quality: Option<(u32, u32, f32)>,
    inbound_loss_tracker: InboundLossTracker,
}

impl ActiveCall {
    async fn teardown_room_streams(&mut self) {
        if let Some(pending_in) = self.capture_switch.cancel_pending() {
            self.audio_in = pending_in;
        }
        if let Some(pending_out) = self.playout_switch.cancel_pending() {
            self.audio_out = pending_out;
        }
        self.capture_stop_flag.store(true, Ordering::Release);
        self.playout_stop_flag.store(true, Ordering::Release);
        if let Some(mut cam) = self.camera_handle.take() {
            cam.stop();
        }
        for task in self.remote_tasks.drain(..) {
            task.abort();
        }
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
        if let Ok(mut state) = self.audio_state.lock() {
            state.peer_queues.clear();
        }
        if let Some(room) = self.room.take() {
            let _ = room.close().await;
        }
    }

    fn begin_audio_capture_switch(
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
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_capture_thread(
                    device_id.clone(),
                    audio_source,
                    audio_state,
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

    fn begin_audio_playout_switch(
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
        tokio::task::spawn_blocking(move || {
            let result = if stop_for_task.load(Ordering::Acquire) {
                Err("superseded before open".to_string())
            } else {
                spawn_audio_playout_thread(
                    device_id.clone(),
                    audio_state,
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

    async fn complete_audio_switch(&mut self, outcome: AudioSwitchOutcome) {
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

    async fn reconnect(&mut self) -> Result<mpsc::UnboundedReceiver<RoomEvent>, String> {
        self.teardown_room_streams().await;
        let connected = connect_and_publish(
            &self.url,
            &self.latest_token,
            self.audio_in.clone(),
            self.camera_enabled,
            self.camera_device.clone(),
            Arc::clone(&self.audio_state),
            Arc::clone(&self.shm_writer),
        )
        .await?;
        let (playout_stop_flag, playout_thread) =
            open_initial_playout_thread(self.audio_out.clone(), Arc::clone(&self.audio_state))
                .await;
        self.room = Some(connected.room);
        self.audio_source = Some(connected.audio_source);
        self.capture_stop_flag = connected.capture_stop_flag;
        self.capture_thread = connected.capture_thread;
        self.playout_stop_flag = playout_stop_flag;
        self.playout_thread = playout_thread;
        self.camera_handle = connected.camera_handle;
        self.disconnected = false;
        Ok(connected.rx)
    }

    async fn shutdown(mut self) {
        self.teardown_room_streams().await;
    }
}

fn emit_event(event: &WorkerEvent) {
    if let Ok(line) = encode_json_line(event) {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(line.as_bytes());
        let _ = stdout.flush();
    }
}

fn main() {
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
                    Some(other) => {
                        if let Some(call) = active_call.as_mut() {
                            handle_runtime_command(call, &mut room_events, &switch_tx, other).await;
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
            ev = recv_room_event(&mut room_events) => {
                let Some(event) = ev else {
                    room_events = None;
                    if let Some(call) = active_call.as_mut()
                        && !call.disconnected
                    {
                        call.teardown_room_streams().await;
                        call.disconnected = true;
                        emit_event(&WorkerEvent::Disconnected {
                            reason: "room_event_channel_closed".to_string(),
                        });
                    }
                    continue;
                };
                if let Some(call) = active_call.as_mut() {
                    let disconnected_reason = handle_room_event(call, event);
                    if let Some(reason) = disconnected_reason {
                        room_events = None;
                        call.teardown_room_streams().await;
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
                    if let Some(stats) = stats
                        && let Some((rtt_ms, jitter_ms, loss_pct)) =
                            extract_webrtc_quality(&stats, &mut call.inbound_loss_tracker)
                    {
                        call.last_quality = Some((rtt_ms, jitter_ms, loss_pct));
                        emit_event(&WorkerEvent::ConnectionQualityChanged {
                            rtt_ms,
                            jitter_ms,
                            loss_pct,
                            transport: call.last_quality_transport.clone(),
                            screen_codec: None,
                            screen_hw_encoder: None,
                            screen_bitrate_kbps: None,
                        });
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
    with_video: bool,
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera: Option<DeviceId>,
    shm_path: String,
    voice_mode: VoiceMode,
    mic_muted: bool,
    deafened: bool,
}

struct ConnectedStreams {
    room: Room,
    rx: mpsc::UnboundedReceiver<RoomEvent>,
    audio_source: NativeAudioSource,
    capture_stop_flag: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    camera_handle: Option<CameraPublisherHandle>,
}

async fn connect_and_publish(
    url: &str,
    token: &str,
    audio_in: Option<DeviceId>,
    camera_enabled: bool,
    camera_device: Option<DeviceId>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
) -> Result<ConnectedStreams, String> {
    let (room, rx) = Room::connect(url, token, RoomOptions::default())
        .await
        .map_err(|err| format!("LiveKit connect failed: {err}"))?;

    let audio_source =
        NativeAudioSource::new(AudioSourceOptions::default(), TARGET_SAMPLE_RATE, 1, 200);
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
    let capture_stop_for_open = Arc::clone(&capture_stop_flag);
    let audio_source_for_open = audio_source.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let capture_thread = match tokio::task::spawn_blocking(move || {
        spawn_audio_capture_thread(
            audio_in,
            audio_source_for_open,
            audio_state,
            capture_stop_for_open,
            Arc::new(AtomicBool::new(true)),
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

    let camera_handle = if camera_enabled {
        match start_camera_publisher(&room, camera_device, shm_writer).await {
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
        capture_thread,
        camera_handle,
    })
}

async fn open_initial_playout_thread(
    audio_out: Option<DeviceId>,
    audio_state: Arc<Mutex<SharedAudioState>>,
) -> (Arc<AtomicBool>, Option<JoinHandle<()>>) {
    let playout_stop_flag = Arc::new(AtomicBool::new(false));
    let playout_stop_for_open = Arc::clone(&playout_stop_flag);
    let playout_thread = match tokio::task::spawn_blocking(move || {
        spawn_audio_playout_thread(
            audio_out,
            audio_state,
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
    } = cfg;
    let shm_ring = ShmVideoRing::open(Path::new(&shm_path))
        .map_err(|err| format!("failed to open shm video ring '{shm_path}': {err}"))?;
    let shm_writer = Arc::new(Mutex::new(shm_ring));

    let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
        voice_mode, mic_muted, deafened,
    )));
    let connected = connect_and_publish(
        &url,
        &token,
        audio_in.clone(),
        with_video,
        camera.clone(),
        Arc::clone(&audio_state),
        Arc::clone(&shm_writer),
    )
    .await?;

    let (playout_stop_flag, playout_thread) =
        open_initial_playout_thread(audio_out.clone(), Arc::clone(&audio_state)).await;

    Ok((
        ActiveCall {
            url,
            latest_token: token,
            audio_in,
            audio_out,
            camera_device: camera,
            camera_enabled: with_video,
            disconnected: false,
            room: Some(connected.room),
            audio_source: Some(connected.audio_source),
            active_speakers: HashSet::new(),
            audio_state,
            shm_writer,
            capture_stop_flag: connected.capture_stop_flag,
            playout_stop_flag,
            capture_thread: connected.capture_thread,
            playout_thread,
            capture_switch: AudioSwitchTracker::default(),
            playout_switch: AudioSwitchTracker::default(),
            camera_handle: connected.camera_handle,
            remote_tasks: Vec::new(),
            last_quality_transport: String::new(),
            last_quality: None,
            inbound_loss_tracker: InboundLossTracker::default(),
        },
        connected.rx,
    ))
}

async fn handle_runtime_command(
    call: &mut ActiveCall,
    room_events: &mut Option<mpsc::UnboundedReceiver<RoomEvent>>,
    switch_tx: &mpsc::UnboundedSender<AudioSwitchOutcome>,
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
            if let Ok(mut state) = call.audio_state.lock() {
                state.mic_muted = muted;
            }
        }
        WorkerCommand::SetDeafened { deafened } => {
            if let Ok(mut state) = call.audio_state.lock() {
                state.deafened = deafened;
                if deafened {
                    state.mic_muted = true;
                }
            }
        }
        WorkerCommand::SetVoiceMode { mode } => {
            if let Ok(mut state) = call.audio_state.lock() {
                state.voice_gate.set_mode(mode);
            }
        }
        WorkerCommand::SetPeerVolume { user_id, gain } => {
            if let Ok(mut state) = call.audio_state.lock() {
                state.peer_volumes.insert(user_id, clamp_peer_gain(gain));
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
            if enabled && let Some(room) = call.room.as_ref() {
                match start_camera_publisher(room, resolved_device, Arc::clone(&call.shm_writer))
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
        WorkerCommand::ListScreenSources => {
            tracing::debug!("screen share worker listing not wired yet");
            emit_event(&WorkerEvent::ScreenSourcesUpdated {
                video: Vec::new(),
                audio: Vec::new(),
            });
        }
        WorkerCommand::StartScreenShare { .. } => {
            tracing::debug!("StartScreenShare not wired yet");
        }
        WorkerCommand::UpdateScreenShare { .. } => {
            tracing::debug!("UpdateScreenShare not wired yet");
        }
        WorkerCommand::StopScreenShare => {
            tracing::debug!("StopScreenShare not wired yet");
        }
        WorkerCommand::SetScreenShareVolume { .. } => {
            tracing::debug!("SetScreenShareVolume not wired yet");
        }
        WorkerCommand::ForcePttRelease => {
            if let Ok(mut state) = call.audio_state.lock() {
                state.voice_gate.force_release();
            }
        }
        WorkerCommand::Join { .. } | WorkerCommand::Leave => {}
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

fn handle_room_event(call: &mut ActiveCall, event: RoomEvent) -> Option<String> {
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
        RoomEvent::ActiveSpeakersChanged { speakers } => {
            let next_speakers: HashSet<Uuid> = speakers
                .into_iter()
                .filter_map(|participant| Uuid::parse_str(participant.identity().as_str()).ok())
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
            if let Ok(user_id) = Uuid::parse_str(participant.identity().as_str()) {
                if call.active_speakers.remove(&user_id) {
                    emit_event(&WorkerEvent::SpeakingChanged {
                        user_id,
                        speaking: false,
                    });
                }
                if let Ok(mut state) = call.audio_state.lock() {
                    state.peer_queues.remove(&user_id);
                }
            }
        }
        RoomEvent::TrackSubscribed {
            track, participant, ..
        } => {
            let peer_id = Uuid::parse_str(participant.identity().as_str()).unwrap_or_default();
            match track {
                RemoteTrack::Audio(audio_track) => {
                    let stream = NativeAudioStream::new(
                        audio_track.rtc_track(),
                        TARGET_SAMPLE_RATE as i32,
                        1,
                    );
                    let audio_state = Arc::clone(&call.audio_state);
                    let task = tokio::spawn(async move {
                        pump_remote_audio_stream(peer_id, stream, audio_state).await;
                    });
                    call.remote_tasks.push(task);
                }
                RemoteTrack::Video(video_track) => {
                    let stream = NativeVideoStream::new(video_track.rtc_track());
                    let shm_writer = Arc::clone(&call.shm_writer);
                    let task = tokio::spawn(async move {
                        pump_remote_video_stream(peer_id, stream, shm_writer).await;
                    });
                    call.remote_tasks.push(task);
                }
            }
        }
        RoomEvent::TrackUnsubscribed { participant, .. } => {
            if let Ok(peer_id) = Uuid::parse_str(participant.identity().as_str())
                && let Ok(mut state) = call.audio_state.lock()
            {
                state.peer_queues.remove(&peer_id);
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
                    screen_codec: None,
                    screen_hw_encoder: None,
                    screen_bitrate_kbps: None,
                });
            }
        }
        _ => {}
    }
    None
}

async fn pump_remote_audio_stream(
    peer_id: Uuid,
    mut stream: NativeAudioStream,
    audio_state: Arc<Mutex<SharedAudioState>>,
) {
    let mut last_level_emit: Option<Instant> = None;
    let mut peak_rms = 0.0_f32;
    let mut last_emitted_active = false;
    while let Some(frame) = stream.next().await {
        let samples = frame.data.as_ref();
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
        if let Ok(mut state) = audio_state.lock() {
            let queue = state.peer_queues.entry(peer_id).or_default();
            for &sample in samples {
                if queue.len() >= MAX_MIXER_BUFFER_SAMPLES {
                    let _ = queue.pop_front();
                }
                queue.push_back(sample);
            }
        }
    }
    emit_event(&WorkerEvent::RemoteAudioLevel {
        user_id: peer_id,
        level: 0.0,
    });
}

async fn pump_remote_video_stream(
    peer_id: Uuid,
    mut stream: NativeVideoStream,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
) {
    let mut queue: DropOldestFrameQueue<I420Buffer> =
        DropOldestFrameQueue::new(MAX_FRAME_QUEUE_DEPTH);
    let mut rgba_scratch = Vec::new();

    while let Some(frame) = stream.next().await {
        let i420 = frame.buffer.to_i420();
        let _ = queue.push(i420);

        while let Some(buf) = queue.pop() {
            let width = buf.width();
            let height = buf.height();
            let (stride_y, stride_u, stride_v) = buf.strides();
            let (y, u, v) = buf.data();
            let Some(byte_len) = rudis_rtc::video::checked_rgba_len(width, height) else {
                continue;
            };
            rgba_scratch.resize(byte_len, 0);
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
            if i420_to_premul_rgba(&planes, &mut rgba_scratch)
                && let Ok(mut writer) = shm_writer.lock()
            {
                let _ =
                    writer.write_frame(VideoSlot::Remote(peer_id), width, height, &rgba_scratch);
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
                audio_state: Arc::new(Mutex::new(SharedAudioState::new(
                    VoiceMode::default(),
                    false,
                    false,
                ))),
                shm_writer: Arc::new(Mutex::new(shm_ring)),
                capture_stop_flag: Arc::new(AtomicBool::new(false)),
                playout_stop_flag: Arc::new(AtomicBool::new(false)),
                capture_thread: None,
                playout_thread: None,
                capture_switch: AudioSwitchTracker::default(),
                playout_switch: AudioSwitchTracker::default(),
                camera_handle: None,
                remote_tasks: Vec::new(),
                last_quality_transport: String::new(),
                last_quality: None,
                inbound_loss_tracker: InboundLossTracker::default(),
            };

            let (in_gen, in_stop, in_act) = call.capture_switch.start(Some("mic-B".to_string()));
            let (out_gen, out_stop, out_act) = call.playout_switch.start(Some("spk-B".to_string()));

            call.teardown_room_streams().await;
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
                result: Err("cancelled".to_string()),
            })
            .await;
            call.complete_audio_switch(AudioSwitchOutcome {
                kind: AudioSwitchKind::Output,
                generation: out_gen,
                device_id: Some("spk-B".to_string()),
                stop_flag: Arc::clone(&out_stop),
                activate_flag: Arc::clone(&out_act),
                result: Err("cancelled".to_string()),
            })
            .await;
            assert!(!in_act.load(Ordering::Acquire));
            assert!(!out_act.load(Ordering::Acquire));

            let _ = std::fs::remove_file(&shm_path);
        });
    }
}
