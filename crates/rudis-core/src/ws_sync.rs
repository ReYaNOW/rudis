//! WebSocket synchronization client with exponential backoff, jitter, `ws_zstd_v1`,
//! TCP keepalive, client Ping/Pong liveness, and non-blocking per-chat resync.

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use rudis_proto::{
    CallSummaryDto, ChatDto, ChatSyncSummary, ClientWsFrame, MessagesPageResponse, MessagesQuery,
    ServerWsFrame, WS_CAP_CALL_TELEMETRY, WS_CAP_USER_UPDATED, WS_CAP_ZSTD_V1,
};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::http_client::{HttpClient, HttpError};
use crate::ui_contract::WsConnectionState;
use crate::ws_codec::{
    WS_CLIENT_MAX_FRAME_BYTES, WS_CLIENT_MAX_MESSAGE_BYTES, decode_server_binary_frames,
    encode_client_frame,
};

const DEFAULT_BASE_BACKOFF_MS: u64 = 500;
const DEFAULT_MAX_BACKOFF_MS: u64 = 15_000;
const DEFAULT_JITTER_RATIO: f64 = 0.20;
const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_PING_INTERVAL_ACTIVE: Duration = Duration::from_secs(10);
const DEFAULT_PING_INTERVAL_BACKGROUND: Duration = Duration::from_secs(30);
const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_RESYNC_LIMIT: u32 = 50;
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
))]
const TCP_KEEPALIVE_RETRIES: u32 = 3;

/// Exponential reconnect backoff with symmetric jitter (`0.5s -> 1s -> 2s -> 4s -> 8s -> max 15s`, ±20%).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackoffPolicy {
    pub base_ms: u64,
    pub max_ms: u64,
    pub jitter_ratio: f64,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            base_ms: DEFAULT_BASE_BACKOFF_MS,
            max_ms: DEFAULT_MAX_BACKOFF_MS,
            jitter_ratio: DEFAULT_JITTER_RATIO,
        }
    }
}

impl BackoffPolicy {
    /// Returns the unjittered delay in milliseconds for `attempt` (`0` = base delay).
    #[must_use]
    pub fn base_delay_ms(&self, attempt: u32) -> u64 {
        let shift = attempt.min(16);
        let factor = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        self.base_ms.saturating_mul(factor).min(self.max_ms)
    }

    /// Computes a deterministic delay using `jitter_unit` in `[-1.0, 1.0]`.
    #[must_use]
    pub fn delay_with_jitter(&self, attempt: u32, jitter_unit: f64) -> Duration {
        let base = self.base_delay_ms(attempt) as f64;
        let clamped_unit = jitter_unit.clamp(-1.0, 1.0);
        let ratio = self.jitter_ratio.clamp(0.0, 0.99);
        let scaled = (base * (1.0 + clamped_unit * ratio)).round().max(1.0);
        Duration::from_millis(scaled as u64)
    }

    /// Samples a random jittered delay for `attempt`.
    #[must_use]
    pub fn next_delay(&self, attempt: u32) -> Duration {
        let mut rng = rand::thread_rng();
        let unit: f64 = rng.gen_range(-1.0..=1.0);
        self.delay_with_jitter(attempt, unit)
    }
}

/// Result of comparing local per-chat cursors against [`ServerWsFrame::HelloAck`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloSyncPlan {
    /// Chats present locally that are no longer in `HelloAck.chats` (must be removed immediately).
    pub removed_chat_ids: Vec<Uuid>,
    /// Chats that need `GET /chats` + `GET /chats/{id}/messages` resync.
    pub resync_chat_ids: Vec<Uuid>,
}

/// Computes which local chats were removed and which require REST resync upon `HelloAck`.
#[must_use]
pub fn compute_hello_sync_plan(
    local_cursors: &BTreeMap<Uuid, i64>,
    ack_chats: &[ChatSyncSummary],
) -> HelloSyncPlan {
    let server_ids: HashSet<Uuid> = ack_chats.iter().map(|c| c.chat_id).collect();
    let mut removed_chat_ids: Vec<Uuid> = local_cursors
        .keys()
        .copied()
        .filter(|id| !server_ids.contains(id))
        .collect();
    removed_chat_ids.sort();

    let mut resync_chat_ids = Vec::new();
    for summary in ack_chats {
        let needs_resync = match local_cursors.get(&summary.chat_id) {
            None => true,
            Some(&local_seq) => summary.resync_required || local_seq > summary.last_event_seq,
        };
        if needs_resync {
            resync_chat_ids.push(summary.chat_id);
        }
    }

    HelloSyncPlan {
        removed_chat_ids,
        resync_chat_ids,
    }
}

/// Events produced by [`WsSyncClient`] for `AppState` / `CoreRuntime`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsSyncEvent {
    StateChanged(WsConnectionState),
    HelloAck {
        chats: Vec<ChatSyncSummary>,
        online_user_ids: Vec<Uuid>,
        active_calls: Vec<CallSummaryDto>,
        removed_chat_ids: Vec<Uuid>,
        resync_chat_ids: Vec<Uuid>,
    },
    ChatsReloaded(Vec<ChatDto>),
    MessagesResynced {
        chat_id: Uuid,
        synced_event_seq: i64,
        page: MessagesPageResponse,
    },
    Frame(ServerWsFrame),
    ResyncError(String),
    ProtocolError(String),
    AuthFailed(String),
    PingTimeout,
}

