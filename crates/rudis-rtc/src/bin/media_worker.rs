//! Isolated LiveKit media worker binary (`rudis-media-worker`, Fallback O2).
//!
//! Launched on-demand by [`rudis_rtc::LiveKitMediaEngine`] via `rudis-platform::ManagedChild` for
//! the duration of a call and terminated on `Leave` or `stdin` EOF so 100% of `libwebrtc` memory
//! and OS threads are returned to the OS when idle.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, StreamTrait};
use futures_util::StreamExt;
use livekit::options::TrackPublishOptions;
use livekit::prelude::{
    LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
    RoomOptions, TrackSource,
};
use livekit::webrtc::audio_frame::AudioFrame;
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
    fill_synthetic_tone_pcm, mix_streams_48k, preferred_stream_config, resample_f32_to_mono_48k,
    resample_mono_48k_to_f32, resolve_input_device, resolve_output_device,
};
use rudis_rtc::ipc::{
    MAX_IPC_LINE_BYTES, SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, SYNTHETIC_CAMERA_ID,
    ShmVideoRing, WorkerCommand, WorkerEvent, decode_json_line, encode_json_line,
};
use rudis_rtc::stats::{InboundLossTracker, extract_webrtc_quality, update_active_speakers};
use rudis_rtc::video::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, DropOldestFrameQueue, I420Planes,
    MAX_FRAME_QUEUE_DEPTH, generate_synthetic_rgb24_frame, i420_to_premul_rgba, open_camera_720p,
    rgb24_to_i420, rgb24_to_premul_rgba,
};

const MAX_MIXER_BUFFER_SAMPLES: usize = TARGET_SAMPLE_RATE as usize / 2;
const MAX_CAPTURE_PENDING_SAMPLES: usize = FRAME_SAMPLES_10MS * 15;
const PLAYOUT_TARGET_MS: usize = 40;
const PLAYOUT_MAX_MS: usize = 150;
const DEFAULT_APM_STREAM_DELAY_MS: i32 = 40;
const MIC_LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(50);
const SYNTHETIC_TONE_FREQ_HZ: f64 = 440.0;
const SYNTHETIC_TONE_AMPLITUDE: f32 = 0.25;
const SYNTHETIC_CAMERA_WIDTH: u32 = 320;
const SYNTHETIC_CAMERA_HEIGHT: u32 = 240;
const SYNTHETIC_CAMERA_FRAME_INTERVAL: Duration = Duration::from_millis(66);
const STATS_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn push_bounded_drop_oldest<T: Copy>(queue: &mut VecDeque<T>, samples: &[T], max_len: usize) {
    if max_len == 0 {
        queue.clear();
        return;
    }
    if samples.len() >= max_len {
        queue.clear();
        let start = samples.len() - max_len;
        queue.extend(samples[start..].iter().copied());
        return;
    }
    let new_len = queue.len().saturating_add(samples.len());
    if new_len > max_len {
        let excess = new_len - max_len;
        queue.drain(..excess);
    }
    queue.extend(samples.iter().copied());
}

fn playout_samples_for_ms(dst_rate: u32, dst_channels: usize, ms: usize) -> usize {
    let frames = usize::try_from(dst_rate)
        .unwrap_or(TARGET_SAMPLE_RATE as usize)
        .saturating_mul(ms)
        / 1000;
    frames
        .saturating_mul(dst_channels.max(1))
        .max(FRAME_SAMPLES_10MS)
}

struct SharedAudioState {
    voice_gate: VoiceGate,
    mic_muted: bool,
    deafened: bool,
    peer_volumes: HashMap<Uuid, f32>,
    peer_queues: HashMap<Uuid, VecDeque<i16>>,
    apm: AudioProcessingModule,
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
    camera_handle: Option<CameraPublisherHandle>,
    remote_tasks: Vec<tokio::task::JoinHandle<()>>,
    last_quality_transport: String,
    last_quality: Option<(u32, u32, f32)>,
    inbound_loss_tracker: InboundLossTracker,
}

