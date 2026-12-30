//! Isolated LiveKit media worker binary (`rudis-media-worker`, Fallback O2).
//!
//! Launched on-demand by [`rudis_rtc::LiveKitMediaEngine`] via `rudis-platform::ManagedChild` for
//! the duration of a call and terminated on `Leave` or `stdin` EOF so 100% of `libwebrtc` memory
//! and OS threads are returned to the OS when idle.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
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
    LocalAudioTrack, LocalTrack, LocalVideoTrack, RemoteTrack, Room, RoomEvent, RoomOptions,
    TrackSource,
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
    FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE, VoiceGate, clamp_peer_gain, mix_streams_48k,
    preferred_stream_config, resample_f32_to_mono_48k, resample_mono_48k_to_f32,
    resolve_input_device, resolve_output_device,
};
use rudis_rtc::ipc::{
    ShmVideoRing, WorkerCommand, WorkerEvent, decode_json_line, encode_json_line,
};
use rudis_rtc::video::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, DropOldestFrameQueue, I420Planes,
    MAX_FRAME_QUEUE_DEPTH, i420_to_premul_rgba, open_camera_720p, rgb24_to_i420,
    rgb24_to_premul_rgba,
};

const MAX_MIXER_BUFFER_SAMPLES: usize = TARGET_SAMPLE_RATE as usize / 2;
const DEFAULT_APM_STREAM_DELAY_MS: i32 = 40;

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
    camera_device: Option<DeviceId>,
    camera_enabled: bool,
    disconnected: bool,
    room: Option<Room>,
    audio_state: Arc<Mutex<SharedAudioState>>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
    capture_stop_flag: Arc<AtomicBool>,
    playout_stop_flag: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    playout_thread: Option<JoinHandle<()>>,
    camera_handle: Option<CameraPublisherHandle>,
    remote_tasks: Vec<tokio::task::JoinHandle<()>>,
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
        if let Ok(mut state) = self.audio_state.lock() {
            state.peer_queues.clear();
        }
        if let Some(room) = self.room.take() {
            let _ = room.close().await;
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
        self.room = Some(connected.room);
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
        }
    }
}