#[derive(Debug)]
struct SharedControls {
    ping_active: AtomicBool,
    ping_config_notify: Notify,
    resync_limit: AtomicU32,
    force_reconnect_pending: AtomicBool,
    reconnect_notify: Notify,
}

impl SharedControls {
    fn new() -> Self {
        Self {
            ping_active: AtomicBool::new(true),
            ping_config_notify: Notify::new(),
            resync_limit: AtomicU32::new(DEFAULT_RESYNC_LIMIT),
            force_reconnect_pending: AtomicBool::new(false),
            reconnect_notify: Notify::new(),
        }
    }
}

/// Handle to send outgoing WS frames (`Typing`, `Ping`, `CallPeerTelemetry`) and control [`WsSyncClient`].
#[derive(Clone, Debug)]
pub struct WsSyncHandle {
    outbound_tx: mpsc::UnboundedSender<ClientWsFrame>,
    stop_tx: watch::Sender<bool>,
    abort_handle: Arc<tokio::task::AbortHandle>,
    controls: Arc<SharedControls>,
}

impl WsSyncHandle {
    /// Queues an outgoing [`ClientWsFrame`] (`Typing`, `Ping`, or `CallPeerTelemetry`).
    pub fn send_frame(&self, frame: ClientWsFrame) -> bool {
        self.outbound_tx.send(frame).is_ok()
    }

    /// Queues a [`ClientWsFrame::CallPeerTelemetry`] frame for the active call.
    pub fn send_call_peer_telemetry(
        &self,
        call_id: Uuid,
        rtt_ms: u32,
        vad_threshold_db_tenths: Option<i16>,
        mic_gain_permille: Option<u16>,
    ) -> bool {
        self.send_frame(ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms,
            vad_threshold_db_tenths,
            mic_gain_permille,
        })
    }

    /// Notifies the WS sync loop about a network change.
    ///
    /// When `force_reconnect` is `true`, any active backoff sleep is interrupted immediately,
    /// the reconnect attempt counter is reset to `0`, and any live session reconnects immediately.
    pub fn notify_network_changed(&self, force_reconnect: bool) {
        if force_reconnect {
            self.controls
                .force_reconnect_pending
                .store(true, Ordering::SeqCst);
            self.controls.reconnect_notify.notify_one();
        }
    }

    /// Switches client ping interval between active (`10s`) and background (`30s`).
    pub fn set_ping_interval_active(&self, active: bool) {
        let prev = self.controls.ping_active.swap(active, Ordering::SeqCst);
        if prev != active {
            self.controls.ping_config_notify.notify_one();
        }
    }

    /// Sets the message page limit used by background REST resync (`50` on Normal, `20` on Survival).
    pub fn set_resync_limit(&self, limit: u32) {
        self.controls
            .resync_limit
            .store(limit.clamp(1, 200), Ordering::SeqCst);
    }

    /// Signals the WS sync loop to stop cleanly.
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// Immediately aborts the background WS sync task, cancelling any in-flight
    /// `create_ws_ticket`, `connect_async`, or `handle_hello_ack` futures.
    pub fn abort(&self) {
        let _ = self.stop_tx.send(true);
        self.abort_handle.abort();
    }
}

/// WebSocket synchronization client managing ticket auth, `Hello`/`HelloAck`, resync, and reconnects.
#[derive(Clone, Debug)]
pub struct WsSyncClient {
    http: HttpClient,
    backoff: BackoffPolicy,
    hello_timeout: Duration,
    ping_interval_active: Duration,
    ping_interval_background: Duration,
    ping_timeout: Duration,
}

enum SessionEnd {
    Reconnect,
    ForceReconnectNow,
    Stop,
}

struct SessionLoopState {
    cursors: BTreeMap<Uuid, i64>,
    attempt: u32,
    pending_outbound: Option<ClientWsFrame>,
}

struct HelloAckPayload {
    chats: Vec<ChatSyncSummary>,
    online_user_ids: Vec<Uuid>,
    active_calls: Vec<CallSummaryDto>,
    negotiated_capabilities: Vec<String>,
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl WsSyncClient {
    /// Creates a new [`WsSyncClient`] with default backoff (`0.5s..=15s`, ±20% jitter),
    /// `15s` Hello timeout, and `10s`/`30s` ping cadence with `20s` ping timeout.
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self {
            http,
            backoff: BackoffPolicy::default(),
            hello_timeout: DEFAULT_HELLO_TIMEOUT,
            ping_interval_active: DEFAULT_PING_INTERVAL_ACTIVE,
            ping_interval_background: DEFAULT_PING_INTERVAL_BACKGROUND,
            ping_timeout: DEFAULT_PING_TIMEOUT,
        }
    }

    /// Overrides the reconnect [`BackoffPolicy`] (useful in tests).
    #[must_use]
    pub fn with_backoff(mut self, backoff: BackoffPolicy) -> Self {
        self.backoff = backoff;
        self
    }

    /// Overrides the `HelloAck` handshake timeout.
    #[must_use]
    pub fn with_hello_timeout(mut self, timeout: Duration) -> Self {
        self.hello_timeout = timeout;
        self
    }

    /// Overrides client ping intervals and ping timeout (useful in tests).
    #[must_use]
    pub fn with_ping_timings(
        mut self,
        active_interval: Duration,
        background_interval: Duration,
        timeout: Duration,
    ) -> Self {
        self.ping_interval_active = active_interval;
        self.ping_interval_background = background_interval;
        self.ping_timeout = timeout;
        self
    }