impl ActiveCall {
    async fn teardown_room_streams(&mut self) {
        self.capture_stop_flag.store(true, Ordering::Release);
        if let Some(mut cam) = self.camera_handle.take() {
            cam.stop();
        }
        for task in self.remote_tasks.drain(..) {
            task.abort();
        }
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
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

    fn restart_audio_capture(&mut self, device_id: Option<DeviceId>) {
        self.audio_in = device_id.clone();
        self.capture_stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
        if !self.disconnected
            && let Some(audio_source) = self.audio_source.clone()
        {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let rt_handle = tokio::runtime::Handle::current();
            let thread = spawn_audio_capture_thread(
                device_id,
                audio_source,
                Arc::clone(&self.audio_state),
                Arc::clone(&stop_flag),
                rt_handle,
            );
            self.capture_stop_flag = stop_flag;
            self.capture_thread = thread;
        }
    }

    fn restart_audio_playout(&mut self, device_id: Option<DeviceId>) {
        self.audio_out = device_id.clone();
        self.playout_stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.playout_thread.take() {
            let _ = handle.join();
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread = spawn_audio_playout_thread(
            device_id,
            Arc::clone(&self.audio_state),
            Arc::clone(&stop_flag),
        );
        self.playout_stop_flag = stop_flag;
        self.playout_thread = thread;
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
        self.room = Some(connected.room);
        self.audio_source = Some(connected.audio_source);
        self.capture_stop_flag = connected.capture_stop_flag;
        self.capture_thread = connected.capture_thread;
        self.camera_handle = connected.camera_handle;
        self.disconnected = false;
        Ok(connected.rx)
    }

    async fn shutdown(mut self) {
        self.playout_stop_flag.store(true, Ordering::Release);
        self.teardown_room_streams().await;
        if let Some(handle) = self.playout_thread.take() {
            let _ = handle.join();
        }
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
                            handle_runtime_command(call, &mut room_events, other).await;
                        }
                    }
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
    let rt_handle = tokio::runtime::Handle::current();
    let capture_thread = spawn_audio_capture_thread(
        audio_in,
        audio_source.clone(),
        audio_state,
        Arc::clone(&capture_stop_flag),
        rt_handle,
    );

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

    let playout_stop_flag = Arc::new(AtomicBool::new(false));
    let playout_thread = spawn_audio_playout_thread(
        audio_out.clone(),
        Arc::clone(&audio_state),
        Arc::clone(&playout_stop_flag),
    );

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
            call.restart_audio_capture(device_id);
        }
        WorkerCommand::SetAudioOutput { device_id } => {
            call.restart_audio_playout(device_id);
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

fn process_and_publish_capture_frame(
    frame_10ms: &mut [i16],
    audio_state: &Arc<Mutex<SharedAudioState>>,
    audio_source: &NativeAudioSource,
    rt_handle: &tokio::runtime::Handle,
    last_level_emit: &mut Option<Instant>,
    last_emitted_zero: &mut bool,
    peak_rms: &mut f32,
) {
    let now = Instant::now();
    let (transmitting, rms) = if let Ok(mut state) = audio_state.lock() {
        let _ = state
            .apm
            .process_stream(frame_10ms, TARGET_SAMPLE_RATE as i32, 1);
        let gate = state.voice_gate.evaluate(frame_10ms, now);
        let tx = !state.mic_muted && !state.deafened && gate.transmitting;
        (tx, gate.rms)
    } else {
        (false, 0.0)
    };

    *peak_rms = peak_rms.max(rms);
    let due = last_level_emit
        .is_none_or(|prev| now.saturating_duration_since(prev) >= MIC_LEVEL_EMIT_INTERVAL);
    if due {
        let is_zero = *peak_rms <= 0.0;
        if !is_zero || !*last_emitted_zero {
            emit_event(&WorkerEvent::LocalMicLevel { level: *peak_rms });
            *last_emitted_zero = is_zero;
        }
        *last_level_emit = Some(now);
        *peak_rms = 0.0;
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
    let _ = rt_handle.block_on(audio_source.capture_frame(&audio_frame));
}

fn spawn_audio_capture_thread(
    device_id: Option<DeviceId>,
    audio_source: NativeAudioSource,
    audio_state: Arc<Mutex<SharedAudioState>>,
    stop_flag: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("rudis-worker-audio-in".to_string())
        .spawn(move || {
            let mut frame_10ms = vec![0_i16; FRAME_SAMPLES_10MS];
            let mut last_level_emit: Option<Instant> = None;
            let mut last_emitted_zero = false;
            let mut peak_rms = 0.0_f32;

            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_INPUT_ID) {
                let mut phase = 0.0_f64;
                let mut next_tick = Instant::now();
                while !stop_flag.load(Ordering::Acquire) {
                    fill_synthetic_tone_pcm(
                        &mut phase,
                        SYNTHETIC_TONE_FREQ_HZ,
                        TARGET_SAMPLE_RATE,
                        SYNTHETIC_TONE_AMPLITUDE,
                        &mut frame_10ms,
                    );
                    process_and_publish_capture_frame(
                        &mut frame_10ms,
                        &audio_state,
                        &audio_source,
                        &rt_handle,
                        &mut last_level_emit,
                        &mut last_emitted_zero,
                        &mut peak_rms,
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

            let Ok(device) = resolve_input_device(device_id.as_deref()) else {
                return;
            };
            let Ok(supported) = device.default_input_config() else {
                return;
            };
            let (config, sample_format) = preferred_stream_config(supported);
            let src_rate = config.sample_rate.0;
            let src_channels = usize::from(config.channels);
            let pending = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(
                MAX_CAPTURE_PENDING_SAMPLES,
            )));
            let pending_cb = Arc::clone(&pending);

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let mut resampled = Vec::new();
                    device.build_input_stream(
                        &config,
                        move |data: &[f32], _| {
                            resample_f32_to_mono_48k(data, src_rate, src_channels, &mut resampled);
                            if let Ok(mut q) = pending_cb.lock() {
                                push_bounded_drop_oldest(
                                    &mut q,
                                    &resampled,
                                    MAX_CAPTURE_PENDING_SAMPLES,
                                );
                            }
                        },
                        |_| {},
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let mut f32_buf = Vec::new();
                    let mut resampled = Vec::new();
                    device.build_input_stream(
                        &config,
                        move |data: &[i16], _| {
                            f32_buf.clear();
                            f32_buf.extend(data.iter().map(|&s| f32::from(s) / 32_768.0));
                            resample_f32_to_mono_48k(
                                &f32_buf,
                                src_rate,
                                src_channels,
                                &mut resampled,
                            );
                            if let Ok(mut q) = pending_cb.lock() {
                                push_bounded_drop_oldest(
                                    &mut q,
                                    &resampled,
                                    MAX_CAPTURE_PENDING_SAMPLES,
                                );
                            }
                        },
                        |_| {},
                        None,
                    )
                }
                _ => return,
            };

            let Ok(stream) = stream else {
                return;
            };
            if stream.play().is_err() {
                return;
            }

            while !stop_flag.load(Ordering::Acquire) {
                let ready = if let Ok(mut q) = pending.lock() {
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
                    &audio_source,
                    &rt_handle,
                    &mut last_level_emit,
                    &mut last_emitted_zero,
                    &mut peak_rms,
                );
            }
            drop(stream);
        })
        .ok()
}

fn spawn_audio_playout_thread(
    device_id: Option<DeviceId>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    stop_flag: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("rudis-worker-audio-out".to_string())
        .spawn(move || {
            if device_id.as_deref() == Some(SYNTHETIC_AUDIO_OUTPUT_ID) {
                while !stop_flag.load(Ordering::Acquire) {
                    if let Ok(mut state) = audio_state.lock() {
                        for queue in state.peer_queues.values_mut() {
                            let n = queue.len().min(FRAME_SAMPLES_10MS);
                            queue.drain(..n);
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                return;
            }

            let Ok(device) = resolve_output_device(device_id.as_deref()) else {
                return;
            };
            let Ok(supported) = device.default_output_config() else {
                return;
            };
            let (config, sample_format) = preferred_stream_config(supported);
            let dst_rate = config.sample_rate.0;
            let dst_channels = usize::from(config.channels);
            let target_playout_samples =
                playout_samples_for_ms(dst_rate, dst_channels, PLAYOUT_TARGET_MS);
            let max_playout_samples =
                playout_samples_for_ms(dst_rate, dst_channels, PLAYOUT_MAX_MS);
            let out_queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(
                max_playout_samples,
            )));
            let out_cb = Arc::clone(&out_queue);

            let stream = match sample_format {
                SampleFormat::F32 => device.build_output_stream(
                    &config,
                    move |data: &mut [f32], _| {
                        if let Ok(mut q) = out_cb.lock() {
                            for slot in data.iter_mut() {
                                *slot = q.pop_front().unwrap_or(0.0);
                            }
                        } else {
                            data.fill(0.0);
                        }
                    },
                    |_| {},
                    None,
                ),
                SampleFormat::I16 => device.build_output_stream(
                    &config,
                    move |data: &mut [i16], _| {
                        if let Ok(mut q) = out_cb.lock() {
                            for slot in data.iter_mut() {
                                let val = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                                *slot = (val * 32_767.0).round() as i16;
                            }
                        } else {
                            data.fill(0);
                        }
                    },
                    |_| {},
                    None,
                ),
                _ => return,
            };

            let Ok(stream) = stream else {
                return;
            };
            if stream.play().is_err() {
                return;
            }

            let mut peer_chunks: Vec<(Vec<i16>, f32)> = Vec::new();
            let mut mixed_10ms = Vec::with_capacity(FRAME_SAMPLES_10MS);
            let mut resampled_out = Vec::new();

            while !stop_flag.load(Ordering::Acquire) {
                let queued = out_queue
                    .lock()
                    .map(|q| q.len())
                    .unwrap_or(max_playout_samples);
                if queued >= target_playout_samples {
                    thread::sleep(Duration::from_millis(3));
                    continue;
                }

                peer_chunks.clear();
                let deafened = if let Ok(mut state) = audio_state.lock() {
                    let deaf = state.deafened;
                    let volumes = state.peer_volumes.clone();
                    for (peer_id, queue) in state.peer_queues.iter_mut() {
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
                        let gain = volumes.get(peer_id).copied().unwrap_or(1.0);
                        peer_chunks.push((chunk, gain));
                    }
                    deaf
                } else {
                    true
                };

                if peer_chunks.is_empty() {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                let refs: Vec<(&[i16], f32)> = peer_chunks
                    .iter()
                    .map(|(buf, g)| (buf.as_slice(), *g))
                    .collect();
                mix_streams_48k(&refs, &mut mixed_10ms);
                if mixed_10ms.len() < FRAME_SAMPLES_10MS {
                    mixed_10ms.resize(FRAME_SAMPLES_10MS, 0);
                }

                if deafened {
                    mixed_10ms.fill(0);
                } else if let Ok(mut state) = audio_state.lock() {
                    let _ = state.apm.process_reverse_stream(
                        &mut mixed_10ms,
                        TARGET_SAMPLE_RATE as i32,
                        1,
                    );
                }

                resample_mono_48k_to_f32(&mixed_10ms, dst_rate, dst_channels, &mut resampled_out);
                if let Ok(mut q) = out_queue.lock() {
                    push_bounded_drop_oldest(&mut q, &resampled_out, max_playout_samples);
                }
            }
            drop(stream);
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
