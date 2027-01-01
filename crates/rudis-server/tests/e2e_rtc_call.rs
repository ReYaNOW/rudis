//! Full-stack end-to-end RTC call test:
//! local `rudis-server` + PostgreSQL + real `livekit-server --dev` + two headless
//! `CoreRuntime` clients backed by `LiveKitMediaEngine` (`rudis-media-worker`) using
//! deterministic synthetic audio/video devices.
//!
//! Run with:
//! `DATABASE_URL=postgres://... make test-e2e-rtc`

use std::collections::HashSet;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rudis_core::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand,
    CoreRuntime, CoreRuntimeConfig, CountingUiWaker, FrameSink, InMemorySecretStore,
    InMemoryStorage, MediaEngine, MediaEvent, NoopNotificationSink, StateStorage, UiVideoFrame,
    VideoSlot, WsConnectionState,
};
use rudis_platform::process::{ManagedChild, run_command_output};
use rudis_proto::{AttachmentUploadMode, CallStatus, ChatKind};
use rudis_rtc::video::is_synthetic_color_bars_premul_rgba;
use rudis_rtc::{
    LiveKitMediaEngine, SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, SYNTHETIC_CAMERA_ID,
};
use rudis_server::config::{LiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::livekit::{HttpLiveKitClient, room_name_for_call};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

const STEP_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(20);
const LIVEKIT_READY_TIMEOUT: Duration = Duration::from_secs(10);
const NETEM_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_E2E_LK_KEY: &str = "e2e-lk-key";
const DEFAULT_E2E_LK_SECRET: &str = "e2e-lk-secret-32-bytes-minimum00";

// ---------------------------------------------------------------------------
// Loopback tc netem controller (for degraded-network E2E inside `unshare -Urn`)
// ---------------------------------------------------------------------------

struct NetemController;

impl NetemController {
    fn new_probed() -> Self {
        Self::probe_or_panic();
        Self
    }

    fn probe_or_panic() {
        let mut add_cmd = Command::new("tc");
        add_cmd.args([
            "qdisc", "replace", "dev", "lo", "root", "netem", "delay", "1ms",
        ]);
        let add_out = run_command_output(&mut add_cmd, NETEM_CMD_TIMEOUT).unwrap_or_else(|err| {
            panic!(
                "failed to execute `tc` for netem probe ({err}); \
                 run via `make test-e2e-rtc-degraded` inside `unshare -Urn`"
            )
        });
        assert!(
            add_out.status.success(),
            "`tc qdisc replace dev lo root netem delay 1ms` failed (status={}): stdout='{}' stderr='{}'; \
             run via `make test-e2e-rtc-degraded` inside `unshare -Urn`",
            add_out.status,
            String::from_utf8_lossy(&add_out.stdout).trim(),
            String::from_utf8_lossy(&add_out.stderr).trim(),
        );

        let mut del_cmd = Command::new("tc");
        del_cmd.args(["qdisc", "del", "dev", "lo", "root"]);
        let del_out = run_command_output(&mut del_cmd, NETEM_CMD_TIMEOUT).unwrap_or_else(|err| {
            panic!(
                "failed to execute `tc` to clear netem probe ({err}); \
                 run via `make test-e2e-rtc-degraded` inside `unshare -Urn`"
            )
        });
        assert!(
            del_out.status.success(),
            "`tc qdisc del dev lo root` failed during probe (status={}): stdout='{}' stderr='{}'; \
             run via `make test-e2e-rtc-degraded` inside `unshare -Urn`",
            del_out.status,
            String::from_utf8_lossy(&del_out.stdout).trim(),
            String::from_utf8_lossy(&del_out.stderr).trim(),
        );
    }

    fn apply(&mut self, args: &[&str]) {
        let mut cmd = Command::new("tc");
        cmd.args(["qdisc", "replace", "dev", "lo", "root", "netem"])
            .args(args);
        let out = run_command_output(&mut cmd, NETEM_CMD_TIMEOUT)
            .unwrap_or_else(|err| panic!("failed to execute `tc` netem apply {args:?}: {err}"));
        assert!(
            out.status.success(),
            "`tc qdisc replace dev lo root netem {}` failed (status={}): stdout='{}' stderr='{}'",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }

    fn clear(&mut self) {
        let mut cmd = Command::new("tc");
        cmd.args(["qdisc", "del", "dev", "lo", "root"]);
        let _ = run_command_output(&mut cmd, NETEM_CMD_TIMEOUT);
    }
}

impl Drop for NetemController {
    fn drop(&mut self) {
        self.clear();
    }
}

// ---------------------------------------------------------------------------
// LiveKit server harness (external LIVEKIT_URL or local `livekit-server --dev`)
// ---------------------------------------------------------------------------

struct LiveKitHarness {
    public_url: String,
    internal_url: String,
    api_key: String,
    api_secret: String,
    child: Option<ManagedChild>,
    log_path: Option<PathBuf>,
}

impl Drop for LiveKitHarness {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.terminate(Duration::from_secs(2));
        }
        if let Some(log_path) = self.log_path.take()
            && !std::thread::panicking()
        {
            let _ = std::fs::remove_file(log_path);
        }
    }
}