    /// Returns the configured [`BackoffPolicy`].
    #[must_use]
    pub const fn backoff(&self) -> BackoffPolicy {
        self.backoff
    }

    /// Spawns the background WS synchronization loop and returns a control handle and event stream.
    #[must_use]
    pub fn spawn(
        &self,
        initial_cursors: BTreeMap<Uuid, i64>,
    ) -> (WsSyncHandle, mpsc::UnboundedReceiver<WsSyncEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let controls = Arc::new(SharedControls::new());

        let client = self.clone();
        let loop_controls = Arc::clone(&controls);
        let join_handle = tokio::spawn(async move {
            client
                .run_loop(
                    initial_cursors,
                    event_tx,
                    outbound_rx,
                    stop_rx,
                    loop_controls,
                )
                .await;
        });

        (
            WsSyncHandle {
                outbound_tx,
                stop_tx,
                abort_handle: Arc::new(join_handle.abort_handle()),
                controls,
            },
            event_rx,
        )
    }

    fn current_ping_interval(&self, controls: &SharedControls) -> Duration {
        if controls.ping_active.load(Ordering::SeqCst) {
            self.ping_interval_active
        } else {
            self.ping_interval_background
        }
    }

    async fn run_loop(
        self,
        cursors: BTreeMap<Uuid, i64>,
        event_tx: mpsc::UnboundedSender<WsSyncEvent>,
        mut outbound_rx: mpsc::UnboundedReceiver<ClientWsFrame>,
        mut stop_rx: watch::Receiver<bool>,
        controls: Arc<SharedControls>,
    ) {
        let mut loop_state = SessionLoopState {
            cursors,
            attempt: 0,
            pending_outbound: None,
        };

        loop {
            if *stop_rx.borrow() {
                let _ = event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Disconnected));
                return;
            }

            let state = if loop_state.attempt == 0 {
                WsConnectionState::Connecting
            } else {
                WsConnectionState::Reconnecting
            };
            let _ = event_tx.send(WsSyncEvent::StateChanged(state));

