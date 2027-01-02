use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Utc;
use rudis_core::{
    AppStateSnapshot, AuthPhase, BackoffPolicy, CoreCommand, CorePreparedUpdate, CoreRuntime,
    CoreRuntimeConfig, CoreStagedArtifactKind, CoreUpdateError, CoreUpdateTargetAccess,
    CountingUiWaker, InMemorySecretStore, InMemoryStorage, MediaEvent, MockMediaEngine,
    NoopNotificationSink, NotificationSink, SESSION_SECRET_KEY, SecretStore, StoredSession,
    UpdateInstaller, UpdateUiState,
};
use rudis_proto::{
    AppVersion, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallSummaryDto, ChatDto, ChatKind, ChatMemberDto,
    ChatMemberRole, ChatSyncSummary, DependencyStatus, ReadyResponse, ServerInfoDto, ServerWsFrame,
    StartCallResponse, UpdateManifestDto, UpdateTargetDto, UserDto, UserKind, WsTicketResponse,
};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Test helpers: TempDirGuard, MockUpdateInstaller, RecordingNotificationSink
// ---------------------------------------------------------------------------

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug)]
struct PreparedRecord {
    staged_path: PathBuf,
    kind: CoreStagedArtifactKind,
    version: String,
}

#[derive(Debug)]
struct MockInstallerState {
    access: CoreUpdateTargetAccess,
    staging_root: PathBuf,
    last_error: Option<String>,
    cleanup_calls: usize,
    prepare_calls: Vec<PreparedRecord>,
    prepare_fail: Option<String>,
    restart_notifications: usize,
    event_log: Vec<String>,
}

struct MockUpdateInstaller {
    state: Mutex<MockInstallerState>,
    on_prepare_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for MockUpdateInstaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockUpdateInstaller")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl MockUpdateInstaller {
    fn new(staging_root: PathBuf, access: CoreUpdateTargetAccess) -> Self {
        Self {
            state: Mutex::new(MockInstallerState {
                access,
                staging_root,
                last_error: None,
                cleanup_calls: 0,
                prepare_calls: Vec::new(),
                prepare_fail: None,
                restart_notifications: 0,
                event_log: Vec::new(),
            }),
            on_prepare_hook: None,
        }
    }

    fn with_last_error(self, err: impl Into<String>) -> Self {
        self.state.lock().unwrap().last_error = Some(err.into());
        self
    }

    fn set_access(&self, access: CoreUpdateTargetAccess) {
        self.state.lock().unwrap().access = access;
    }

    fn set_prepare_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.on_prepare_hook = Some(hook);
    }

    fn prepare_calls(&self) -> Vec<PreparedRecord> {
        self.state.lock().unwrap().prepare_calls.clone()
    }

    fn restart_notifications(&self) -> usize {
        self.state.lock().unwrap().restart_notifications
    }

    fn event_log(&self) -> Vec<String> {
        self.state.lock().unwrap().event_log.clone()
    }
}

impl UpdateInstaller for MockUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        self.state.lock().unwrap().access.clone()
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        Ok(self.state.lock().unwrap().staging_root.clone())
    }

    fn prepare_update(
        &self,
        staged_archive: &Path,
        kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        if let Some(hook) = self.on_prepare_hook.as_ref() {
            hook();
        }
        let mut guard = self.state.lock().unwrap();
        guard.event_log.push("prepare_update".to_string());
        if let Some(err) = guard.prepare_fail.clone() {
            return Err(CoreUpdateError::new(err));
        }
        guard.prepare_calls.push(PreparedRecord {
            staged_path: staged_archive.to_path_buf(),
            kind,
            version: version.to_string(),
        });
        Ok(CorePreparedUpdate(Arc::new(version.to_string())))
    }

    fn take_last_update_error(&self) -> Option<String> {
        self.state.lock().unwrap().last_error.take()
    }

    fn cleanup_stale_staging(&self) {
        self.state.lock().unwrap().cleanup_calls += 1;
    }

    fn notify_restart_ready(&self, _prepared: CorePreparedUpdate) {
        let mut guard = self.state.lock().unwrap();
        guard.restart_notifications += 1;
        guard.event_log.push("notify_restart_ready".to_string());
    }
}

#[derive(Debug, Default)]
struct RecordingNotificationSink {
    ringtone_starts: AtomicUsize,
    ringtone_stops: AtomicUsize,
}

impl RecordingNotificationSink {
    fn new() -> Self {
        Self::default()
    }

    fn ringtone_starts(&self) -> usize {
        self.ringtone_starts.load(Ordering::SeqCst)
    }

    fn ringtone_stops(&self) -> usize {
        self.ringtone_stops.load(Ordering::SeqCst)
    }
}

impl NotificationSink for RecordingNotificationSink {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}

    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {
        self.ringtone_starts.fetch_add(1, Ordering::SeqCst);
    }

    fn stop_ringtone(&self) {
        self.ringtone_stops.fetch_add(1, Ordering::SeqCst);
    }

    fn play_message_sound(&self) {}

    fn set_unread_badge(&self, _count: u32) {}
}

// ---------------------------------------------------------------------------
// Mock axum server for update + auth + ws + call scenarios
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ManifestBehavior {
    NotFound,
    Status(StatusCode),
    Json(UpdateManifestDto),
    DelayedJson {
        delay: Duration,
        manifest: UpdateManifestDto,
    },
    GatedNotFound {
        started: Arc<Notify>,
        gate: Arc<Notify>,
    },
    GatedJson {
        started: Arc<Notify>,
        gate: Arc<Notify>,
        manifest: UpdateManifestDto,
    },
    Hang,
}

#[derive(Clone)]
enum ArtifactBehavior {
    Bytes(Vec<u8>),
    Status(StatusCode),
    GatedBytes {
        first_chunk: Vec<u8>,
        rest: Vec<u8>,
        gate: Arc<Notify>,
        started: Arc<Notify>,
    },
}

struct MockUpdateServer {
    server_name: String,
    probe_delay: Duration,
    probe_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    me_hang: Mutex<Option<Arc<Notify>>>,
    manifest: Mutex<ManifestBehavior>,
    artifact: Mutex<ArtifactBehavior>,
    login_status: Mutex<Option<StatusCode>>,
    manifest_hits: AtomicUsize,
    artifact_hits: AtomicUsize,
    refresh_hits: AtomicUsize,
    login_hits: AtomicUsize,
    guest_login_hits: AtomicUsize,
    me: UserDto,
    peer: UserDto,
    dm_chat: ChatDto,
    ws_tx: Mutex<Option<mpsc::UnboundedSender<ServerWsFrame>>>,
}