impl LiveKitHarness {
    async fn start() -> Self {
        if let Some(public_url) = non_empty_env("LIVEKIT_URL") {
            let api_key = non_empty_env("LIVEKIT_API_KEY").unwrap_or_else(|| "devkey".to_owned());
            let api_secret =
                non_empty_env("LIVEKIT_API_SECRET").unwrap_or_else(|| "secret".to_owned());
            let internal_url = non_empty_env("LIVEKIT_INTERNAL_URL")
                .unwrap_or_else(|| ws_url_to_http_url(&public_url));
            return Self {
                public_url,
                internal_url,
                api_key,
                api_secret,
                child: None,
                log_path: None,
            };
        }

        let binary = resolve_livekit_binary();
        let port = pick_free_tcp_port();
        let api_key = DEFAULT_E2E_LK_KEY.to_owned();
        let api_secret = DEFAULT_E2E_LK_SECRET.to_owned();
        let keys_arg = format!("{api_key}: {api_secret}");
        let log_path = std::env::temp_dir().join(format!("rudis-e2e-livekit-{port}.log"));
        let log_file = std::fs::File::create(&log_path).expect("create livekit log file");
        let log_file_err = log_file.try_clone().expect("clone livekit log file");

        let mut cmd = Command::new(&binary);
        cmd.arg("--dev")
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--node-ip")
            .arg("127.0.0.1")
            .arg("--keys")
            .arg(&keys_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_file_err));
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(var);
        }

        let mut child = ManagedChild::spawn(&mut cmd).unwrap_or_else(|err| {
            panic!(
                "failed to spawn livekit-server binary '{}': {err}",
                binary.display()
            )
        });

        let internal_url = format!("http://127.0.0.1:{port}");
        let public_url = format!("ws://127.0.0.1:{port}");
        wait_for_livekit_ready(&internal_url, &mut child).await;

        Self {
            public_url,
            internal_url,
            api_key,
            api_secret,
            child: Some(child),
            log_path: Some(log_path),
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn ws_url_to_http_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        url.to_owned()
    }
}

fn pick_free_tcp_port() -> u16 {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral TCP port");
    listener.local_addr().expect("ephemeral local addr").port()
}

fn resolve_livekit_binary() -> PathBuf {
    if let Some(explicit) = non_empty_env("LIVEKIT_BIN") {
        let path = PathBuf::from(explicit);
        assert!(
            path.is_file(),
            "LIVEKIT_BIN points to missing file: {}",
            path.display()
        );
        return path;
    }

    let bin_name = format!("livekit-server{}", std::env::consts::EXE_SUFFIX);
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    panic!("livekit-server binary not found in PATH and LIVEKIT_BIN / LIVEKIT_URL are unset");
}

fn resolve_media_worker_binary() -> PathBuf {
    if let Some(explicit) = non_empty_env("RUDIS_MEDIA_WORKER_BIN") {
        let path = PathBuf::from(explicit);
        assert!(
            path.is_file(),
            "RUDIS_MEDIA_WORKER_BIN points to missing file: {}",
            path.display()
        );
        return path;
    }

    let bin_name = format!("rudis-media-worker{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join(&bin_name);
        if sibling.is_file() {
            return sibling;
        }
        if let Some(grandparent) = parent.parent() {
            let target_debug = grandparent.join(&bin_name);
            if target_debug.is_file() {
                return target_debug;
            }
        }
    }

    panic!(
        "rudis-media-worker binary not found; set RUDIS_MEDIA_WORKER_BIN or build with \
         `cargo build -p rudis-rtc --bin rudis-media-worker`"
    );
}

async fn wait_for_livekit_ready(internal_url: &str, child: &mut ManagedChild) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .user_agent("rudis-e2e-rtc/1.0")
        .build()
        .expect("build reqwest client");
    let probe_url = format!("{}/", internal_url.trim_end_matches('/'));
    let deadline = Instant::now() + LIVEKIT_READY_TIMEOUT;

    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("livekit-server exited prematurely before becoming ready: {status}");
        }
        if let Ok(resp) = client.get(&probe_url).send().await
            && resp.status().is_success()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    panic!("timed out waiting for livekit-server HTTP 200 at {probe_url}");
}

// ---------------------------------------------------------------------------
// Real rudis-server harness backed by HttpLiveKitClient
// ---------------------------------------------------------------------------

struct E2eRtcServer {
    base_url: String,
    static_invite: String,
    storage_dir: PathBuf,
    livekit: Arc<HttpLiveKitClient>,
}

impl Drop for E2eRtcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl E2eRtcServer {
    async fn start(pool: PgPool, lk: &LiveKitHarness) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-e2e-rtc-server-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = lk.public_url.clone();
        cfg.livekit_internal_url = lk.internal_url.clone();
        cfg.livekit_api_key = lk.api_key.clone();
        cfg.livekit_api_secret = lk.api_secret.clone();

