//! WebSocket synchronization client with exponential backoff, jitter, and per-chat resync.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use rudis_proto::{
    CallSummaryDto, ChatDto, ChatSyncSummary, ClientWsFrame, MessagesPageResponse, MessagesQuery,
    ServerWsFrame, WS_CAP_CALL_TELEMETRY, WS_CAP_USER_UPDATED,
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

use crate::http_client::{HttpClient, HttpError};
use crate::ui_contract::WsConnectionState;

const DEFAULT_BASE_BACKOFF_MS: u64 = 500;
const DEFAULT_MAX_BACKOFF_MS: u64 = 15_000;
const DEFAULT_JITTER_RATIO: f64 = 0.20;
const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(5);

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
}

/// Handle to send outgoing WS frames (`Typing`, `Ping`, `CallPeerTelemetry`) and stop [`WsSyncClient`].
#[derive(Clone, Debug)]
pub struct WsSyncHandle {
    outbound_tx: mpsc::UnboundedSender<ClientWsFrame>,
    stop_tx: watch::Sender<bool>,
    abort_handle: Arc<tokio::task::AbortHandle>,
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
}

enum SessionEnd {
    Reconnect,
    Stop,
}

struct SessionLoopState {
    cursors: BTreeMap<Uuid, i64>,
    attempt: u32,
    pending_outbound: Option<ClientWsFrame>,
}

impl WsSyncClient {
    /// Creates a new [`WsSyncClient`] with default Stage 1 backoff (`0.5s..=15s`, ±20% jitter).
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self {
            http,
            backoff: BackoffPolicy::default(),
            hello_timeout: DEFAULT_HELLO_TIMEOUT,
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

        let client = self.clone();
        let join_handle = tokio::spawn(async move {
            client
                .run_loop(initial_cursors, event_tx, outbound_rx, stop_rx)
                .await;
        });

        (
            WsSyncHandle {
                outbound_tx,
                stop_tx,
                abort_handle: Arc::new(join_handle.abort_handle()),
            },
            event_rx,
        )
    }

    async fn run_loop(
        self,
        cursors: BTreeMap<Uuid, i64>,
        event_tx: mpsc::UnboundedSender<WsSyncEvent>,
        mut outbound_rx: mpsc::UnboundedReceiver<ClientWsFrame>,
        mut stop_rx: watch::Receiver<bool>,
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
                .run_single_session(&mut loop_state, &event_tx, &mut outbound_rx, &mut stop_rx)
                .await
            {
                SessionEnd::Stop => {
                    let _ =
                        event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Disconnected));
                    return;
                }
                SessionEnd::Reconnect => {
                    let delay = self.backoff.next_delay(loop_state.attempt);
                    loop_state.attempt = loop_state.attempt.saturating_add(1);
                    let _ =
                        event_tx.send(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting));
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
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

        let (mut ws_stream, _resp) = match tokio_tungstenite::connect_async(ws_url.as_str()).await {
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
            ],
        };
        let hello_json = match serde_json::to_string(&hello) {
            Ok(json) => json,
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ProtocolError(err.to_string()));
                return SessionEnd::Stop;
            }
        };
        if let Err(err) = ws_stream.send(WsMessage::Text(hello_json.into())).await {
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

        loop_state.attempt = 0;
        self.handle_hello_ack(&mut loop_state.cursors, hello_ack, event_tx)
            .await;

        if *stop_rx.borrow() {
            let _ = ws_stream.close(None).await;
            return SessionEnd::Stop;
        }

        if let Some(frame) = loop_state.pending_outbound.take()
            && let Ok(text) = serde_json::to_string(&frame)
            && ws_stream.send(WsMessage::Text(text.into())).await.is_err()
        {
            loop_state.pending_outbound = Some(frame);
            return SessionEnd::Reconnect;
        }

        loop {
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        let _ = ws_stream.close(None).await;
                        return SessionEnd::Stop;
                    }
                }
                maybe_msg = ws_stream.next() => {
                    match maybe_msg {
                        Some(Ok(WsMessage::Text(text))) => {
                            match serde_json::from_str::<ServerWsFrame>(&text) {
                                Ok(frame) => {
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
                                    if is_revoked {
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
                        Some(Ok(WsMessage::Ping(payload))) => {
                            if ws_stream.send(WsMessage::Pong(payload)).await.is_err() {
                                return SessionEnd::Reconnect;
                            }
                        }
                        Some(Ok(WsMessage::Pong(_) | WsMessage::Frame(_))) => {}
                        Some(Ok(WsMessage::Binary(_))) => {
                            let _ = event_tx.send(WsSyncEvent::ProtocolError(
                                "unexpected binary ws frame".to_string(),
                            ));
                            return SessionEnd::Reconnect;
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
                maybe_out = outbound_rx.recv() => {
                    if let Some(frame) = maybe_out
                        && let Ok(text) = serde_json::to_string(&frame)
                        && ws_stream.send(WsMessage::Text(text.into())).await.is_err()
                    {
                        loop_state.pending_outbound = Some(frame);
                        return SessionEnd::Reconnect;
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
    ) -> Result<(Vec<ChatSyncSummary>, Vec<Uuid>, Vec<CallSummaryDto>), SessionEnd>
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
                                    ..
                                } => return Ok((chats, online_user_ids, active_calls)),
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

    async fn handle_hello_ack(
        &self,
        cursors: &mut BTreeMap<Uuid, i64>,
        ack: (Vec<ChatSyncSummary>, Vec<Uuid>, Vec<CallSummaryDto>),
        event_tx: &mpsc::UnboundedSender<WsSyncEvent>,
    ) {
        let (chats, online_user_ids, active_calls) = ack;
        let plan = compute_hello_sync_plan(cursors, &chats);

        for removed in &plan.removed_chat_ids {
            cursors.remove(removed);
        }
        let target_seqs: BTreeMap<Uuid, i64> = chats
            .iter()
            .map(|summary| (summary.chat_id, summary.last_event_seq))
            .collect();

        let _ = event_tx.send(WsSyncEvent::HelloAck {
            chats,
            online_user_ids,
            active_calls,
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

        match self.http.list_chats().await {
            Ok(reloaded) => {
                let _ = event_tx.send(WsSyncEvent::ChatsReloaded(reloaded));
            }
            Err(err) => {
                let _ = event_tx.send(WsSyncEvent::ResyncError(format!(
                    "GET /chats failed during resync: {err}"
                )));
            }
        }

        for chat_id in plan.resync_chat_ids {
            match self
                .http
                .get_messages(chat_id, &MessagesQuery::default())
                .await
            {
                Ok(page) => {
                    let synced_event_seq = target_seqs.get(&chat_id).copied().unwrap_or(0);
                    cursors.insert(chat_id, synced_event_seq);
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
    }
}

fn is_fatal_auth_error(err: &HttpError) -> bool {
    err.is_unauthorized()
        || err.is_session_revoked()
        || matches!(err.api_code(), Some(rudis_proto::ErrorCode::UserDisabled))
}