impl MockUpdateServer {
    fn new(server_name: &str) -> Self {
        let now = Utc::now();
        let me = UserDto {
            id: Uuid::new_v4(),
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            last_seen_at: Some(now),
            created_at: now,
            avatar_hash: None,
        };
        let peer = UserDto {
            id: Uuid::new_v4(),
            username: Some("bob".to_string()),
            display_name: "Bob".to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            last_seen_at: Some(now),
            created_at: now,
            avatar_hash: None,
        };
        let dm_chat = ChatDto {
            id: Uuid::new_v4(),
            kind: ChatKind::Dm,
            title: None,
            members: vec![
                ChatMemberDto {
                    user_id: me.id,
                    username: me.username.clone(),
                    display_name: me.display_name.clone(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: now,
                    last_seen_at: Some(now),
                    avatar_hash: None,
                },
                ChatMemberDto {
                    user_id: peer.id,
                    username: peer.username.clone(),
                    display_name: peer.display_name.clone(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: now,
                    last_seen_at: Some(now),
                    avatar_hash: None,
                },
            ],
            last_event_seq: 0,
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message: None,
            active_call: None,
            created_at: now,
        };
        Self {
            server_name: server_name.to_string(),
            probe_delay: Duration::ZERO,
            probe_gate: Mutex::new(None),
            me_hang: Mutex::new(None),
            manifest: Mutex::new(ManifestBehavior::NotFound),
            artifact: Mutex::new(ArtifactBehavior::Status(StatusCode::NOT_FOUND)),
            login_status: Mutex::new(None),
            manifest_hits: AtomicUsize::new(0),
            artifact_hits: AtomicUsize::new(0),
            refresh_hits: AtomicUsize::new(0),
            login_hits: AtomicUsize::new(0),
            guest_login_hits: AtomicUsize::new(0),
            me,
            peer,
            dm_chat,
            ws_tx: Mutex::new(None),
        }
    }

    fn set_probe_gate(&self, started: Arc<Notify>, gate: Arc<Notify>) {
        *self.probe_gate.lock().unwrap() = Some((started, gate));
    }

    fn set_me_hang(&self, started: Arc<Notify>) {
        *self.me_hang.lock().unwrap() = Some(started);
    }

    fn set_manifest(&self, behavior: ManifestBehavior) {
        *self.manifest.lock().unwrap() = behavior;
    }

    fn set_artifact(&self, behavior: ArtifactBehavior) {
        *self.artifact.lock().unwrap() = behavior;
    }

    fn set_login_status(&self, status: Option<StatusCode>) {
        *self.login_status.lock().unwrap() = status;
    }

    fn push_ws(&self, frame: ServerWsFrame) {
        if let Some(tx) = self.ws_tx.lock().unwrap().as_ref() {
            let _ = tx.send(frame);
        }
    }
}

async fn spawn_server(state: Arc<MockUpdateServer>) -> String {
    let app = Router::new()
        .route("/api/v1/server/info", get(handle_server_info))
        .route("/readyz", get(handle_readyz))
        .route("/api/v1/updates/manifest", get(handle_manifest))
        .route("/api/v1/updates/artifacts/{name}", get(handle_artifact))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/guest", post(handle_guest_login))
        .route("/api/v1/me", get(handle_me))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .route("/api/v1/chats/{chat_id}/calls", post(handle_start_call))
        .route("/api/v1/calls/{call_id}/leave", post(handle_leave_call))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_server_info(State(s): State<Arc<MockUpdateServer>>) -> Response {
    let probe_gate = s.probe_gate.lock().unwrap().clone();
    if let Some((started, gate)) = probe_gate {
        started.notify_one();
        gate.notified().await;
    }
    if !s.probe_delay.is_zero() {
        tokio::time::sleep(s.probe_delay).await;
    }
    axum::Json(ServerInfoDto {
        server_name: s.server_name.clone(),
        require_invite_code: false,
        allow_guest_join: true,
        max_attachment_bytes: 25 * 1024 * 1024,
        proto_version: 1,
    })
    .into_response()
}

async fn handle_readyz() -> Response {
    axum::Json(ReadyResponse {
        postgres: DependencyStatus::Ok,
        livekit: DependencyStatus::Ok,
    })
    .into_response()
}

async fn handle_manifest(State(s): State<Arc<MockUpdateServer>>) -> Response {
    s.manifest_hits.fetch_add(1, Ordering::SeqCst);
    let behavior = s.manifest.lock().unwrap().clone();
    match behavior {
        ManifestBehavior::NotFound => StatusCode::NOT_FOUND.into_response(),
        ManifestBehavior::Status(code) => code.into_response(),
        ManifestBehavior::Json(m) => axum::Json(m).into_response(),
        ManifestBehavior::DelayedJson { delay, manifest } => {
            tokio::time::sleep(delay).await;
            axum::Json(manifest).into_response()
        }
        ManifestBehavior::GatedNotFound { started, gate } => {
            started.notify_one();
            gate.notified().await;
            StatusCode::NOT_FOUND.into_response()
        }
        ManifestBehavior::GatedJson {
            started,
            gate,
            manifest,
        } => {
            started.notify_one();
            gate.notified().await;
            axum::Json(manifest).into_response()
        }
        ManifestBehavior::Hang => {
            std::future::pending::<()>().await;
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
    }
}

async fn handle_artifact(
    State(s): State<Arc<MockUpdateServer>>,
    AxumPath(_name): AxumPath<String>,
) -> Response {
    s.artifact_hits.fetch_add(1, Ordering::SeqCst);
    let behavior = s.artifact.lock().unwrap().clone();
    match behavior {
        ArtifactBehavior::Status(code) => code.into_response(),
        ArtifactBehavior::Bytes(bytes) => {
            let len = bytes.len();
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&len.to_string()).unwrap(),
            );
            resp
        }
        ArtifactBehavior::GatedBytes {
            first_chunk,
            rest,
            gate,
            started,
        } => {
            let total_len = first_chunk.len() + rest.len();
            let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(first_chunk)).await;
                started.notify_one();
                gate.notified().await;
                let _ = tx.send(Ok(rest)).await;
            });
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let mut resp = Response::new(Body::from_stream(stream));
            resp.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).unwrap(),
            );
            resp
        }
    }
}

async fn handle_refresh(State(s): State<Arc<MockUpdateServer>>) -> Response {
    s.refresh_hits.fetch_add(1, Ordering::SeqCst);
    axum::Json(AuthTokensDto {
        access_token: "access-1".to_string(),
        refresh_token: "refresh-2".to_string(),
        expires_in_secs: 3600,
        session_id: Uuid::new_v4(),
    })
    .into_response()
}

async fn handle_login(State(s): State<Arc<MockUpdateServer>>) -> Response {
    s.login_hits.fetch_add(1, Ordering::SeqCst);
    if let Some(status) = *s.login_status.lock().unwrap() {
        return status.into_response();
    }
    axum::Json(AuthResponse {
        user: s.me.clone(),
        tokens: AuthTokensDto {
            access_token: "access-1".to_string(),
            refresh_token: "refresh-1".to_string(),
            expires_in_secs: 3600,
            session_id: Uuid::new_v4(),
        },
    })
    .into_response()
}

async fn handle_guest_login(State(s): State<Arc<MockUpdateServer>>) -> Response {
    s.guest_login_hits.fetch_add(1, Ordering::SeqCst);
    axum::Json(AuthResponse {
        user: s.me.clone(),
        tokens: AuthTokensDto {
            access_token: "access-guest-1".to_string(),
            refresh_token: "refresh-guest-1".to_string(),
            expires_in_secs: 3600,
            session_id: Uuid::new_v4(),
        },
    })
    .into_response()
}

async fn handle_me(State(s): State<Arc<MockUpdateServer>>) -> Response {
    let me_hang = s.me_hang.lock().unwrap().clone();
    if let Some(started) = me_hang {
        started.notify_one();
        std::future::pending::<()>().await;
    }
    axum::Json(s.me.clone()).into_response()
}

async fn handle_users() -> Response {
    axum::Json(Vec::<rudis_proto::UserSummaryDto>::new()).into_response()
}

async fn handle_chats(State(s): State<Arc<MockUpdateServer>>) -> Response {
    axum::Json(vec![s.dm_chat.clone()]).into_response()
}

async fn handle_ws_ticket() -> Response {
    axum::Json(WsTicketResponse {
        ticket: "ticket-1".to_string(),
        expires_in_secs: 60,
    })
    .into_response()
}

async fn handle_ws(State(s): State<Arc<MockUpdateServer>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| drive_ws(socket, s))
}

async fn drive_ws(mut socket: WebSocket, state: Arc<MockUpdateServer>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    *state.ws_tx.lock().unwrap() = Some(tx);

    let hello_ack = ServerWsFrame::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id: state.dm_chat.id,
            last_event_seq: 0,
            last_msg_seq: 0,
            unread_count: 0,
            resync_required: false,
        }],
        active_calls: Vec::new(),
        online_user_ids: vec![state.me.id],
        negotiated_capabilities: Vec::new(),
    };
    let text = serde_json::to_string(&hello_ack).unwrap();
    let _ = socket.send(WsMsg::Text(text.into())).await;

    while let Some(frame) = rx.recv().await {
        let text = serde_json::to_string(&frame).unwrap();
        if socket.send(WsMsg::Text(text.into())).await.is_err() {
            break;
        }
    }
}

async fn handle_start_call(
    State(s): State<Arc<MockUpdateServer>>,
    AxumPath(chat_id): AxumPath<Uuid>,
) -> Response {
    let call_id = Uuid::new_v4();
    let now = Utc::now();
    let call = CallDto {
        id: call_id,
        chat_id,
        kind: CallKind::Dm,
        status: CallStatus::Active,
        livekit_room: format!("room-{call_id}"),
        started_by: s.me.id,
        started_at: now,
        activated_at: Some(now),
        ended_at: None,
        end_reason: None,
        participants: vec![CallParticipantDto {
            user_id: s.me.id,
            state: CallParticipantState::Joined,
            muted: false,
            deafened: false,
            camera_on: false,
            joined_at: Some(now),
        }],
    };
    axum::Json(StartCallResponse {
        call,
        livekit_url: "wss://lk.local.test".to_string(),
        token: "lk-token-1".to_string(),
        expires_in_secs: 600,
    })
    .into_response()
}