        let livekit = Arc::new(HttpLiveKitClient::from_config(&cfg));
        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
        let state = AppState::with_ws_hub(pool.clone(), cfg, livekit.clone(), ws_hub)
            .expect("build AppState");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        let row = sqlx::query(
            "SELECT static_invite_code_encrypted, static_invite_nonce \
             FROM server_settings WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("load static invite");
        let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
        let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
        let static_invite = state
            .keys
            .decrypt_invite(&ct, &nonce)
            .expect("decrypt static invite");

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind e2e server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            base_url: format!("http://{addr}"),
            static_invite,
            storage_dir,
            livekit,
        }
    }
}

// ---------------------------------------------------------------------------
// Headless CoreRuntime + LiveKitMediaEngine client wrapper
// ---------------------------------------------------------------------------

struct RtcTestClient {
    runtime: CoreRuntime,
    snapshots: watch::Receiver<Arc<AppStateSnapshot>>,
    storage: Arc<InMemoryStorage>,
    media: Arc<LiveKitMediaEngine>,
}

impl RtcTestClient {
    fn spawn(label: &str, worker_bin: PathBuf) -> Self {
        let storage = Arc::new(InMemoryStorage::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(LiveKitMediaEngine::with_worker_binary(worker_bin));
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());
        let config = CoreRuntimeConfig {
            call_fsm: CallFsmConfig::default(),
            ws_backoff: BackoffPolicy {
                base_ms: 40,
                max_ms: 150,
                jitter_ratio: 0.1,
            },
            device_label: label.to_owned(),
            ..CoreRuntimeConfig::default()
        };
        let runtime = CoreRuntime::with_config(
            storage.clone(),
            secrets,
            media.clone(),
            notifications,
            waker,
            config,
        )
        .expect("spawn CoreRuntime");
        let snapshots = runtime.subscribe_snapshots();
        Self {
            runtime,
            snapshots,
            storage,
            media,
        }
    }

    fn send(&self, cmd: CoreCommand) {
        assert!(self.runtime.send_command(cmd), "CoreRuntime channel closed");
    }