async fn recv_room_event(rx: &mut Option<mpsc::UnboundedReceiver<RoomEvent>>) -> Option<RoomEvent> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn spawn_stdin_reader(cmd_tx: mpsc::UnboundedSender<WorkerCommand>) {
    let _ = thread::Builder::new()
        .name("rudis-worker-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => match decode_json_line::<WorkerCommand>(&line) {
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
        audio_source,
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
        audio_out,
        Arc::clone(&audio_state),
        Arc::clone(&playout_stop_flag),
    );

    Ok((
        ActiveCall {
            url,
            latest_token: token,
            audio_in,
            camera_device: camera,
            camera_enabled: with_video,
            disconnected: false,
            room: Some(connected.room),
            audio_state,
            shm_writer,
            capture_stop_flag: connected.capture_stop_flag,
            playout_stop_flag,
            capture_thread: connected.capture_thread,
            playout_thread,
            camera_handle: connected.camera_handle,
            remote_tasks: Vec::new(),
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
            if enabled || device_id.is_some() {
                call.camera_device = device_id.clone();
            }
            if let Some(mut existing) = call.camera_handle.take() {
                existing.stop();
                if let Some(sid) = &existing.track_sid
                    && let Some(room) = call.room.as_ref()
                {
                    let _ = room.local_participant().unpublish_track(sid).await;
                }
            }
            if enabled && let Some(room) = call.room.as_ref() {
                match start_camera_publisher(room, device_id, Arc::clone(&call.shm_writer)).await {
                    Ok(handle) => call.camera_handle = Some(handle),
                    Err(msg) => emit_event(&WorkerEvent::Error { message: msg }),
                }
            }
        }
        WorkerCommand::SetAudioInput { .. }
        | WorkerCommand::SetAudioOutput { .. }
        | WorkerCommand::Join { .. }
        | WorkerCommand::Leave => {}
    }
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
            for participant in speakers {
                if let Ok(user_id) = Uuid::parse_str(participant.identity().as_str()) {
                    emit_event(&WorkerEvent::SpeakingChanged {
                        user_id,
                        speaking: true,
                    });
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
        RoomEvent::ConnectionQualityChanged { quality, .. } => {
            emit_event(&WorkerEvent::ConnectionQualityChanged {
                rtt_ms: 0,
                loss_pct: 0.0,
                transport: format!("{quality:?}"),
            });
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
    while let Some(frame) = stream.next().await {
        if let Ok(mut state) = audio_state.lock() {
            let queue = state.peer_queues.entry(peer_id).or_default();
            for &sample in frame.data.as_ref() {
                if queue.len() >= MAX_MIXER_BUFFER_SAMPLES {
                    let _ = queue.pop_front();
                }
                queue.push_back(sample);
            }
        }
    }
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

async fn start_camera_publisher(
    room: &Room,
    device_id: Option<DeviceId>,
    shm_writer: Arc<Mutex<ShmVideoRing>>,
) -> Result<CameraPublisherHandle, String> {
    let video_source = NativeVideoSource::new(
        VideoResolution {
            width: DEFAULT_CAPTURE_WIDTH,
            height: DEFAULT_CAPTURE_HEIGHT,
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

            let mut y_buf = Vec::new();
            let mut u_buf = Vec::new();
            let mut v_buf = Vec::new();
            let mut rgba_buf = Vec::new();

            while !stop_for_thread.load(Ordering::Acquire) {
                match camera.frame() {
                    Ok(frame) => {
                        let res = frame.resolution();
                        let width = res.width();
                        let height = res.height();
                        if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                            let raw = decoded.as_raw();
                            if rgb24_to_i420(raw, width, height, &mut y_buf, &mut u_buf, &mut v_buf)
                            {
                                let mut i420 = I420Buffer::new(width, height);
                                let (dy, du, dv) = i420.data_mut();
                                let y_copy = dy.len().min(y_buf.len());
                                let u_copy = du.len().min(u_buf.len());
                                let v_copy = dv.len().min(v_buf.len());
                                dy[..y_copy].copy_from_slice(&y_buf[..y_copy]);
                                du[..u_copy].copy_from_slice(&u_buf[..u_copy]);
                                dv[..v_copy].copy_from_slice(&v_buf[..v_copy]);
                                let vf = VideoFrame::new(VideoRotation::VideoRotation0, i420);
                                let _ = source_for_thread.capture_frame(&vf);
                            }
                            if let Some(rgba_len) =
                                rudis_rtc::video::checked_rgba_len(width, height)
                            {
                                rgba_buf.resize(rgba_len, 0);
                                if rgb24_to_premul_rgba(raw, width, height, &mut rgba_buf)
                                    && let Ok(mut writer) = shm_writer.lock()
                                {
                                    let _ = writer.write_frame(
                                        VideoSlot::LocalPreview,
                                        width,
                                        height,
                                        &rgba_buf,
                                    );
                                }
                            }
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
                FRAME_SAMPLES_10MS * 8,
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
                                q.extend(resampled.iter().copied());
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
                                q.extend(resampled.iter().copied());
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

            let mut frame_10ms = vec![0_i16; FRAME_SAMPLES_10MS];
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

                let (transmitting, rms) = if let Ok(mut state) = audio_state.lock() {
                    let _ = state
                        .apm
                        .process_stream(&mut frame_10ms, TARGET_SAMPLE_RATE as i32, 1);
                    let gate = state.voice_gate.evaluate(&frame_10ms, Instant::now());
                    let tx = !state.mic_muted && !state.deafened && gate.transmitting;
                    (tx, gate.rms)
                } else {
                    (false, 0.0)
                };

                emit_event(&WorkerEvent::LocalMicLevel { level: rms });
                if !transmitting {
                    frame_10ms.fill(0);
                }
                let audio_frame = AudioFrame {
                    data: Cow::Borrowed(&frame_10ms),
                    sample_rate: TARGET_SAMPLE_RATE,
                    num_channels: 1,
                    samples_per_channel: FRAME_SAMPLES_10MS as u32,
                };
                let _ = rt_handle.block_on(audio_source.capture_frame(&audio_frame));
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
            let Ok(device) = resolve_output_device(device_id.as_deref()) else {
                return;
            };
            let Ok(supported) = device.default_output_config() else {
                return;
            };
            let (config, sample_format) = preferred_stream_config(supported);
            let dst_rate = config.sample_rate.0;
            let dst_channels = usize::from(config.channels);
            let out_queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(4800)));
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
                    thread::sleep(Duration::from_millis(10));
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
                    q.extend(resampled_out.iter().copied());
                }
                thread::sleep(Duration::from_millis(8));
            }
            drop(stream);
        })
        .ok()
}