async fn handle_leave_call() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn make_manifest(
    version: AppVersion,
    min_supported: Option<AppVersion>,
    target_key: &str,
    artifact_bytes: &[u8],
) -> UpdateManifestDto {
    let mut targets = BTreeMap::new();
    targets.insert(
        target_key.to_string(),
        UpdateTargetDto {
            url: "/api/v1/updates/artifacts/rudis-update.zip".to_string(),
            sha256: sha256_hex(artifact_bytes),
            size_bytes: artifact_bytes.len() as u64,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    UpdateManifestDto {
        schema_version: 1,
        version,
        min_supported_version: min_supported,
        published_at: None,
        release_notes: Some("Release notes\r\nLine 2".to_string()),
        targets,
    }
}

fn save_stored_session(secrets: &InMemorySecretStore, server_url: &str) {
    let stored = StoredSession {
        server_url: server_url.to_string(),
        user_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        refresh_token: "stored-refresh-token".to_string(),
    };
    let bytes = serde_json::to_vec(&stored).unwrap();
    secrets.save_secret(SESSION_SECRET_KEY, &bytes).unwrap();
}

async fn wait_for_condition(timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for test condition"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for(
    runtime: &CoreRuntime,
    timeout: Duration,
    predicate: impl Fn(&AppStateSnapshot) -> bool,
) -> AppStateSnapshot {
    let mut rx = runtime.subscribe_snapshots();
    {
        let current = (**rx.borrow()).clone();
        if predicate(&current) {
            return current;
        }
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for snapshot condition; last snapshot: auth={:?}, restoring={}, update={:?}, server_info={:?}, auth_error={:?}, status_banner={:?}",
            rx.borrow().auth_phase,
            rx.borrow().restoring_session,
            rx.borrow().update,
            rx.borrow().server_info,
            rx.borrow().auth_error,
            rx.borrow().status_banner,
        );
        match tokio::time::timeout(remaining, rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("snapshot channel closed: {err}"),
            Err(_) => panic!(
                "timed out waiting for snapshot change; last snapshot: auth={:?}, restoring={}, update={:?}, server_info={:?}, auth_error={:?}, status_banner={:?}",
                rx.borrow().auth_phase,
                rx.borrow().restoring_session,
                rx.borrow().update,
                rx.borrow().server_info,
                rx.borrow().auth_error,
                rx.borrow().status_banner,
            ),
        }
        let snap = (**rx.borrow()).clone();
        if predicate(&snap) {
            return snap;
        }
    }
}

fn fast_backoff() -> BackoffPolicy {
    BackoffPolicy {
        base_ms: 20,
        max_ms: 50,
        jitter_ratio: 0.0,
    }
}

// ---------------------------------------------------------------------------
// 1. stored_session_mandatory_blocks_auth_and_keeps_secret_optional_allows_login
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stored_session_mandatory_blocks_auth_and_keeps_secret_optional_allows_login() {
    let tmp = TempDirGuard::new("rudis-upd-1");
    let artifact = b"mock-zip-payload".to_vec();

    // Part A: Mandatory update blocks autologin and keeps refresh token in SecretStore.
    let server = Arc::new(MockUpdateServer::new("Stored Mandatory"));
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(1, 0, 0),
        Some(AppVersion::new(0, 5, 0)),
        "linux-x86_64",
        &artifact,
    )));
    let base_url = spawn_server(Arc::clone(&server)).await;

    let secrets = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets, &base_url);

    let installer = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::Writable,
    ));
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secrets.clone(),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: installer,
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    let snap = wait_for(&runtime, Duration::from_secs(3), |s| {
        !s.restoring_session && matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
    assert!(!snap.restoring_session);
    assert_eq!(snap.server_url, base_url);
    assert_eq!(server.refresh_hits.load(Ordering::SeqCst), 0);
    assert!(
        secrets.load_secret(SESSION_SECRET_KEY).unwrap().is_some(),
        "refresh token must remain preserved on mandatory block"
    );
    match snap.update {
        UpdateUiState::Available { info, dismissed } => {
            assert!(info.mandatory);
            assert!(!info.can_switch_server);
            assert!(!dismissed);
            assert_eq!(info.latest_version, "1.0.0");
            assert_eq!(info.release_notes.as_deref(), Some("Release notes\nLine 2"));
        }
        other => panic!("expected Available mandatory, got {other:?}"),
    }
    drop(runtime);

    // Part B: Optional update allows autologin and surfaces Available { mandatory: false }.
    let server_opt = Arc::new(MockUpdateServer::new("Stored Optional"));
    server_opt.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let opt_url = spawn_server(Arc::clone(&server_opt)).await;

    let secrets_opt = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets_opt, &opt_url);

    let runtime_opt = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secrets_opt,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    let snap_opt = wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == rudis_core::WsConnectionState::Connected
            && matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    assert_eq!(server_opt.refresh_hits.load(Ordering::SeqCst), 1);
    match snap_opt.update {
        UpdateUiState::Available { info, dismissed } => {
            assert!(!info.mandatory);
            assert!(!info.can_switch_server);
            assert!(!dismissed);
            assert_eq!(info.latest_version, "0.2.0");
        }
        other => panic!("expected Available optional, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 2. startup_check_fail_open_probes_default_server_and_shutdown_cancels_promptly
// ---------------------------------------------------------------------------

#[tokio::test]
async fn startup_check_fail_open_probes_default_server_and_shutdown_cancels_promptly() {
    let tmp = TempDirGuard::new("rudis-upd-2");

    // A: Default server pre-fills initial_state.server_url and background ProbeServerInfo runs.
    let server_default = Arc::new(MockUpdateServer::new("Default Rudis"));
    server_default.set_manifest(ManifestBehavior::NotFound);
    let url_default = spawn_server(Arc::clone(&server_default)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_default.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    assert_eq!(runtime.snapshot().server_url, url_default);
    let probed = wait_for(&runtime, Duration::from_secs(3), |s| {
        s.server_info
            .as_ref()
            .is_some_and(|i| i.server_name == "Default Rudis")
    })
    .await;
    assert_eq!(probed.update, UpdateUiState::Idle);
    drop(runtime);

    // B: Manual ProbeServerInfo cancels slow startup probe (no stale overwrite).
    let mut slow_default = MockUpdateServer::new("Slow Default");
    slow_default.probe_delay = Duration::from_millis(250);
    let slow_default = Arc::new(slow_default);
    slow_default.set_manifest(ManifestBehavior::Status(StatusCode::SERVICE_UNAVAILABLE));
    let url_slow = spawn_server(Arc::clone(&slow_default)).await;

    let fast_custom = Arc::new(MockUpdateServer::new("Fast Custom"));
    fast_custom.set_manifest(ManifestBehavior::Status(StatusCode::SERVICE_UNAVAILABLE));
    let url_fast = spawn_server(Arc::clone(&fast_custom)).await;

    let runtime_race = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_slow),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    runtime_race.send_command(CoreCommand::ProbeServerInfo {
        server_url: url_fast.clone(),
    });
    wait_for(&runtime_race, Duration::from_secs(3), |s| {
        s.server_info
            .as_ref()
            .is_some_and(|i| i.server_name == "Fast Custom")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(320)).await;
    assert_eq!(
        runtime_race
            .snapshot()
            .server_info
            .as_ref()
            .map(|i| i.server_name.as_str()),
        Some("Fast Custom"),
        "stale startup probe must not overwrite manual ProbeServerInfo"
    );

    // 503 manifest fails open and allows login.
    runtime_race.send_command(CoreCommand::Login {
        server_url: url_fast,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let authed = wait_for(&runtime_race, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == rudis_core::WsConnectionState::Connected
    })
    .await;
    assert_eq!(authed.update, UpdateUiState::Idle);
    drop(runtime_race);

    // C: Hanging manifest cancels promptly on drop(CoreRuntime).
    let hang_server = Arc::new(MockUpdateServer::new("Hang Server"));
    hang_server.set_manifest(ManifestBehavior::Hang);
    let url_hang = spawn_server(Arc::clone(&hang_server)).await;

    let secrets_hang = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets_hang, &url_hang);

    let runtime_hang = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secrets_hang,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    // Wait until worker enters the hanging manifest request before measuring drop.
    wait_for_condition(Duration::from_secs(5), || {
        hang_server.manifest_hits.load(Ordering::SeqCst) >= 1
    })
    .await;
    let started_drop = Instant::now();
    drop(runtime_hang);
    assert!(
        started_drop.elapsed() < Duration::from_secs(2),
        "drop(CoreRuntime) must cancel hanging manifest promptly, took {:?}",
        started_drop.elapsed()
    );
}

// ---------------------------------------------------------------------------
// 3. manual_login_cancels_startup_check_and_sets_can_switch_server_on_custom_server
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manual_login_cancels_startup_check_and_sets_can_switch_server_on_custom_server() {
    let tmp = TempDirGuard::new("rudis-upd-3");
    let artifact = b"payload-bytes".to_vec();

    let server_a = Arc::new(MockUpdateServer::new("Server A"));
    server_a.set_manifest(ManifestBehavior::DelayedJson {
        delay: Duration::from_millis(250),
        manifest: make_manifest(AppVersion::new(0, 2, 0), None, "linux-x86_64", &artifact),
    });
    let url_a = spawn_server(Arc::clone(&server_a)).await;

    let server_b = Arc::new(MockUpdateServer::new("Server B"));
    server_b.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let url_b = spawn_server(Arc::clone(&server_b)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_a),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    runtime.send_command(CoreCommand::Login {
        server_url: url_b.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });

    let snap = wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(&s.update, UpdateUiState::Available { info, .. } if info.latest_version == "2.0.0")
    })
    .await;
    assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
    assert_eq!(server_b.login_hits.load(Ordering::SeqCst), 0);
    match snap.update {
        UpdateUiState::Available { info, .. } => {
            assert!(info.mandatory);
            assert!(info.can_switch_server);
        }
        other => panic!("expected Available mandatory from B, got {other:?}"),
    }

    // Wait past server A's delayed manifest to ensure check_generation dropped it.
    tokio::time::sleep(Duration::from_millis(320)).await;
    match runtime.snapshot().update {
        UpdateUiState::Available { info, .. } => {
            assert_eq!(info.latest_version, "2.0.0");
            assert!(info.mandatory);
        }
        other => panic!("stale server A manifest overwrote B: {other:?}"),
    }

    // Mandatory result must NOT be cached in checked_server_url: second Login re-checks B.
    let hits_before = server_b.manifest_hits.load(Ordering::SeqCst);
    runtime.send_command(CoreCommand::Login {
        server_url: url_b,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for_condition(Duration::from_secs(5), || {
        server_b.manifest_hits.load(Ordering::SeqCst) > hits_before
    })
    .await;
    assert_eq!(server_b.login_hits.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// 4. download_verify_prepare_mutes_ringtone_stops_call_and_notifies_restart_ready
// ---------------------------------------------------------------------------

#[tokio::test]
async fn download_verify_prepare_mutes_ringtone_stops_call_and_notifies_restart_ready() {
    let tmp = TempDirGuard::new("rudis-upd-4");
    let first_chunk = vec![b'a'; 1024];
    let rest_chunk = vec![b'b'; 1024];
    let mut full_artifact = first_chunk.clone();
    full_artifact.extend_from_slice(&rest_chunk);

    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());

    let server = Arc::new(MockUpdateServer::new("Call Update Server"));
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &full_artifact,
    )));
    server.set_artifact(ArtifactBehavior::GatedBytes {
        first_chunk,
        rest: rest_chunk,
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
    });
    let base_url = spawn_server(Arc::clone(&server)).await;

    // Part A: Ringtone muted during Downloading when CallRinging arrives.
    let notif = Arc::new(RecordingNotificationSink::new());
    let media = Arc::new(MockMediaEngine::new());
    let installer = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::Writable,
    ));

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        notif.clone(),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: installer.clone(),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    runtime.send_command(CoreCommand::Login {
        server_url: base_url.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == rudis_core::WsConnectionState::Connected
            && matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("artifact download did not start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Downloading { .. })
    })
    .await;

    // Incoming CallRinging while Downloading must NOT start ringtone.
    let incoming_call = CallSummaryDto {
        id: Uuid::new_v4(),
        chat_id: server.dm_chat.id,
        kind: CallKind::Dm,
        status: CallStatus::Ringing,
        started_by: server.peer.id,
        started_at: Utc::now(),
        participants: vec![CallParticipantDto {
            user_id: server.peer.id,
            state: CallParticipantState::Joined,
            muted: false,
            deafened: false,
            camera_on: false,
            joined_at: Some(Utc::now()),
        }],
    };
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(incoming_call),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call.is_some()
    })
    .await;
    assert_eq!(
        notif.ringtone_starts(),
        0,
        "ringtone must be suppressed during Downloading"
    );
    assert!(notif.ringtone_stops() >= 1);

    // Release download gate -> prepare_update -> ReadyToRestart + notify_restart_ready.
    gate.notify_one();
    let ready = wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    assert!(ready.incoming_call.is_none());
    assert_eq!(installer.prepare_calls().len(), 1);
    wait_for_condition(Duration::from_secs(3), || {
        installer.restart_notifications() == 1
    })
    .await;
    assert_eq!(installer.restart_notifications(), 1);
    drop(runtime);

    // Part B: Active call is left + force_reset AFTER prepare_update and BEFORE notify_restart_ready.
    let server_b = Arc::new(MockUpdateServer::new("Active Call Server"));
    server_b.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &full_artifact,
    )));
    server_b.set_artifact(ArtifactBehavior::Bytes(full_artifact));
    let url_b = spawn_server(Arc::clone(&server_b)).await;

    let media_b = Arc::new(MockMediaEngine::new());
    let media_for_hook = Arc::clone(&media_b);
    let mut installer_b =
        MockUpdateInstaller::new(tmp.path().to_path_buf(), CoreUpdateTargetAccess::Writable);
    let active_during_prepare = Arc::new(Mutex::new(false));
    let active_flag = Arc::clone(&active_during_prepare);
    installer_b.set_prepare_hook(Arc::new(move || {
        *active_flag.lock().unwrap() = media_for_hook.snapshot().active_room.is_some();
    }));
    let installer_b = Arc::new(installer_b);

    let runtime_b = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media_b.clone(),
        Arc::new(RecordingNotificationSink::new()),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: installer_b.clone(),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    runtime_b.send_command(CoreCommand::Login {
        server_url: url_b,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == rudis_core::WsConnectionState::Connected
    })
    .await;

    runtime_b.send_command(CoreCommand::StartCall {
        chat_id: server_b.dm_chat.id,
        with_video: false,
    });
    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;
    media_b.emit_event(MediaEvent::Connected);
    assert!(media_b.snapshot().active_room.is_some());

    runtime_b.send_command(CoreCommand::StartUpdateDownload);
    let ready_b = wait_for(&runtime_b, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    assert!(
        *active_during_prepare.lock().unwrap(),
        "call must still be active during prepare_update"
    );
    assert!(
        ready_b.active_call.is_none(),
        "call must be stopped before ReadyToRestart"
    );
    assert!(media_b.snapshot().active_room.is_none());
    assert!(media_b.snapshot().leave_count >= 1);
    wait_for_condition(Duration::from_secs(3), || {
        installer_b.restart_notifications() == 1
    })
    .await;
    assert_eq!(
        installer_b.event_log(),
        vec![
            "prepare_update".to_string(),
            "notify_restart_ready".to_string()
        ]
    );
}