    async fn wait_for<F>(&mut self, description: &str, mut predicate: F) -> AppStateSnapshot
    where
        F: FnMut(&AppStateSnapshot) -> bool,
    {
        {
            let current = (**self.snapshots.borrow()).clone();
            if predicate(&current) {
                return current;
            }
        }

        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let latest = (**self.snapshots.borrow()).clone();
                panic!(
                    "timed out waiting for {description}; auth={:?} ws={:?} call={:?} banner={:?}",
                    latest.auth_phase, latest.ws_state, latest.active_call, latest.status_banner
                );
            }
            match tokio::time::timeout(remaining, self.snapshots.changed()).await {
                Ok(Ok(())) => {
                    let current = (**self.snapshots.borrow()).clone();
                    if predicate(&current) {
                        return current;
                    }
                }
                Ok(Err(_)) => panic!("snapshot channel closed while waiting for {description}"),
                Err(_) => {
                    let latest = (**self.snapshots.borrow()).clone();
                    panic!(
                        "timed out waiting for {description}; auth={:?} ws={:?} call={:?} banner={:?}",
                        latest.auth_phase,
                        latest.ws_state,
                        latest.active_call,
                        latest.status_banner
                    );
                }
            }
        }
    }

    async fn select_synthetic_devices(&mut self, label: &str) {
        self.send(CoreCommand::SelectDevices {
            audio_in: Some(SYNTHETIC_AUDIO_INPUT_ID.to_owned()),
            audio_out: Some(SYNTHETIC_AUDIO_OUTPUT_ID.to_owned()),
            camera: Some(SYNTHETIC_CAMERA_ID.to_owned()),
        });
        self.wait_for(&format!("{label} synthetic devices selected"), |s| {
            s.settings.selected_audio_input.as_deref() == Some(SYNTHETIC_AUDIO_INPUT_ID)
                && s.settings.selected_audio_output.as_deref() == Some(SYNTHETIC_AUDIO_OUTPUT_ID)
                && s.settings.selected_camera.as_deref() == Some(SYNTHETIC_CAMERA_ID)
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// Media verification helpers
// ---------------------------------------------------------------------------

struct RemoteVideoTracker {
    expected_peer: Uuid,
    after_version: u64,
    valid_versions: HashSet<u64>,
    max_version: u64,
    last_dims: Option<(u32, u32)>,
}

impl RemoteVideoTracker {
    fn after(expected_peer: Uuid, after_version: u64) -> Self {
        Self {
            expected_peer,
            after_version,
            valid_versions: HashSet::new(),
            max_version: after_version,
            last_dims: None,
        }
    }

    fn has_at_least(&self, min_frames: usize) -> bool {
        self.valid_versions.len() >= min_frames
    }
}

impl FrameSink for RemoteVideoTracker {
    fn on_frame(&mut self, frame: &UiVideoFrame) {
        if frame.slot == VideoSlot::Remote(self.expected_peer)
            && frame.width > 0
            && frame.height > 0
            && is_synthetic_color_bars_premul_rgba(frame.width, frame.height, &frame.premul_rgba)
        {
            if frame.version > self.after_version {
                self.valid_versions.insert(frame.version);
            }
            self.max_version = self.max_version.max(frame.version);
            self.last_dims = Some((frame.width, frame.height));
        }
    }
}

fn latest_remote_video_version(client: &RtcTestClient, expected_peer: Uuid) -> u64 {
    let mut tracker = RemoteVideoTracker::after(expected_peer, 0);
    client.runtime.poll_video_frames(&mut tracker);
    tracker.max_version
}

async fn wait_for_bidirectional_video(
    alice: (&RtcTestClient, Uuid, u64),
    bob: (&RtcTestClient, Uuid, u64),
    min_frames: usize,
    timeout: Duration,
    label: &str,
) -> (u64, u64) {
    let (alice_client, alice_id, alice_after_version) = alice;
    let (bob_client, bob_id, bob_after_version) = bob;
    let mut alice_video = RemoteVideoTracker::after(bob_id, alice_after_version);
    let mut bob_video = RemoteVideoTracker::after(alice_id, bob_after_version);
    let video_deadline = Instant::now() + timeout;
    while !(alice_video.has_at_least(min_frames) && bob_video.has_at_least(min_frames)) {
        assert!(
            Instant::now() < video_deadline,
            "timed out waiting for bidirectional synthetic video frames ({label}): \
             alice_versions={} (after={alice_after_version}, max={}, dims={:?}), \
             bob_versions={} (after={bob_after_version}, max={}, dims={:?})",
            alice_video.valid_versions.len(),
            alice_video.max_version,
            alice_video.last_dims,
            bob_video.valid_versions.len(),
            bob_video.max_version,
            bob_video.last_dims
        );
        alice_client.runtime.poll_video_frames(&mut alice_video);
        bob_client.runtime.poll_video_frames(&mut bob_video);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    (alice_video.max_version, bob_video.max_version)
}

fn latency_stats(samples_ms: &[u128]) -> (u128, u128, u128) {
    let mut sorted = samples_ms.to_vec();
    sorted.sort_unstable();
    let min_ms = sorted[0];
    let max_ms = sorted[sorted.len() - 1];
    let median_ms = if sorted.len().is_multiple_of(2) {
        let mid = sorted.len() / 2;
        (sorted[mid - 1] + sorted[mid]) / 2
    } else {
        sorted[sorted.len() / 2]
    };
    (min_ms, median_ms, max_ms)
}

async fn measure_audio_latency_ms(
    alice: &mut RtcTestClient,
    bob: &RtcTestClient,
    bob_events: &mut broadcast::Receiver<MediaEvent>,
    alice_id: Uuid,
    probes: usize,
    audio_threshold: f32,
    already_muted: bool,
) -> Vec<u128> {
    let mut samples_ms = Vec::with_capacity(probes);
    for probe in 0..probes {
        if probe > 0 || !already_muted {
            alice.send(CoreCommand::SetMuted(true));
            alice
                .wait_for("alice mic muted for latency probe", |s| {
                    s.active_call.as_ref().is_some_and(|c| c.muted)
                })
                .await;
            drain_media_events(bob_events);
            wait_for_media_event(
                bob,
                bob_events,
                "bob receives Alice silence before latency probe",
                MEDIA_TIMEOUT,
                |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level < 0.01),
            )
            .await;
        }
        drain_media_events(bob_events);
        tokio::time::sleep(Duration::from_millis(80)).await;
        drain_media_events(bob_events);

        let t0 = Instant::now();
        alice.send(CoreCommand::SetMuted(false));
        wait_for_media_event(
            bob,
            bob_events,
            &format!("bob receives Alice RemoteAudioLevel > {audio_threshold} for latency probe"),
            MEDIA_TIMEOUT,
            |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level > audio_threshold),
        )
        .await;
        samples_ms.push(t0.elapsed().as_millis());

        alice
            .wait_for("alice mic unmuted after latency probe", |s| {
                s.active_call.as_ref().is_some_and(|c| !c.muted)
            })
            .await;
    }
    samples_ms
}

async fn wait_for_media_event<F>(
    client: &RtcTestClient,
    rx: &mut broadcast::Receiver<MediaEvent>,
    description: &str,
    timeout: Duration,
    mut predicate: F,
) where
    F: FnMut(&MediaEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut seen_events: Vec<String> = Vec::new();
    let mut mic_level_count = 0_u64;
    let mut remote_audio_count = 0_u64;
    let mut max_remote_level = 0.0_f32;
    let mut last_remote_level = 0.0_f32;
    let mut lagged_count = 0_u64;

    let format_diag = |seen: &[String],
                       mic_n: u64,
                       remote_n: u64,
                       max_lvl: f32,
                       last_lvl: f32,
                       lagged: u64|
     -> String {
        let latest = client.snapshots.borrow().clone();
        format!(
            "worker_running={} lagged={lagged} mic_levels={mic_n} remote_audio_levels={remote_n} \
                 max_remote_level={max_lvl:.4} last_remote_level={last_lvl:.4} \
                 seen_events={seen:?} call={:?} incoming={:?} banner={:?} livekit_degraded={}",
            client.media.is_worker_running(),
            latest.active_call,
            latest.incoming_call,
            latest.status_banner,
            latest.livekit_degraded
        )
    };

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for media event: {description}; {}",
                format_diag(
                    &seen_events,
                    mic_level_count,
                    remote_audio_count,
                    max_remote_level,
                    last_remote_level,
                    lagged_count
                )
            );
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event)) => {
                if predicate(&event) {
                    return;
                }
                match &event {
                    MediaEvent::LocalMicLevel(_) => {
                        mic_level_count = mic_level_count.saturating_add(1);
                    }
                    MediaEvent::RemoteAudioLevel { level, .. } => {
                        remote_audio_count = remote_audio_count.saturating_add(1);
                        max_remote_level = max_remote_level.max(*level);
                        last_remote_level = *level;
                    }
                    other => {
                        if seen_events.len() < 50 {
                            seen_events.push(format!("{other:?}"));
                        }
                    }
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                lagged_count = lagged_count.saturating_add(skipped);
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                panic!(
                    "media event channel closed while waiting for {description}; {}",
                    format_diag(
                        &seen_events,
                        mic_level_count,
                        remote_audio_count,
                        max_remote_level,
                        last_remote_level,
                        lagged_count
                    )
                );
            }
            Err(_) => {
                panic!(
                    "timed out waiting for media event: {description}; {}",
                    format_diag(
                        &seen_events,
                        mic_level_count,
                        remote_audio_count,
                        max_remote_level,
                        last_remote_level,
                        lagged_count
                    )
                );
            }
        }
    }
}