            match self
                .run_single_session(
                    &mut loop_state,
                    &event_tx,
                    &mut outbound_rx,
                    &mut stop_rx,
                    &controls,
                )
                .await
            {
                SessionEnd::Stop => {
                    let _ =
                        event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Disconnected));
                    return;
                }
                SessionEnd::ForceReconnectNow => {
                    loop_state.attempt = 0;
                    let _ =
                        event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting));
                }
                SessionEnd::Reconnect => {
                    if controls
                        .force_reconnect_pending
                        .swap(false, Ordering::SeqCst)
                    {
                        loop_state.attempt = 0;
                        let _ = event_tx
                            .send(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting));
                        continue;
                    }
                    let delay = self.backoff.next_delay(loop_state.attempt);
                    loop_state.attempt = loop_state.attempt.saturating_add(1);
                    let _ =
                        event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting));
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = controls.reconnect_notify.notified() => {
                            controls.force_reconnect_pending.store(false, Ordering::SeqCst);
                            loop_state.attempt = 0;
                        }
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                let _ = event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Disconnected));
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    async fn run_single_session(
        &self,
        loop_state: &mut SessionLoopState,
        event_tx: &mpsc::UnboundedSender<WsSyncEvent>,
        outbound_rx: &mut mpsc::UnboundedReceiver<ClientWsFrame>,
        stop_rx: &mut watch::Receiver<bool>,
        controls: &Arc<SharedControls>,
    ) -> SessionEnd {
        let ticket = match self.http.create_ws_ticket().await {
            Ok(resp) => resp.ticket,
            Err(err) => {
                if is_fatal_auth_error(&err) {
                    let _ = event_tx.send(WsSyncEvent::AuthFailed(err.to_string()));
                    return SessionEnd::Stop;
                }
                let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                    "ws-ticket failed: {err}"
                )));
                return SessionEnd::Reconnect;
            }
        };

        let ws_url = match self.http.ws_url() {
            Ok(url) => url,
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ProtocolError(err.to_string()));
                return SessionEnd::Stop;
            }
        };

        let tcp_stream = match connect_tcp_with_keepalive(&ws_url).await {
            Ok(stream) => stream,
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                    "ws connect failed: {err}"
                )));
                return SessionEnd::Reconnect;
            }
        };

        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(WS_CLIENT_MAX_MESSAGE_BYTES);
        ws_config.max_frame_size = Some(WS_CLIENT_MAX_FRAME_BYTES);

        let (mut ws_stream, _resp) = match tokio_tungstenite::client_async_tls_with_config(
            ws_url.as_str(),
            tcp_stream,
            Some(ws_config),
            None,
        )
        .await
        {
            Ok(conn) => conn,
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                    "ws connect failed: {err}"
                )));
                return SessionEnd::Reconnect;
            }
        };

        let hello = ClientWsFrame::Hello {
            ticket,
            cursors: loop_state.cursors.clone(),
            capabilities: vec![
                WS_CAP_USER_UPDATED.to_owned(),
                WS_CAP_CALL_TELEMETRY.to_owned(),
                WS_CAP_ZSTD_V1.to_owned(),
            ],
        };
        let hello_msg = match encode_client_frame(&hello, false) {
            Ok(msg) => msg,
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ProtocolError(err.to_string()));
                return SessionEnd::Stop;
            }
        };
        if let Err(err) = ws_stream.send(hello_msg).await {
            let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                "ws hello send failed: {err}"
            )));
            return SessionEnd::Reconnect;
        }

        let hello_ack = match self
            .await_hello_ack(&mut ws_stream, event_tx, stop_rx)
            .await
        {
            Ok(ack) => ack,
            Err(end) => return end,
        };

        let zstd_enabled = hello_ack
            .negotiated_capabilities
            .iter()
            .any(|cap| cap == WS_CAP_ZSTD_V1);

        loop_state.attempt = 0;

        let resync_cancel = CancellationToken::new();
        let _resync_guard = CancelOnDrop(resync_cancel.clone());
        let (resync_cursor_tx, mut resync_cursor_rx) = mpsc::unbounded_channel::<(Uuid, i64)>();

        self.handle_hello_ack(
            &mut loop_state.cursors,
            hello_ack,
            event_tx,
            &resync_cancel,
            resync_cursor_tx,
            controls.resync_limit.load(Ordering::SeqCst),
        );

        if *stop_rx.borrow() {
            let _ = ws_stream.close(None).await;
            return SessionEnd::Stop;
        }

        if let Some(frame) = loop_state.pending_outbound.take() {
            match encode_client_frame(&frame, zstd_enabled) {
                Ok(msg) => {
                    if ws_stream.send(msg).await.is_err() {
                        loop_state.pending_outbound = Some(frame);
                        return SessionEnd::Reconnect;
                    }
                }
                Err(err) => {
                    let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                        "ws encode error: {err}"
                    )));
                    return SessionEnd::Reconnect;
                }
            }
        }

        let mut ping_seq: u64 = 0;
        let ping_sleep = tokio::time::sleep(self.current_ping_interval(controls));
        tokio::pin!(ping_sleep);
        let mut ping_deadline: Option<Pin<Box<Sleep>>> = None;

        loop {
            if controls
                .force_reconnect_pending
                .swap(false, Ordering::SeqCst)
            {
                let _ = ws_stream.close(None).await;
                return SessionEnd::ForceReconnectNow;
            }

            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        let _ = ws_stream.close(None).await;
                        return SessionEnd::Stop;
                    }
                }
                () = controls.reconnect_notify.notified() => {
                    if controls
                        .force_reconnect_pending
                        .swap(false, Ordering::SeqCst)
                    {
                        let _ = ws_stream.close(None).await;
                        return SessionEnd::ForceReconnectNow;
                    }
                }
                Some((chat_id, synced_event_seq)) = resync_cursor_rx.recv() => {
                    let entry = loop_state.cursors.entry(chat_id).or_insert(0);
                    *entry = (*entry).max(synced_event_seq);
                }
                () = async {
                    if let Some(ref mut deadline) = ping_deadline {
                        deadline.as_mut().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let _ = event_tx.send(WsSyncEvent::PingTimeout);
                    let _ = ws_stream.close(None).await;
                    return SessionEnd::Reconnect;
                }
                maybe_msg = ws_stream.next() => {
                    match maybe_msg {
                        Some(Ok(WsMessage::Text(text))) => {
                            ping_deadline = None;
                            ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                            match serde_json::from_str::<ServerWsFrame>(&text) {
                                Ok(frame) => {
                                    if process_inbound_frame(frame, loop_state, event_tx) {
                                        let _ = ws_stream.close(None).await;
                                        return SessionEnd::Stop;
                                    }
                                }
                                Err(err) => {
                                    let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                        "malformed ws frame: {err}"
                                    )));
                                    let _ = ws_stream.close(None).await;
                                    return SessionEnd::Reconnect;
                                }
                            }
                        }
                        Some(Ok(WsMessage::Binary(payload))) => {
                            ping_deadline = None;
                            ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                            if !zstd_enabled {
                                let _ = event_tx.send(WsSyncEvent::ProtocolError(
                                    "unexpected binary ws frame".to_string(),
                                ));
                                let _ = ws_stream.close(None).await;
                                return SessionEnd::Reconnect;
                            }
                            match decode_server_binary_frames(&payload) {
                                Ok(frames) => {
                                    for frame in frames {
                                        if process_inbound_frame(frame, loop_state, event_tx) {
                                            let _ = ws_stream.close(None).await;
                                            return SessionEnd::Stop;
                                        }
                                    }
                                }
                                Err(err) => {
                                    let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                        "ws_zstd_v1 decode error: {err}"
                                    )));
                                    let _ = ws_stream.close(None).await;
                                    return SessionEnd::Reconnect;
                                }
                            }
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            ping_deadline = None;
                            ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                            if ws_stream.send(WsMessage::Pong(payload)).await.is_err() {
                                return SessionEnd::Reconnect;
                            }
                        }
                        Some(Ok(WsMessage::Pong(_) | WsMessage::Frame(_))) => {
                            ping_deadline = None;
                            ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                        }
                        Some(Ok(WsMessage::Close(_))) | None => {
                            return SessionEnd::Reconnect;
                        }
                        Some(Err(err)) => {
                            let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                "ws read error: {err}"
                            )));
                            return SessionEnd::Reconnect;
                        }
                    }
                }
                () = &mut ping_sleep => {
                    ping_seq = ping_seq.wrapping_add(1);
                    let ping_frame = ClientWsFrame::Ping { seq: ping_seq };
                    match encode_client_frame(&ping_frame, zstd_enabled) {
                        Ok(msg) => {
                            if ws_stream.send(msg).await.is_err() {
                                return SessionEnd::Reconnect;
                            }
                        }
                        Err(err) => {
                            let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                "ws ping encode error: {err}"
                            )));
                            return SessionEnd::Reconnect;
                        }
                    }
                    if ping_deadline.is_none() {
                        ping_deadline = Some(Box::pin(tokio::time::sleep(self.ping_timeout)));
                    }
                    ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                }
                () = controls.ping_config_notify.notified() => {
                    ping_sleep.as_mut().reset(Instant::now() + self.current_ping_interval(controls));
                }
                maybe_out = outbound_rx.recv() => {
                    if let Some(frame) = maybe_out {
                        match encode_client_frame(&frame, zstd_enabled) {
                            Ok(msg) => {
                                if ws_stream.send(msg).await.is_err() {
                                    loop_state.pending_outbound = Some(frame);
                                    return SessionEnd::Reconnect;
                                }
                            }
                            Err(err) => {
                                let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                    "ws encode error: {err}"
                                )));
                                return SessionEnd::Reconnect;
                            }
                        }
                    }
                }
            }
        }
    }

    async fn await_hello_ack<S>(
        &self,
        ws_stream: &mut S,
        event_tx: &mpsc::UnboundedSender<WsSyncEvent>,
        stop_rx: &mut watch::Receiver<bool>,
    ) -> Result<HelloAckPayload, SessionEnd>
    where
        S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
            + SinkExt<WsMessage>
            + Unpin,
    {
        let deadline = tokio::time::sleep(self.hello_timeout);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                () = &mut deadline => return Err(SessionEnd::Reconnect),
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        return Err(SessionEnd::Stop);
                    }
                }
                next = ws_stream.next() => {
                    match next {
                        Some(Ok(WsMessage::Text(text))) => {
                            let frame = match serde_json::from_str::<ServerWsFrame>(&text) {
                                Ok(frame) => frame,
                                Err(err) => {
                                    let _ = event_tx.send(WsSyncEvent::ProtocolError(format!(
                                        "malformed ws hello_ack frame: {err}"
                                    )));
                                    return Err(SessionEnd::Reconnect);
                                }
                            };
                            match frame {
                                ServerWsFrame::HelloAck {
                                    chats,
                                    online_user_ids,
                                    active_calls,
                                    negotiated_capabilities,
                                    ..
                                } => {
                                    return Ok(HelloAckPayload {
                                        chats,
                                        online_user_ids,
                                        active_calls,
                                        negotiated_capabilities,
                                    });
                                }
                                frame @ ServerWsFrame::SessionRevoked { .. } => {
                                    let _ = event_tx.send(WsSyncEvent::Frame(frame));
                                    return Err(SessionEnd::Stop);
                                }
                                ServerWsFrame::Error { error } => {
                                    if matches!(
                                        error.code,
                                        rudis_proto::ErrorCode::SessionRevoked
                                            | rudis_proto::ErrorCode::UserDisabled
                                    ) {
                                        let _ = event_tx.send(WsSyncEvent::AuthFailed(error.to_string()));
                                        return Err(SessionEnd::Stop);
                                    }
                                    let _ = event_tx.send(WsSyncEvent::ProtocolError(error.to_string()));
                                    return Err(SessionEnd::Reconnect);
                                }
                                _ => {
                                    let _ = event_tx.send(WsSyncEvent::ProtocolError(
                                        "unexpected ws frame while awaiting hello_ack".to_string(),
                                    ));
                                    return Err(SessionEnd::Reconnect);
                                }
                            }
                        }
                        Some(Ok(WsMessage::Binary(_))) => {
                            let _ = event_tx.send(WsSyncEvent::ProtocolError(
                                "unexpected binary frame before hello_ack".to_string(),
                            ));
                            return Err(SessionEnd::Reconnect);
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            let _ = ws_stream.send(WsMessage::Pong(payload)).await;
                        }
                        Some(Ok(WsMessage::Pong(_))) => {}
                        _ => return Err(SessionEnd::Reconnect),
                    }
                }
            }
        }
    }

    fn handle_hello_ack(
        &self,
        cursors: &mut BTreeMap<Uuid, i64>,
        ack: HelloAckPayload,
        event_tx: &mpsc::UnboundedSender<WsSyncEvent>,
        cancel_token: &CancellationToken,
        resync_cursor_tx: mpsc::UnboundedSender<(Uuid, i64)>,
        resync_limit: u32,
    ) {
        let plan = compute_hello_sync_plan(cursors, &ack.chats);

        for removed in &plan.removed_chat_ids {
            cursors.remove(removed);
        }
        let target_seqs: BTreeMap<Uuid, i64> = ack
            .chats
            .iter()
            .map(|summary| (summary.chat_id, summary.last_event_seq))
            .collect();

        let _ = event_tx.send(WsSyncEvent::HelloAck {
            chats: ack.chats,
            online_user_ids: ack.online_user_ids,
            active_calls: ack.active_calls,
            removed_chat_ids: plan.removed_chat_ids,
            resync_chat_ids: plan.resync_chat_ids.clone(),
        });
        // Emit `Connected` after `HelloAck` so `CoreWorker` always reconciles initial
        // server state (including `active_calls`) before callers observing `Connected`
        // can send commands such as `JoinCall`.
        let _ = event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Connected));

        if plan.resync_chat_ids.is_empty() {
            return;
        }

        let http = self.http.clone();
        let event_tx = event_tx.clone();
        let cancel = cancel_token.clone();
        let resync_chat_ids = plan.resync_chat_ids;

        tokio::spawn(async move {
            let list_res = tokio::select! {
                () = cancel.cancelled() => return,
                res = http.list_chats() => res,
            };
            match list_res {
                Ok(reloaded) => {
                    let _ = event_tx.send(WsSyncEvent::ChatsReloaded(reloaded));
                }
                Err(err) => {
                    let _ = event_tx.send(WsSyncEvent::ResyncError(format!(
                        "GET /chats failed during resync: {err}"
                    )));
                }
            }

            let query = MessagesQuery {
                limit: Some(resync_limit),
                ..MessagesQuery::default()
            };
            for chat_id in resync_chat_ids {
                if cancel.is_cancelled() {
                    return;
                }
                let page_res = tokio::select! {
                    () = cancel.cancelled() => return,
                    res = http.get_messages(chat_id, &query) => res,
                };
                match page_res {
                    Ok(page) => {
                        let synced_event_seq = target_seqs.get(&chat_id).copied().unwrap_or(0);
                        let _ = resync_cursor_tx.send((chat_id, synced_event_seq));
                        let _ = event_tx.send(WsSyncEvent::MessagesResynced {
                            chat_id,
                            synced_event_seq,
                            page,
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(WsSyncEvent::ResyncError(format!(
                            "GET /chats/{chat_id}/messages failed during resync: {err}"
                        )));
                    }
                }
            }
        });
    }
}