// ---------------------------------------------------------------------------
// 5. readonly_install_target_selects_windows_installer_or_manual_action
// ---------------------------------------------------------------------------

#[tokio::test]
async fn readonly_install_target_selects_windows_installer_or_manual_action() {
    let tmp = TempDirGuard::new("rudis-upd-5");
    let zip_bytes = b"portable-zip-bytes".to_vec();
    let setup_bytes = b"windows-inno-setup-exe-payload-12345".to_vec();

    // Separate mock server for installer_url so download_host changes visibly.
    let cdn_server = Arc::new(MockUpdateServer::new("CDN Server"));
    cdn_server.set_artifact(ArtifactBehavior::Bytes(setup_bytes.clone()));
    let cdn_url = spawn_server(Arc::clone(&cdn_server)).await;
    let installer_full_url = format!("{cdn_url}/api/v1/updates/artifacts/Rudis-0.2.0-setup.exe");

    let main_server = Arc::new(MockUpdateServer::new("Main Server"));
    main_server.set_artifact(ArtifactBehavior::Bytes(zip_bytes.clone()));

    let mut targets = BTreeMap::new();
    targets.insert(
        "windows-x86_64".to_string(),
        UpdateTargetDto {
            url: "/api/v1/updates/artifacts/Rudis-0.2.0-portable.zip".to_string(),
            sha256: sha256_hex(&zip_bytes),
            size_bytes: zip_bytes.len() as u64,
            installer_url: Some(installer_full_url.clone()),
            installer_sha256: Some(sha256_hex(&setup_bytes)),
            installer_size_bytes: Some(setup_bytes.len() as u64),
        },
    );
    main_server.set_manifest(ManifestBehavior::Json(UpdateManifestDto {
        schema_version: 1,
        version: AppVersion::new(0, 2, 0),
        min_supported_version: None,
        published_at: None,
        release_notes: None,
        targets,
    }));
    let main_url = spawn_server(Arc::clone(&main_server)).await;

    // Case A: ReadOnlyRequiresElevation on Windows with installer_url -> WindowsInstaller.
    let installer_a = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::ReadOnlyRequiresElevation {
            install_dir: PathBuf::from("C:\\Program Files\\Rudis"),
        },
    ));
    let runtime_a = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(main_url.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "windows-x86_64".to_string(),
            update_installer: installer_a.clone(),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_a, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime_a.send_command(CoreCommand::StartUpdateDownload);
    let ready_a = wait_for(&runtime_a, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    let calls = installer_a.prepare_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].kind, CoreStagedArtifactKind::WindowsInstaller);
    assert_eq!(calls[0].version, "0.2.0");
    assert!(calls[0].staged_path.exists());
    match ready_a.update {
        UpdateUiState::ReadyToRestart { info } => {
            assert_eq!(info.size_bytes, setup_bytes.len() as u64);
            let expected_cdn_host = cdn_url.trim_start_matches("http://");
            assert_eq!(info.download_host, expected_cdn_host);
        }
        other => panic!("expected ReadyToRestart, got {other:?}"),
    }
    drop(runtime_a);

    // Case B: ReadOnlyRequiresElevation without installer_url -> downloads zip, ManualActionRequired { Some }.
    main_server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "windows-x86_64",
        &zip_bytes,
    )));
    let installer_b = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::ReadOnlyRequiresElevation {
            install_dir: PathBuf::from("C:\\Program Files\\Rudis"),
        },
    ));
    let runtime_b = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(main_url.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "windows-x86_64".to_string(),
            update_installer: installer_b.clone(),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime_b.send_command(CoreCommand::StartUpdateDownload);
    let manual_b = wait_for(&runtime_b, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ManualActionRequired { .. })
    })
    .await;
    assert!(installer_b.prepare_calls().is_empty());
    match manual_b.update {
        UpdateUiState::ManualActionRequired { archive_path, .. } => {
            let path = archive_path.expect("expected downloaded archive path");
            assert!(Path::new(&path).exists());
        }
        other => panic!("expected ManualActionRequired, got {other:?}"),
    }
    drop(runtime_b);

    // Case C: Unsupported -> immediate ManualActionRequired { archive_path: None } without downloading.
    let hits_before = main_server.artifact_hits.load(Ordering::SeqCst);
    let installer_c = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::Unsupported {
            reason: "Move Rudis.app to Applications".to_string(),
        },
    ));
    let runtime_c = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(main_url),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "windows-x86_64".to_string(),
            update_installer: installer_c,
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_c, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime_c.send_command(CoreCommand::StartUpdateDownload);
    let manual_c = wait_for(&runtime_c, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ManualActionRequired { .. })
    })
    .await;
    assert_eq!(
        main_server.artifact_hits.load(Ordering::SeqCst),
        hits_before,
        "Unsupported target must not download artifact"
    );
    match manual_c.update {
        UpdateUiState::ManualActionRequired {
            message,
            archive_path,
            ..
        } => {
            assert_eq!(message, "Move Rudis.app to Applications");
            assert!(archive_path.is_none());
        }
        other => panic!("expected ManualActionRequired None, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 6. cancel_download_returns_to_available_and_single_flight_ignores_duplicate_start
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_download_returns_to_available_and_single_flight_ignores_duplicate_start() {
    let tmp = TempDirGuard::new("rudis-upd-6");
    let first_chunk = vec![1u8; 512];
    let rest_chunk = vec![2u8; 512];
    let mut full = first_chunk.clone();
    full.extend_from_slice(&rest_chunk);

    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());

    let server = Arc::new(MockUpdateServer::new("Cancel Server"));
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &full,
    )));
    server.set_artifact(ArtifactBehavior::GatedBytes {
        first_chunk,
        rest: rest_chunk,
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
    });
    let base_url = spawn_server(Arc::clone(&server)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(base_url),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("download did not start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Downloading { .. })
    })
    .await;

    // Duplicate StartUpdateDownload and RetryUpdate must be ignored (single-flight).
    runtime.send_command(CoreCommand::StartUpdateDownload);
    runtime.send_command(CoreCommand::RetryUpdate);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(server.artifact_hits.load(Ordering::SeqCst), 1);

    // Cancel returns cleanly to Available { dismissed: false }.
    runtime.send_command(CoreCommand::CancelUpdateDownload);
    let cancelled = wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::Available {
                dismissed: false,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        cancelled.update,
        UpdateUiState::Available {
            dismissed: false,
            ..
        }
    ));
    gate.notify_one();
}