fn drain_media_events(rx: &mut broadcast::Receiver<MediaEvent>) {
    while matches!(
        rx.try_recv(),
        Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_))
    ) {}
}

/// Minimal pure-Rust valid PNG encoder (RGB) using stored zlib blocks.
fn make_minimal_png(width: u32, height: u32, pixel: [u8; 3]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&out[4..]).to_be_bytes());
        out
    }

    let mut scanline = Vec::with_capacity(1 + (width as usize) * 3);
    scanline.push(0u8);
    for _ in 0..width {
        scanline.extend_from_slice(&pixel);
    }
    let mut raw = Vec::with_capacity((height as usize) * scanline.len());
    for _ in 0..height {
        raw.extend_from_slice(&scanline);
    }

    let mut zlib = vec![0x78u8, 0x01];
    let mut offset = 0usize;
    while offset < raw.len() {
        let take = (raw.len() - offset).min(65535);
        zlib.push(u8::from(offset + take == raw.len()));
        let len = take as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + take]);
        offset += take;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);

    let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &zlib));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

// ---------------------------------------------------------------------------
// Test phases
// ---------------------------------------------------------------------------

async fn phase_auth_and_dm(
    server: &E2eRtcServer,
    alice: &mut RtcTestClient,
    bob: &mut RtcTestClient,
) -> (Uuid, Uuid, Uuid) {
    alice.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "alice_rtc_e2e".to_owned(),
        display_name: "Alice RTC".to_owned(),
        password: "AliceRtcPassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    let alice_snap = alice
        .wait_for("alice registered + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me.is_some()
        })
        .await;
    let alice_id = alice_snap.me.as_ref().expect("alice me").id;

    bob.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "bob_rtc_e2e".to_owned(),
        display_name: "Bob RTC".to_owned(),
        password: "BobRtcPassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    let bob_snap = bob
        .wait_for("bob registered + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me.is_some()
        })
        .await;
    let bob_id = bob_snap.me.as_ref().expect("bob me").id;

    alice.select_synthetic_devices("alice").await;
    bob.select_synthetic_devices("bob").await;

    alice.send(CoreCommand::CreateDm {
        peer_user_id: bob_id,
    });
    let snap = alice
        .wait_for("alice DM created", |s| {
            s.chats.iter().any(|c| c.kind == ChatKind::Dm)
        })
        .await;
    let dm_id = snap
        .chats
        .iter()
        .find(|c| c.kind == ChatKind::Dm)
        .expect("dm chat")
        .id;
    bob.wait_for("bob sees DM", |s| s.chats.iter().any(|c| c.id == dm_id))
        .await;

    alice.send(CoreCommand::SelectChat {
        chat_id: Some(dm_id),
    });
    bob.send(CoreCommand::SelectChat {
        chat_id: Some(dm_id),
    });
    alice
        .wait_for("alice selected DM", |s| s.selected_chat_id == Some(dm_id))
        .await;
    bob.wait_for("bob selected DM", |s| s.selected_chat_id == Some(dm_id))
        .await;

    (alice_id, bob_id, dm_id)
}