/// Processes a single inbound [`ServerWsFrame`], updating monotonic cursors and forwarding
/// the event. Returns `true` when the session must stop (`SessionRevoked`).
fn process_inbound_frame(
    frame: ServerWsFrame,
    loop_state: &mut SessionLoopState,
    event_tx: &mpsc::UnboundedSender<WsSyncEvent>,
) -> bool {
    if let Some((chat_id, seq)) = frame.persistent_event_cursor() {
        let entry = loop_state.cursors.entry(chat_id).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }
    if let ServerWsFrame::ChatCreated { ref chat } = frame {
        let entry = loop_state.cursors.entry(chat.id).or_insert(0);
        if chat.last_event_seq > *entry {
            *entry = chat.last_event_seq;
        }
    }
    let is_revoked = matches!(frame, ServerWsFrame::SessionRevoked { .. });
    let _ = event_tx.send(WsSyncEvent::Frame(frame));
    is_revoked
}

async fn connect_tcp_with_keepalive(ws_url: &url::Url) -> Result<TcpStream, String> {
    let host = ws_url
        .host_str()
        .ok_or_else(|| "websocket url missing host".to_string())?;
    let port = ws_url
        .port_or_known_default()
        .ok_or_else(|| "websocket url missing port".to_string())?;
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(|err| err.to_string())?;
    let _ = stream.set_nodelay(true);

    let keepalive = build_tcp_keepalive();
    let sock_ref = SockRef::from(&stream);
    let _ = sock_ref.set_keepalive(true);
    let _ = sock_ref.set_tcp_keepalive(&keepalive);

    Ok(stream)
}