// ---------------------------------------------------------------------------
// 7. retry_update_handles_recovery_rollback_to_idle_and_mandatory_unsupported
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_update_handles_recovery_rollback_to_idle_and_mandatory_unsupported() {
    let tmp = TempDirGuard::new("rudis-upd-7");
    let artifact = b"valid-update-archive".to_vec();

    // Case A: Failed -> RetryUpdate recovers and completes download.
    let server = Arc::new(MockUpdateServer::new("Retry Server"));
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    server.set_artifact(ArtifactBehavior::Status(StatusCode::INTERNAL_SERVER_ERROR));
    let base_url = spawn_server(Arc::clone(&server)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(base_url.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime.send_command(CoreCommand::StartUpdateDownload);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;

    server.set_artifact(ArtifactBehavior::Bytes(artifact.clone()));
    runtime.send_command(CoreCommand::RetryUpdate);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    drop(runtime);

    // Case B: Failed -> RetryUpdate sees 404 -> Idle.
    server.set_artifact(ArtifactBehavior::Status(StatusCode::INTERNAL_SERVER_ERROR));
    let runtime_b = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(base_url.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime_b.send_command(CoreCommand::StartUpdateDownload);
    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;

    server.set_manifest(ManifestBehavior::NotFound);
    runtime_b.send_command(CoreCommand::RetryUpdate);
    wait_for(&runtime_b, Duration::from_secs(3), |s| {
        s.update == UpdateUiState::Idle
    })
    .await;
    drop(runtime_b);

    // Case C: Failed -> RetryUpdate sees UpToDate -> Idle; then MandatoryUnsupported when target removed.
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let runtime_c = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(base_url.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_c, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;
    runtime_c.send_command(CoreCommand::StartUpdateDownload);
    wait_for(&runtime_c, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;

    // Switch manifest to mandatory 2.0.0 with only macos-aarch64 target -> MandatoryUnsupported.
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        None,
        "macos-aarch64",
        &artifact,
    )));
    runtime_c.send_command(CoreCommand::RetryUpdate);
    wait_for(&runtime_c, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::MandatoryUnsupported { .. })
    })
    .await;

    // Now roll back manifest to UpToDate (0.1.0) -> RetryUpdate returns to Idle.
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 1, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    runtime_c.send_command(CoreCommand::RetryUpdate);
    wait_for(&runtime_c, Duration::from_secs(3), |s| {
        s.update == UpdateUiState::Idle
    })
    .await;
}