async fn phase_auth_dm_and_attachment(
    server: &E2eRtcServer,
    alice: &mut RtcTestClient,
    bob: &mut RtcTestClient,
) -> (Uuid, Uuid, Uuid) {
    let (alice_id, bob_id, dm_id) = phase_auth_and_dm(server, alice, bob).await;

    alice.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "hello-rtc-e2e".to_owned(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    bob.wait_for("bob received text message", |s| {
        s.messages.iter().any(|m| m.body == "hello-rtc-e2e")
    })
    .await;

    // Upload valid PNG attachment as a file so exact bytes are preserved round-trip.
    let png_bytes = make_minimal_png(16, 12, [42, 180, 96]);
    alice.send(CoreCommand::UploadAttachment {
        chat_id: dm_id,
        filename: "rtc-e2e.png".to_owned(),
        mime_type: "image/png".to_owned(),
        bytes: png_bytes.clone(),
        mode: AttachmentUploadMode::File,
    });
    let upload_snap = alice
        .wait_for("alice uploaded PNG attachment", |s| {
            !s.pending_uploads.is_empty()
        })
        .await;
    let attachment = upload_snap.pending_uploads[0].clone();

    alice.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "attachment-rtc-e2e".to_owned(),
        reply_to_id: None,
        attachment_ids: vec![attachment.id],
    });
    bob.wait_for("bob received attachment message", |s| {
        s.messages
            .iter()
            .any(|m| m.attachments.iter().any(|a| a.id == attachment.id))
    })
    .await;

    let save_rel = "downloads/rtc-e2e.png".to_owned();
    bob.send(CoreCommand::DownloadAttachment {
        attachment_id: attachment.id,
        save_path: Some(save_rel.clone()),
    });
    bob.wait_for("bob downloaded attachment", |s| {
        matches!(
            s.attachment_states.get(&attachment.id),
            Some(AttachmentLoadState::Ready { local_path: Some(p) }) if p == &save_rel
        )
    })
    .await;
    let downloaded = bob
        .storage
        .read_file(&save_rel)
        .expect("read downloaded attachment")
        .expect("downloaded attachment exists");
    assert_eq!(downloaded, png_bytes, "downloaded attachment bytes differ");

    (alice_id, bob_id, dm_id)
}

async fn start_and_connect_video_call(
    alice: &mut RtcTestClient,
    bob: &mut RtcTestClient,
    alice_events: &mut broadcast::Receiver<MediaEvent>,
    bob_events: &mut broadcast::Receiver<MediaEvent>,
    alice_id: Uuid,
    dm_id: Uuid,
) -> Uuid {
    alice.send(CoreCommand::StartCall {
        chat_id: dm_id,
        with_video: true,
    });
    let alice_call_snap = alice
        .wait_for("alice started video call", |s| {
            s.active_call.as_ref().is_some_and(|c| c.chat_id == dm_id)
        })
        .await;
    let call_id = alice_call_snap
        .active_call
        .as_ref()
        .expect("alice active call")
        .call_id;

    bob.wait_for("bob sees incoming video call", |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|ic| ic.call_id == call_id && ic.caller_id == alice_id)
    })
    .await;

    bob.send(CoreCommand::AcceptCall {
        call_id,
        with_video: true,
    });

    wait_for_media_event(
        alice,
        alice_events,
        "alice MediaEvent::Connected",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::Connected),
    )
    .await;
    wait_for_media_event(
        bob,
        bob_events,
        "bob MediaEvent::Connected",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::Connected),
    )
    .await;

    bob.wait_for("bob call active", |s| {
        s.active_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_id && c.status == CallStatus::Active)
    })
    .await;

    call_id
}