fn build_tcp_keepalive() -> TcpKeepalive {
    let keepalive = TcpKeepalive::new().with_time(TCP_KEEPALIVE_IDLE);
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "windows",
    ))]
    let keepalive = keepalive.with_interval(TCP_KEEPALIVE_INTERVAL);
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
    ))]
    let keepalive = keepalive.with_retries(TCP_KEEPALIVE_RETRIES);
    keepalive
}

fn is_fatal_auth_error(err: &HttpError) -> bool {
    err.is_unauthorized()
        || err.is_session_revoked()
        || matches!(err.api_code(), Some(rudis_proto::ErrorCode::UserDisabled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::SessionTokens;
    use crate::ws_codec::{
        MAX_WS_DECOMPRESSED_BYTES, WS_ZSTD_PREFIX_BATCH, WS_ZSTD_PREFIX_SINGLE, compress_zstd,
    };
    use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_proto::{MessageDto, WsTicketResponse};
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    fn dummy_tokens() -> SessionTokens {
        SessionTokens {
            access_token: "access-1".to_string(),
            refresh_token: "refresh-1".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 3600,
        }
    }

    fn make_message_frame(chat_id: Uuid, seq: i64, body: &str) -> ServerWsFrame {
        ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: seq,
            message: Box::new(MessageDto {
                id: Uuid::new_v4(),
                chat_id,
                sender_id: Uuid::new_v4(),
                seq,
                body: body.to_string(),
                reply_to_id: None,
                client_msg_id: Uuid::new_v4(),
                attachments: Vec::new(),
                reactions: Vec::new(),
                created_at: Utc::now(),
                edited_at: None,
                deleted_at: None,
            }),
        }
    }

    async fn spawn_test_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn ws_client_zstd_0x01_0x02_and_zip_bomb_closes_socket() {
        let chat_id = Uuid::new_v4();
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);

        let f1 = make_message_frame(chat_id, 1, &"a".repeat(256));
        let f2 = make_message_frame(chat_id, 2, &"b".repeat(256));
        let f3 = make_message_frame(chat_id, 3, &"c".repeat(256));
        let f1_srv = f1.clone();
        let f2_srv = f2.clone();
        let f3_srv = f3.clone();

        let app = Router::new()
            .route(
                "/api/v1/ws-ticket",
                post(|| async {
                    Json(WsTicketResponse {
                        ticket: "t-zstd".to_string(),
                        expires_in_secs: 30,
                    })
                }),
            )
            .route(
                "/api/v1/ws",
                get(move |ws: WebSocketUpgrade| {
                    let conn_count_srv = Arc::clone(&conn_count_srv);
                    let f1 = f1_srv.clone();
                    let f2 = f2_srv.clone();
                    let f3 = f3_srv.clone();
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            let idx = conn_count_srv.fetch_add(1, Ordering::SeqCst);
                            let Some(Ok(AxumWsMessage::Text(hello_txt))) = socket.recv().await
                            else {
                                return;
                            };
                            let hello: ClientWsFrame = serde_json::from_str(&hello_txt).unwrap();
                            let ClientWsFrame::Hello { capabilities, .. } = hello else {
                                panic!("expected Hello");
                            };
                            assert!(capabilities.iter().any(|c| c == WS_CAP_ZSTD_V1));

                            let ack = ServerWsFrame::HelloAck {
                                chats: Vec::new(),
                                online_user_ids: Vec::new(),
                                active_calls: Vec::new(),
                                negotiated_capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&ack).unwrap().into(),
                                ))
                                .await;

                            if idx == 0 {
                                // Send 0x01 single compressed frame
                                let mut p1 = vec![WS_ZSTD_PREFIX_SINGLE];
                                p1.extend_from_slice(
                                    &compress_zstd(&serde_json::to_vec(&f1).unwrap()).unwrap(),
                                );
                                let _ = socket.send(AxumWsMessage::Binary(p1.into())).await;

                                // Send 0x02 batch compressed frame
                                let mut p2 = vec![WS_ZSTD_PREFIX_BATCH];
                                p2.extend_from_slice(
                                    &compress_zstd(&serde_json::to_vec(&vec![f2, f3]).unwrap())
                                        .unwrap(),
                                );
                                let _ = socket.send(AxumWsMessage::Binary(p2.into())).await;

                                // Send zip bomb (> 1 MiB decompressed)
                                let bomb_raw = vec![b'z'; MAX_WS_DECOMPRESSED_BYTES + 16_384];
                                let mut bomb = vec![WS_ZSTD_PREFIX_SINGLE];
                                bomb.extend_from_slice(&compress_zstd(&bomb_raw).unwrap());
                                let _ = socket.send(AxumWsMessage::Binary(bomb.into())).await;

                                // Wait until client closes the socket
                                while let Some(Ok(_)) = socket.recv().await {}
                            }
                        })
                    }
                }),
            );

        let base_url = spawn_test_server(app).await;
        let http = HttpClient::new(&base_url).unwrap();
        http.set_tokens(Some(dummy_tokens())).await;

        let client = WsSyncClient::new(http).with_backoff(BackoffPolicy {
            base_ms: 50,
            max_ms: 100,
            jitter_ratio: 0.0,
        });
        let (handle, mut rx) = client.spawn(BTreeMap::new());

        let mut received_frames = Vec::new();
        let mut saw_zip_bomb_err = false;
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                () = &mut deadline => break,
                maybe_ev = rx.recv() => {
                    match maybe_ev {
                        Some(WsSyncEvent::Frame(frame)) => received_frames.push(frame),
                        Some(WsSyncEvent::ProtocolError(msg)) if msg.contains("exceeds") => {
                            saw_zip_bomb_err = true;
                            break;
                        }
                        None => break,
                        _ => {}
                    }
                }
            }
        }

        handle.stop();
        assert_eq!(received_frames, vec![f1, f2, f3]);
        assert!(
            saw_zip_bomb_err,
            "expected ProtocolError for zip bomb decompression ceiling"
        );
    }

    #[tokio::test]
    async fn ws_client_ping_pong_20s_timeout_and_force_reconnect_interrupts_backoff() {
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);

        let app = Router::new()
            .route(
                "/api/v1/ws-ticket",
                post(|| async {
                    Json(WsTicketResponse {
                        ticket: "t-ping".to_string(),
                        expires_in_secs: 30,
                    })
                }),
            )
            .route(
                "/api/v1/ws",
                get(move |ws: WebSocketUpgrade| {
                    let conn_count_srv = Arc::clone(&conn_count_srv);
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            let idx = conn_count_srv.fetch_add(1, Ordering::SeqCst);
                            let Some(Ok(AxumWsMessage::Text(_))) = socket.recv().await else {
                                return;
                            };
                            let ack = ServerWsFrame::HelloAck {
                                chats: Vec::new(),
                                online_user_ids: Vec::new(),
                                active_calls: Vec::new(),
                                negotiated_capabilities: Vec::new(),
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&ack).unwrap().into(),
                                ))
                                .await;

                            if idx == 0 {
                                // Intentionally ignore client Ping frames to trigger PingTimeout.
                                while let Some(Ok(msg)) = socket.recv().await {
                                    if matches!(msg, AxumWsMessage::Close(_)) {
                                        break;
                                    }
                                }
                            } else {
                                // Second session: respond to Ping with Pong.
                                while let Some(Ok(AxumWsMessage::Text(txt))) = socket.recv().await {
                                    if let Ok(ClientWsFrame::Ping { seq }) =
                                        serde_json::from_str::<ClientWsFrame>(&txt)
                                    {
                                        let pong = ServerWsFrame::Pong { seq };
                                        let _ = socket
                                            .send(AxumWsMessage::Text(
                                                serde_json::to_string(&pong).unwrap().into(),
                                            ))
                                            .await;
                                    }
                                }
                            }
                        })
                    }
                }),
            );

        let base_url = spawn_test_server(app).await;
        let http = HttpClient::new(&base_url).unwrap();
        http.set_tokens(Some(dummy_tokens())).await;

        // Huge backoff (30s) so only `notify_network_changed(true)` can reconnect quickly.
        let client = WsSyncClient::new(http)
            .with_backoff(BackoffPolicy {
                base_ms: 30_000,
                max_ms: 30_000,
                jitter_ratio: 0.0,
            })
            .with_ping_timings(
                Duration::from_millis(50),
                Duration::from_millis(200),
                Duration::from_millis(120),
            );
        let (handle, mut rx) = client.spawn(BTreeMap::new());

        let mut saw_ping_timeout = false;
        let mut saw_second_connected = false;
        let mut connected_count = 0usize;
        let start = Instant::now();
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                () = &mut deadline => break,
                maybe_ev = rx.recv() => {
                    match maybe_ev {
                        Some(WsSyncEvent::PingTimeout) => {
                            saw_ping_timeout = true;
                        }
                        Some(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting)) if saw_ping_timeout => {
                            // Interrupt the 30s backoff immediately.
                            handle.notify_network_changed(true);
                        }
                        Some(WsSyncEvent::StateChanged(WsConnectionState::Connected)) => {
                            connected_count += 1;
                            if connected_count == 2 {
                                saw_second_connected = true;
                                break;
                            }
                        }
                        None => break,
                        _ => {}
                    }
                }
            }
        }

        handle.stop();
        assert!(saw_ping_timeout, "expected WsSyncEvent::PingTimeout");
        assert!(
            saw_second_connected,
            "expected force_reconnect to interrupt 30s backoff and reconnect"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "reconnect took too long: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn ws_client_hello_ack_does_not_block_ping_loop_during_slow_resync() {
        let chat_id = Uuid::new_v4();
        let pings_seen = Arc::new(AtomicUsize::new(0));
        let pings_seen_srv = Arc::clone(&pings_seen);

        let app = Router::new()
            .route(
                "/api/v1/ws-ticket",
                post(|| async {
                    Json(WsTicketResponse {
                        ticket: "t-slow-resync".to_string(),
                        expires_in_secs: 30,
                    })
                }),
            )
            .route(
                "/api/v1/chats",
                get(|| async {
                    // Simulate slow REST resync (600ms) on 12-15 KB/s link.
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    Json(Vec::<ChatDto>::new())
                }),
            )
            .route(
                "/api/v1/chats/{chat_id}/messages",
                get(|| async {
                    Json(MessagesPageResponse {
                        messages: Vec::new(),
                        has_more_before: false,
                        has_more_after: false,
                    })
                }),
            )
            .route(
                "/api/v1/ws",
                get(move |ws: WebSocketUpgrade| {
                    let pings_seen_srv = Arc::clone(&pings_seen_srv);
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            let Some(Ok(AxumWsMessage::Text(_))) = socket.recv().await else {
                                return;
                            };
                            let ack = ServerWsFrame::HelloAck {
                                chats: vec![ChatSyncSummary {
                                    chat_id,
                                    last_event_seq: 10,
                                    last_msg_seq: 10,
                                    unread_count: 0,
                                    resync_required: true,
                                }],
                                online_user_ids: Vec::new(),
                                active_calls: Vec::new(),
                                negotiated_capabilities: Vec::new(),
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&ack).unwrap().into(),
                                ))
                                .await;

                            while let Some(Ok(AxumWsMessage::Text(txt))) = socket.recv().await {
                                if let Ok(ClientWsFrame::Ping { seq }) =
                                    serde_json::from_str::<ClientWsFrame>(&txt)
                                {
                                    pings_seen_srv.fetch_add(1, Ordering::SeqCst);
                                    let pong = ServerWsFrame::Pong { seq };
                                    let _ = socket
                                        .send(AxumWsMessage::Text(
                                            serde_json::to_string(&pong).unwrap().into(),
                                        ))
                                        .await;
                                }
                            }
                        })
                    }
                }),
            );

        let base_url = spawn_test_server(app).await;
        let http = HttpClient::new(&base_url).unwrap();
        http.set_tokens(Some(dummy_tokens())).await;

        let client = WsSyncClient::new(http).with_ping_timings(
            Duration::from_millis(80),
            Duration::from_millis(200),
            Duration::from_secs(2),
        );
        let (handle, mut rx) = client.spawn(BTreeMap::new());
        handle.set_resync_limit(20);

        let mut saw_resynced = false;
        let mut saw_ping_before_resync_done = false;
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                () = &mut deadline => break,
                maybe_ev = rx.recv() => {
                    match maybe_ev {
                        Some(WsSyncEvent::MessagesResynced { chat_id: cid, synced_event_seq, .. }) => {
                            assert_eq!(cid, chat_id);
                            assert_eq!(synced_event_seq, 10);
                            if pings_seen.load(Ordering::SeqCst) >= 1 {
                                saw_ping_before_resync_done = true;
                            }
                            saw_resynced = true;
                            break;
                        }
                        None => break,
                        _ => {}
                    }
                }
            }
        }

        handle.stop();
        assert!(saw_resynced, "expected MessagesResynced to complete");
        assert!(
            saw_ping_before_resync_done,
            "ping loop must run concurrently while slow REST resync is in flight"
        );
    }
}