// ---------------------------------------------------------------------------
// 8. dismiss_update_rules_and_last_update_error_surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dismiss_update_rules_and_last_update_error_surface() {
    let tmp = TempDirGuard::new("rudis-upd-8");
    let artifact = b"dismiss-test-payload".to_vec();

    // Part A: Optional dismiss from Available, Failed, and ManualActionRequired.
    let server_opt = Arc::new(MockUpdateServer::new("Optional Dismiss"));
    server_opt.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    server_opt.set_artifact(ArtifactBehavior::Status(StatusCode::INTERNAL_SERVER_ERROR));
    let url_opt = spawn_server(Arc::clone(&server_opt)).await;

    let installer_opt = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::Writable,
    ));
    let runtime_opt = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_opt),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: installer_opt.clone(),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::Available {
                dismissed: false,
                ..
            }
        )
    })
    .await;
    // Dismiss from Available
    runtime_opt.send_command(CoreCommand::DismissUpdate);
    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::Available {
                dismissed: true,
                ..
            }
        )
    })
    .await;

    // Trigger Failed -> DismissUpdate hides it back to Available { dismissed: true }
    runtime_opt.send_command(CoreCommand::StartUpdateDownload);
    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;
    runtime_opt.send_command(CoreCommand::DismissUpdate);
    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::Available {
                dismissed: true,
                ..
            }
        )
    })
    .await;

    // Trigger ManualActionRequired -> DismissUpdate hides it back to Available { dismissed: true }
    installer_opt.set_access(CoreUpdateTargetAccess::Unsupported {
        reason: "Manual update needed".to_string(),
    });
    runtime_opt.send_command(CoreCommand::StartUpdateDownload);
    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ManualActionRequired { .. })
    })
    .await;
    runtime_opt.send_command(CoreCommand::DismissUpdate);
    wait_for(&runtime_opt, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::Available {
                dismissed: true,
                ..
            }
        )
    })
    .await;
    drop(runtime_opt);

    // Part B: Mandatory with !can_switch_server ignores DismissUpdate.
    let server_mand = Arc::new(MockUpdateServer::new("Mandatory Default"));
    server_mand.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let url_mand = spawn_server(Arc::clone(&server_mand)).await;

    let runtime_mand = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_mand),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_mand, Duration::from_secs(3), |s| {
        matches!(&s.update, UpdateUiState::Available { info, .. } if info.mandatory && !info.can_switch_server)
    })
    .await;
    runtime_mand.send_command(CoreCommand::DismissUpdate);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(matches!(
        &runtime_mand.snapshot().update,
        UpdateUiState::Available {
            info,
            dismissed: false
        } if info.mandatory && !info.can_switch_server
    ));
    drop(runtime_mand);

    // Part C: Mandatory with can_switch_server (Available & MandatoryUnsupported) resets to Idle
    // and clears checked_server_url.
    let server_custom = Arc::new(MockUpdateServer::new("Custom Mandatory"));
    server_custom.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        None,
        "macos-aarch64",
        &artifact,
    )));
    let url_custom = spawn_server(Arc::clone(&server_custom)).await;

    let runtime_custom = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: None,
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    runtime_custom.send_command(CoreCommand::Login {
        server_url: url_custom.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(&runtime_custom, Duration::from_secs(3), |s| {
        matches!(
            s.update,
            UpdateUiState::MandatoryUnsupported {
                can_switch_server: true,
                ..
            }
        )
    })
    .await;
    runtime_custom.send_command(CoreCommand::DismissUpdate);
    wait_for(&runtime_custom, Duration::from_secs(3), |s| {
        s.update == UpdateUiState::Idle
    })
    .await;

    // Switch custom server to Available mandatory and login again -> re-checks and blocks.
    server_custom.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    runtime_custom.send_command(CoreCommand::Login {
        server_url: url_custom,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(&runtime_custom, Duration::from_secs(3), |s| {
        matches!(&s.update, UpdateUiState::Available { info, .. } if info.mandatory && info.can_switch_server)
    })
    .await;
    runtime_custom.send_command(CoreCommand::DismissUpdate);
    wait_for(&runtime_custom, Duration::from_secs(3), |s| {
        s.update == UpdateUiState::Idle
    })
    .await;
    drop(runtime_custom);

    // Part D: take_last_update_error surfacing & deduplication.
    // D1: No session + 404 -> appears in auth_error.
    let server_404 = Arc::new(MockUpdateServer::new("No Updates"));
    server_404.set_manifest(ManifestBehavior::NotFound);
    let url_404 = spawn_server(Arc::clone(&server_404)).await;

    let runtime_err1 = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_404.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Previous update rolled back"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    let snap_err1 = wait_for(&runtime_err1, Duration::from_secs(3), |s| {
        s.auth_error.as_deref() == Some("Previous update rolled back")
    })
    .await;
    assert_eq!(snap_err1.update, UpdateUiState::Idle);
    drop(runtime_err1);

    // D2: No session + available update -> moves into UpdateUiState::Failed and clears auth_error.
    let server_avail = Arc::new(MockUpdateServer::new("Avail Updates"));
    server_avail.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let url_avail = spawn_server(Arc::clone(&server_avail)).await;

    let runtime_err2 = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_avail),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Previous update rolled back"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    let snap_err2 = wait_for(&runtime_err2, Duration::from_secs(3), |s| {
        matches!(&s.update, UpdateUiState::Failed { message, .. } if message == "Previous update rolled back")
    })
    .await;
    assert_eq!(
        snap_err2.auth_error, None,
        "duplicate auth_error must be cleared when update moves into Failed"
    );
    drop(runtime_err2);

    // D3: Stored session + 404 -> autologin succeeds and surfaces last_update_error in status_banner.
    let secrets_err3 = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets_err3, &url_404);
    let runtime_err3 = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secrets_err3,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Previous update rolled back"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    let snap_err3 = wait_for(&runtime_err3, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == rudis_core::WsConnectionState::Connected
            && s.status_banner.as_deref() == Some("Previous update rolled back")
    })
    .await;
    assert_eq!(snap_err3.auth_error, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_last_update_error_does_not_poison_subsequent_server_checks() {
    let tmp = TempDirGuard::new("rudis-i1-last-err");
    let artifact = b"update-artifact-i1".to_vec();

    let server_404 = Arc::new(MockUpdateServer::new("No Updates"));
    server_404.set_manifest(ManifestBehavior::NotFound);
    let url_404 = spawn_server(Arc::clone(&server_404)).await;

    let server_avail = Arc::new(MockUpdateServer::new("Other Avail"));
    server_avail.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &artifact,
    )));
    let url_avail = spawn_server(Arc::clone(&server_avail)).await;

    // Case A: default_server_url = None -> last_update_error surfaces once in auth_error,
    // subsequent Login to another server with Available must show Available (not Failed).
    let runtime_none = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: None,
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Stale rollback error"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_none, Duration::from_secs(3), |s| {
        s.auth_error.as_deref() == Some("Stale rollback error")
    })
    .await;

    runtime_none.send_command(CoreCommand::Login {
        server_url: url_avail.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let snap_none = wait_for(&runtime_none, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.update != UpdateUiState::Idle
    })
    .await;
    assert!(
        matches!(&snap_none.update, UpdateUiState::Available { info, .. } if !info.mandatory),
        "expected Available (not Failed), got {:?}",
        snap_none.update
    );
    drop(runtime_none);

    // Case B: stored session + 404 -> status_banner surfaces error once; after Logout + Login
    // to another server with Available, update state must be Available (not Failed).
    let secrets_stored = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets_stored, &url_404);
    let runtime_stored = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secrets_stored,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Stale rollback error"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_stored, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.status_banner.as_deref() == Some("Stale rollback error")
    })
    .await;

    runtime_stored.send_command(CoreCommand::Logout);
    wait_for(&runtime_stored, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;

    runtime_stored.send_command(CoreCommand::Login {
        server_url: url_avail.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let snap_stored = wait_for(&runtime_stored, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.update != UpdateUiState::Idle
    })
    .await;
    assert!(
        matches!(&snap_stored.update, UpdateUiState::Available { info, .. } if !info.mandatory),
        "expected Available (not Failed) after stored-session restore, got {:?}",
        snap_stored.update
    );
    drop(runtime_stored);

    // Case C: logged-out startup with hanging default server; user logs into a different server
    // before startup check completes -> different server must see Available (not Failed).
    let server_hang = Arc::new(MockUpdateServer::new("Hanging Default"));
    server_hang.set_manifest(ManifestBehavior::Hang);
    let url_hang = spawn_server(Arc::clone(&server_hang)).await;

    let runtime_other = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_hang),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Stale rollback error"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_other, Duration::from_secs(3), |s| {
        s.auth_error.as_deref() == Some("Stale rollback error")
    })
    .await;

    runtime_other.send_command(CoreCommand::Login {
        server_url: url_avail.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let snap_other = wait_for(&runtime_other, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.update != UpdateUiState::Idle
    })
    .await;
    assert!(
        matches!(&snap_other.update, UpdateUiState::Available { info, .. } if !info.mandatory),
        "expected Available (not Failed) on different server pre-login check, got {:?}",
        snap_other.update
    );
    drop(runtime_other);

    // Case D: logged-out startup with default server returning 404 completes ->
    // subsequent Login to another server with Available must show Available (not Failed).
    let runtime_bg_404 = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_404),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(
                MockUpdateInstaller::new(
                    tmp.path().to_path_buf(),
                    CoreUpdateTargetAccess::Writable,
                )
                .with_last_error("Stale rollback error"),
            ),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(&runtime_bg_404, Duration::from_secs(3), |s| {
        s.auth_error.as_deref() == Some("Stale rollback error") && s.server_info.is_some()
    })
    .await;

    runtime_bg_404.send_command(CoreCommand::Login {
        server_url: url_avail,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let snap_bg_404 = wait_for(&runtime_bg_404, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.update != UpdateUiState::Idle
    })
    .await;
    assert!(
        matches!(&snap_bg_404.update, UpdateUiState::Available { info, .. } if !info.mandatory),
        "expected Available (not Failed) after bg 404 startup check, got {:?}",
        snap_bg_404.update
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_back_to_previously_checked_server_clears_other_server_mandatory_modal() {
    let tmp = TempDirGuard::new("rudis-i2-switch-back");
    let artifact = b"update-artifact-i2".to_vec();

    let server_a = Arc::new(MockUpdateServer::new("Server A"));
    server_a.set_manifest(ManifestBehavior::NotFound);
    let url_a = spawn_server(Arc::clone(&server_a)).await;

    let server_b = Arc::new(MockUpdateServer::new("Server B"));
    server_b.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(2, 0, 0),
        Some(AppVersion::new(1, 0, 0)),
        "linux-x86_64",
        &artifact,
    )));
    let url_b = spawn_server(Arc::clone(&server_b)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url_a.clone()),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    // Step 1: Login to server A so checked_server_url is cached to server A, then Logout.
    runtime.send_command(CoreCommand::Login {
        server_url: url_a.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;
    let hits_before = server_a.manifest_hits.load(Ordering::SeqCst);

    runtime.send_command(CoreCommand::Logout);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;

    // Step 2: Login to server B -> blocked with Mandatory update modal.
    runtime.send_command(CoreCommand::Login {
        server_url: url_b,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    wait_for(
        &runtime,
        Duration::from_secs(3),
        |s| matches!(&s.update, UpdateUiState::Available { info, .. } if info.mandatory),
    )
    .await;

    // Step 3: Without DismissUpdate, login back to server A -> must clear server B's modal
    // and re-check server A instead of hitting a stale fast-path.
    runtime.send_command(CoreCommand::Login {
        server_url: url_a,
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    let snap = wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;
    assert_eq!(
        snap.update,
        UpdateUiState::Idle,
        "server B mandatory modal must be cleared when switching back to server A"
    );
    assert!(
        server_a.manifest_hits.load(Ordering::SeqCst) > hits_before,
        "server A must be re-checked after leaving fast-path for server B"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_session_shutdown_during_get_me_persists_rotated_refresh_token() {
    let tmp = TempDirGuard::new("rudis-c1-refresh-persist");
    let server = Arc::new(MockUpdateServer::new("C1 Refresh Server"));
    server.set_manifest(ManifestBehavior::NotFound);
    let me_started = Arc::new(Notify::new());
    server.set_me_hang(Arc::clone(&me_started));
    let url = spawn_server(Arc::clone(&server)).await;

    let secrets = Arc::new(InMemorySecretStore::new());
    save_stored_session(&secrets, &url);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), me_started.notified())
        .await
        .expect("restore_stored_session should reach /api/v1/me after refresh");
    assert_eq!(server.refresh_hits.load(Ordering::SeqCst), 1);

    // Shut down while /api/v1/me is still pending.
    drop(runtime);

    let raw = secrets
        .load_secret(SESSION_SECRET_KEY)
        .unwrap()
        .expect("rotated session secret must remain stored after shutdown during /me");
    let stored: StoredSession = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        stored.refresh_token, "refresh-2",
        "rotated refresh token must be persisted before /me completes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_update_download_racing_with_download_completion_prevents_prepare_and_cleans_staging()
 {
    let tmp = TempDirGuard::new("rudis-i1-cancel-prepare-race");
    let first_chunk = b"part-one-".to_vec();
    let rest = b"part-two-race-check".to_vec();
    let mut full_artifact = first_chunk.clone();
    full_artifact.extend_from_slice(&rest);

    let dl_started = Arc::new(Notify::new());
    let dl_gate = Arc::new(Notify::new());
    let server = Arc::new(MockUpdateServer::new("I1 Update Server"));
    server.set_manifest(ManifestBehavior::Json(make_manifest(
        AppVersion::new(0, 2, 0),
        None,
        "linux-x86_64",
        &full_artifact,
    )));
    server.set_artifact(ArtifactBehavior::GatedBytes {
        first_chunk,
        rest,
        gate: Arc::clone(&dl_gate),
        started: Arc::clone(&dl_started),
    });
    let url = spawn_server(Arc::clone(&server)).await;

    let probe_started = Arc::new(Notify::new());
    let probe_gate = Arc::new(Notify::new());
    let probe_server = Arc::new(MockUpdateServer::new("I1 Probe Blocker"));
    probe_server.set_probe_gate(Arc::clone(&probe_started), Arc::clone(&probe_gate));
    let probe_url = spawn_server(Arc::clone(&probe_server)).await;

    let installer = Arc::new(MockUpdateInstaller::new(
        tmp.path().to_path_buf(),
        CoreUpdateTargetAccess::Writable,
    ));

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(url),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    wait_for(
        &runtime,
        Duration::from_secs(3),
        |s| matches!(&s.update, UpdateUiState::Available { info, .. } if !info.mandatory),
    )
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    tokio::time::timeout(Duration::from_secs(3), dl_started.notified())
        .await
        .expect("artifact download should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(
            &s.update,
            UpdateUiState::Downloading {
                downloaded_bytes,
                ..
            } if *downloaded_bytes > 0
        )
    })
    .await;

    // Hold CoreWorker busy in ProbeServerInfo so DownloadReadyToPrepare queues in bg_event_rx
    // before CoreWorker can process it.
    runtime.send_command(CoreCommand::ProbeServerInfo {
        server_url: probe_url,
    });
    tokio::time::timeout(Duration::from_secs(3), probe_started.notified())
        .await
        .expect("ProbeServerInfo should hold CoreWorker");

    // Let download_artifact finish and stage the verified file into run-*, queuing
    // DownloadVerifying + DownloadReadyToPrepare.
    dl_gate.notify_one();

    let staging_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let has_run_dir = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("run-"))
            });
        if has_run_dir {
            break;
        }
        assert!(
            Instant::now() < staging_deadline,
            "expected staged run-* directory to be created"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;

    // prepare_update must NOT have started while CoreWorker has not yet entered Installing.
    assert!(
        installer.prepare_calls().is_empty(),
        "prepare_update must not run before CoreWorker commits Installing"
    );

    // Queue CancelUpdateDownload (biased cmd_rx runs before bg_event_rx) and unblock CoreWorker.
    runtime.send_command(CoreCommand::CancelUpdateDownload);
    probe_gate.notify_one();

    wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(&s.update, UpdateUiState::Available { .. })
    })
    .await;

    // Wait for cancelled DownloadReadyToPrepare handler to remove the staged run-* directory.
    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let remaining_run_dirs = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("run-"))
            })
            .count();
        if remaining_run_dirs == 0 {
            break;
        }
        assert!(
            Instant::now() < cleanup_deadline,
            "cancelled DownloadReadyToPrepare must clean up staged run-* directory"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        installer.prepare_calls().is_empty(),
        "prepare_update must never be called after CancelUpdateDownload won the race"
    );
    assert_eq!(installer.restart_notifications(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_submit_auth_during_slow_pre_login_check_sets_authenticating_and_ignores_duplicate()
{
    let tmp = TempDirGuard::new("rudis-i6-double-submit");
    let artifact = b"update-artifact-i6".to_vec();

    let server = Arc::new(MockUpdateServer::new("I6 Auth Server"));
    let login_manifest_started = Arc::new(Notify::new());
    let login_manifest_gate = Arc::new(Notify::new());
    server.set_manifest(ManifestBehavior::GatedNotFound {
        started: Arc::clone(&login_manifest_started),
        gate: Arc::clone(&login_manifest_gate),
    });
    let url = spawn_server(Arc::clone(&server)).await;

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: None,
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    // Part A: Login sets AuthPhase::Authenticating before pre-login manifest finishes,
    // and a duplicate Login submitted during that check is ignored.
    runtime.send_command(CoreCommand::Login {
        server_url: url.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    tokio::time::timeout(Duration::from_secs(3), login_manifest_started.notified())
        .await
        .expect("pre-login manifest check should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticating
    })
    .await;

    runtime.send_command(CoreCommand::Login {
        server_url: url.clone(),
        username: "alice".to_string(),
        password: "pw".to_string(),
    });
    login_manifest_gate.notify_one();

    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.login_hits.load(Ordering::SeqCst),
        1,
        "duplicate Login must be ignored"
    );

    // Part B: Mandatory update block resets AuthPhase::Authenticating back to LoggedOut;
    // subsequent double-submitted GuestLogin only executes once.
    runtime.send_command(CoreCommand::Logout);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;

    let server_mandatory = Arc::new(MockUpdateServer::new("I6 Mandatory Server"));
    let mand_started = Arc::new(Notify::new());
    let mand_gate = Arc::new(Notify::new());
    server_mandatory.set_manifest(ManifestBehavior::GatedJson {
        started: Arc::clone(&mand_started),
        gate: Arc::clone(&mand_gate),
        manifest: make_manifest(
            AppVersion::new(2, 0, 0),
            Some(AppVersion::new(1, 0, 0)),
            "linux-x86_64",
            &artifact,
        ),
    });
    let mand_url = spawn_server(Arc::clone(&server_mandatory)).await;

    runtime.send_command(CoreCommand::GuestLogin {
        server_url: mand_url,
        display_name: "Guest".to_string(),
        invite_code: None,
    });
    tokio::time::timeout(Duration::from_secs(3), mand_started.notified())
        .await
        .expect("mandatory pre-login manifest check should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticating
    })
    .await;

    mand_gate.notify_one();
    let blocked_snap = wait_for(
        &runtime,
        Duration::from_secs(3),
        |s| matches!(&s.update, UpdateUiState::Available { info, .. } if info.mandatory),
    )
    .await;
    assert_eq!(
        blocked_snap.auth_phase,
        AuthPhase::LoggedOut,
        "mandatory block must reset auth_phase to LoggedOut"
    );
    assert_eq!(server_mandatory.guest_login_hits.load(Ordering::SeqCst), 0);

    // Now submit GuestLogin twice to a server allowing login.
    let guest_started = Arc::new(Notify::new());
    let guest_gate = Arc::new(Notify::new());
    server.set_manifest(ManifestBehavior::GatedNotFound {
        started: Arc::clone(&guest_started),
        gate: Arc::clone(&guest_gate),
    });

    runtime.send_command(CoreCommand::GuestLogin {
        server_url: url.clone(),
        display_name: "Guest".to_string(),
        invite_code: None,
    });
    tokio::time::timeout(Duration::from_secs(3), guest_started.notified())
        .await
        .expect("guest pre-login manifest check should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticating
    })
    .await;

    runtime.send_command(CoreCommand::GuestLogin {
        server_url: url,
        display_name: "Guest".to_string(),
        invite_code: None,
    });
    guest_gate.notify_one();

    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.guest_login_hits.load(Ordering::SeqCst),
        1,
        "duplicate GuestLogin must be ignored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_auth_duplicates_drained_after_mandatory_block_and_auth_error_preserving_other_cmds()
{
    let tmp = TempDirGuard::new("rudis-i6-drain-dups");
    let artifact = b"update-artifact-i6-drain".to_vec();

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: None,
            current_version: AppVersion::new(0, 1, 0),
            target_platform: "linux-x86_64".to_string(),
            update_installer: Arc::new(MockUpdateInstaller::new(
                tmp.path().to_path_buf(),
                CoreUpdateTargetAccess::Writable,
            )),
            ..CoreRuntimeConfig::default()
        },
    )
    .unwrap();

    // Part A: Slow Mandatory pre-login check with duplicate GuestLogin + trailing
    // non-auth command (StartUpdateDownload). The duplicate GuestLogin must be dropped
    // even though auth_phase returns to LoggedOut, while StartUpdateDownload is preserved.
    let server_mandatory = Arc::new(MockUpdateServer::new("I6 Mandatory Drain"));
    let mand_started = Arc::new(Notify::new());
    let mand_gate = Arc::new(Notify::new());
    server_mandatory.set_manifest(ManifestBehavior::GatedJson {
        started: Arc::clone(&mand_started),
        gate: Arc::clone(&mand_gate),
        manifest: make_manifest(
            AppVersion::new(2, 0, 0),
            Some(AppVersion::new(1, 0, 0)),
            "linux-x86_64",
            &artifact,
        ),
    });
    server_mandatory.set_artifact(ArtifactBehavior::Bytes(artifact.clone()));
    let mand_url = spawn_server(Arc::clone(&server_mandatory)).await;

    runtime.send_command(CoreCommand::GuestLogin {
        server_url: mand_url.clone(),
        display_name: "Guest".to_string(),
        invite_code: None,
    });
    tokio::time::timeout(Duration::from_secs(3), mand_started.notified())
        .await
        .expect("mandatory pre-login manifest check should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticating
    })
    .await;

    // Queue a duplicate GuestLogin and a non-auth command while the check is in flight.
    runtime.send_command(CoreCommand::GuestLogin {
        server_url: mand_url,
        display_name: "Guest".to_string(),
        invite_code: None,
    });
    runtime.send_command(CoreCommand::StartUpdateDownload);
    mand_gate.notify_one();

    let snap = wait_for(&runtime, Duration::from_secs(3), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
    assert_eq!(
        server_mandatory.manifest_hits.load(Ordering::SeqCst),
        1,
        "duplicate GuestLogin must not trigger a second manifest check"
    );
    assert_eq!(
        server_mandatory.guest_login_hits.load(Ordering::SeqCst),
        0,
        "guest login must not run when blocked by mandatory update"
    );
    assert_eq!(
        server_mandatory.artifact_hits.load(Ordering::SeqCst),
        1,
        "trailing StartUpdateDownload must not be lost when draining auth duplicates"
    );

    // Part B: Slow pre-login check followed by failed Login (401) with duplicate Login +
    // trailing ProbeServerInfo. Duplicate Login must be dropped, ProbeServerInfo preserved.
    let server_err = Arc::new(MockUpdateServer::new("I6 Login Error Drain"));
    let err_started = Arc::new(Notify::new());
    let err_gate = Arc::new(Notify::new());
    server_err.set_manifest(ManifestBehavior::GatedNotFound {
        started: Arc::clone(&err_started),
        gate: Arc::clone(&err_gate),
    });
    server_err.set_login_status(Some(StatusCode::UNAUTHORIZED));
    let err_url = spawn_server(Arc::clone(&server_err)).await;

    runtime.send_command(CoreCommand::Login {
        server_url: err_url.clone(),
        username: "alice".to_string(),
        password: "wrong".to_string(),
    });
    tokio::time::timeout(Duration::from_secs(3), err_started.notified())
        .await
        .expect("pre-login manifest check for failing login should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticating
    })
    .await;

    runtime.send_command(CoreCommand::Login {
        server_url: err_url.clone(),
        username: "alice".to_string(),
        password: "wrong".to_string(),
    });
    runtime.send_command(CoreCommand::ProbeServerInfo {
        server_url: err_url,
    });
    err_gate.notify_one();

    let snap_err = wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
            && s.server_info
                .as_ref()
                .is_some_and(|info| info.server_name == "I6 Login Error Drain")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(snap_err.auth_phase, AuthPhase::LoggedOut);
    assert_eq!(
        server_err.manifest_hits.load(Ordering::SeqCst),
        1,
        "duplicate Login must not trigger a second manifest check after auth error"
    );
    assert_eq!(
        server_err.login_hits.load(Ordering::SeqCst),
        1,
        "duplicate Login must not trigger a second login request after auth error"
    );
}