async fn phase_video_call_audio_and_mute(
    alice: &mut RtcTestClient,
    bob: &mut RtcTestClient,
    alice_id: Uuid,
    bob_id: Uuid,
    dm_id: Uuid,
) -> Uuid {
    let mut alice_events = alice.media.subscribe_events();
    let mut bob_events = bob.media.subscribe_events();

    let call_id = start_and_connect_video_call(
        alice,
        bob,
        &mut alice_events,
        &mut bob_events,
        alice_id,
        dm_id,
    )
    .await;

    // Verify bidirectional synthetic video frames (color bars, >= 2 distinct versions each).
    let _ = wait_for_bidirectional_video(
        (alice, alice_id, 0),
        (bob, bob_id, 0),
        2,
        MEDIA_TIMEOUT,
        "clean",
    )
    .await;

    // Verify bidirectional synthetic audio levels (> 0.05 on both peers).
    wait_for_media_event(
        alice,
        &mut alice_events,
        "alice receives Bob RemoteAudioLevel > 0.05",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == bob_id && *level > 0.05),
    )
    .await;
    wait_for_media_event(
        bob,
        &mut bob_events,
        "bob receives Alice RemoteAudioLevel > 0.05",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level > 0.05),
    )
    .await;

    // Verify Alice mute causes silence (< 0.01) on Bob's side.
    alice.send(CoreCommand::SetMuted(true));
    alice
        .wait_for("alice mic muted", |s| {
            s.active_call.as_ref().is_some_and(|c| c.muted)
        })
        .await;
    drain_media_events(&mut bob_events);
    wait_for_media_event(
        bob,
        &mut bob_events,
        "bob receives Alice RemoteAudioLevel < 0.01 after mute",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level < 0.01),
    )
    .await;

    // Measure end-to-end audio latency (Alice -> LiveKit -> Bob) across 3 silence->audio probes.
    let samples_ms =
        measure_audio_latency_ms(alice, bob, &mut bob_events, alice_id, 3, 0.05, true).await;

    let (min_ms, median_ms, max_ms) = latency_stats(&samples_ms);
    println!(
        "e2e_rtc audio latency (Alice -> LiveKit -> Bob, n=3): min={min_ms}ms median={median_ms}ms max={max_ms}ms (samples={samples_ms:?})"
    );
    assert!(
        median_ms < 1500,
        "e2e_rtc audio latency median too high: {median_ms}ms (samples={samples_ms:?})"
    );
    assert!(
        max_ms < 2500,
        "e2e_rtc audio latency max too high: {max_ms}ms (samples={samples_ms:?})"
    );

    call_id
}

async fn phase_leave_and_verify_cleanup(
    server: &E2eRtcServer,
    alice: &mut RtcTestClient,
    bob: &mut RtcTestClient,
    call_id: Uuid,
) {
    alice.send(CoreCommand::LeaveCall);
    bob.send(CoreCommand::LeaveCall);

    alice
        .wait_for("alice left call", |s| s.active_call.is_none())
        .await;
    bob.wait_for("bob left call", |s| s.active_call.is_none())
        .await;

    let worker_deadline = Instant::now() + STEP_TIMEOUT;
    while alice.media.is_worker_running() || bob.media.is_worker_running() {
        assert!(
            Instant::now() < worker_deadline,
            "media workers still running after LeaveCall: alice={}, bob={}",
            alice.media.is_worker_running(),
            bob.media.is_worker_running()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let room_name = room_name_for_call(call_id);
    let room_deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        match server.livekit.list_participants(&room_name).await {
            Ok(participants) if participants.is_empty() => break,
            Ok(participants) => {
                assert!(
                    Instant::now() < room_deadline,
                    "LiveKit room '{room_name}' still has participants after LeaveCall: {participants:?}"
                );
            }
            Err(err) => {
                assert!(
                    Instant::now() < room_deadline,
                    "LiveKit list_participants failed for '{room_name}': {err}"
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

// ---------------------------------------------------------------------------
// Full-stack E2E RTC test
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL and livekit-server (run via make test-e2e-rtc)"]
async fn e2e_rtc_video_call_and_cleanup(pool: PgPool) {
    let worker_bin = resolve_media_worker_binary();
    let livekit_harness = LiveKitHarness::start().await;
    let server = E2eRtcServer::start(pool, &livekit_harness).await;

    let mut alice = RtcTestClient::spawn("alice-rtc-e2e", worker_bin.clone());
    let mut bob = RtcTestClient::spawn("bob-rtc-e2e", worker_bin);

    let (alice_id, bob_id, dm_id) =
        phase_auth_dm_and_attachment(&server, &mut alice, &mut bob).await;
    let call_id =
        phase_video_call_audio_and_mute(&mut alice, &mut bob, alice_id, bob_id, dm_id).await;
    phase_leave_and_verify_cleanup(&server, &mut alice, &mut bob, call_id).await;
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires tc netem in unshare -Urn, DATABASE_URL (unix socket), and livekit-server (run via make test-e2e-rtc-degraded)"]
async fn e2e_rtc_degraded_network_and_recovery(pool: PgPool) {
    let mut netem = NetemController::new_probed();

    let worker_bin = resolve_media_worker_binary();
    let livekit_harness = LiveKitHarness::start().await;
    let server = E2eRtcServer::start(pool, &livekit_harness).await;

    let mut alice = RtcTestClient::spawn("alice-rtc-degraded", worker_bin.clone());
    let mut bob = RtcTestClient::spawn("bob-rtc-degraded", worker_bin);

    // Stage 1 (clean network — baseline).
    let (alice_id, bob_id, dm_id) = phase_auth_and_dm(&server, &mut alice, &mut bob).await;
    let mut alice_events = alice.media.subscribe_events();
    let mut bob_events = bob.media.subscribe_events();
    let call_id = start_and_connect_video_call(
        &mut alice,
        &mut bob,
        &mut alice_events,
        &mut bob_events,
        alice_id,
        dm_id,
    )
    .await;

    let _ = wait_for_bidirectional_video(
        (&alice, alice_id, 0),
        (&bob, bob_id, 0),
        2,
        MEDIA_TIMEOUT,
        "baseline",
    )
    .await;

    wait_for_media_event(
        &alice,
        &mut alice_events,
        "baseline: alice receives Bob RemoteAudioLevel > 0.05",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == bob_id && *level > 0.05),
    )
    .await;
    wait_for_media_event(
        &bob,
        &mut bob_events,
        "baseline: bob receives Alice RemoteAudioLevel > 0.05",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level > 0.05),
    )
    .await;

    let baseline_samples =
        measure_audio_latency_ms(&mut alice, &bob, &mut bob_events, alice_id, 2, 0.05, false).await;
    let (base_min, base_median, base_max) = latency_stats(&baseline_samples);
    println!(
        "e2e_rtc baseline audio latency (clean network, n=2): min={base_min}ms median={base_median}ms max={base_max}ms (samples={baseline_samples:?})"
    );

    // Stage 2 (degraded network + bandwidth throttle).
    netem.apply(&["delay", "60ms", "25ms", "loss", "8%", "rate", "768kbit"]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drain_media_events(&mut alice_events);
    drain_media_events(&mut bob_events);

    let alice_ver_degraded_start = latest_remote_video_version(&alice, bob_id);
    let bob_ver_degraded_start = latest_remote_video_version(&bob, alice_id);

    wait_for_media_event(
        &alice,
        &mut alice_events,
        "degraded: alice receives Bob RemoteAudioLevel > 0.03",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == bob_id && *level > 0.03),
    )
    .await;
    wait_for_media_event(
        &bob,
        &mut bob_events,
        "degraded: bob receives Alice RemoteAudioLevel > 0.03",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level > 0.03),
    )
    .await;

    let (alice_ver_degraded, bob_ver_degraded) = wait_for_bidirectional_video(
        (&alice, alice_id, alice_ver_degraded_start),
        (&bob, bob_id, bob_ver_degraded_start),
        2,
        MEDIA_TIMEOUT,
        "degraded",
    )
    .await;

    let degraded_samples =
        measure_audio_latency_ms(&mut alice, &bob, &mut bob_events, alice_id, 2, 0.03, false).await;
    let (deg_min, deg_median, deg_max) = latency_stats(&degraded_samples);
    println!(
        "e2e_rtc degraded audio latency (delay=60ms±25ms loss=8% rate=768kbit): min={deg_min}ms median={deg_median}ms max={deg_max}ms (samples={degraded_samples:?})"
    );
    assert!(
        deg_median < 2500,
        "e2e_rtc degraded audio latency median too high: {deg_median}ms (samples={degraded_samples:?})"
    );

    // Stage 3 (100% packet loss blackout -> recovery).
    let alice_ver_pre_blackout =
        alice_ver_degraded.max(latest_remote_video_version(&alice, bob_id));
    let bob_ver_pre_blackout = bob_ver_degraded.max(latest_remote_video_version(&bob, alice_id));

    netem.apply(&["loss", "100%"]);
    tokio::time::sleep(Duration::from_secs(3)).await;
    drain_media_events(&mut bob_events);
    wait_for_media_event(
        &bob,
        &mut bob_events,
        "blackout: bob receives Alice silence (RemoteAudioLevel < 0.01) under 100% loss",
        MEDIA_TIMEOUT,
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level < 0.01),
    )
    .await;

    netem.clear();
    let recovery_t0 = Instant::now();
    let recovery_deadline = recovery_t0 + MEDIA_TIMEOUT;
    drain_media_events(&mut alice_events);
    drain_media_events(&mut bob_events);

    // After >10s of continuous pure 440 Hz tone, WebRTC APM noise suppression attenuates the
    // stationary sine wave to ~0.04 RMS (still well above silence < 0.01).
    wait_for_media_event(
        &alice,
        &mut alice_events,
        "recovery: alice receives Bob RemoteAudioLevel > 0.025",
        recovery_deadline.saturating_duration_since(Instant::now()),
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == bob_id && *level > 0.025),
    )
    .await;
    wait_for_media_event(
        &bob,
        &mut bob_events,
        "recovery: bob receives Alice RemoteAudioLevel > 0.025",
        recovery_deadline.saturating_duration_since(Instant::now()),
        |ev| matches!(ev, MediaEvent::RemoteAudioLevel { user_id, level } if *user_id == alice_id && *level > 0.025),
    )
    .await;

    let _ = wait_for_bidirectional_video(
        (&alice, alice_id, alice_ver_pre_blackout),
        (&bob, bob_id, bob_ver_pre_blackout),
        1,
        recovery_deadline.saturating_duration_since(Instant::now()),
        "blackout recovery",
    )
    .await;
    println!(
        "e2e_rtc blackout recovery: {}ms",
        recovery_t0.elapsed().as_millis()
    );

    // Stage 4 (clean shutdown).
    phase_leave_and_verify_cleanup(&server, &mut alice, &mut bob, call_id).await;
}
