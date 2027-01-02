//! WebSocket event hub, single-use WS ticket auth, per-chat sync, and presence refcount.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::response::IntoResponse;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use rand::RngCore;
use rand::rngs::OsRng;
use rudis_proto::ws::WS_CAP_ZSTD_V2;
use rudis_proto::{
    ApiError, CALL_TELEMETRY_MAX_RTT_MS, CallKind, CallParticipantDto, CallParticipantState,
    CallStatus, CallSummaryDto, ChatSyncSummary, ClientWsFrame, ErrorCode, MIC_GAIN_MAX_PERMILLE,
    ServerWsFrame, VAD_THRESHOLD_MAX_TENTHS, VAD_THRESHOLD_MIN_TENTHS, WS_CAP_CALL_TELEMETRY,
    WS_CAP_USER_UPDATED, WS_CAP_ZSTD_V1, WsTicketResponse,
};
use sqlx::{PgConnection, PgPool, Row};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AppError, AuthUser, UserRateScope};
use crate::config::{EventHub, sha256_bytes};
use crate::routes_chats::compute_unread_count;
use crate::ws_codec;

/// Single-use WebSocket ticket lifetime (30 seconds).
pub const WS_TICKET_TTL_SECS: u64 = 30;
/// Maximum number of active WS tickets kept in memory.
const WS_TICKET_MAX_ENTRIES: usize = 50_000;
/// Maximum number of active WS tickets kept per user.
const WS_TICKET_MAX_PER_USER: usize = 32;
/// Maximum number of persistent `chat_events` replayed inline per chat on reconnect.
pub const MAX_REPLAY_EVENTS_PER_CHAT: i64 = 500;
/// Outbound per-connection channel capacity.
const CONN_CHANNEL_CAPACITY: usize = 512;
/// Minimum interval between inbound `CallPeerTelemetry` frames per session.
const CALL_TELEMETRY_MIN_INTERVAL: Duration = Duration::from_millis(1500);
/// Maximum number of per-session call telemetry throttle entries kept in memory.
const CALL_TELEMETRY_MAX_ENTRIES: usize = 50_000;
/// Minimum interval between inbound `Typing` frames per `(user_id, chat_id)`.
const TYPING_MIN_INTERVAL: Duration = Duration::from_millis(1500);
/// Maximum number of per-`(user_id, chat_id)` typing throttle entries kept in memory.
const TYPING_THROTTLE_MAX_ENTRIES: usize = 50_000;

/// Timing configuration for [`WsHub`] (defaults match Stage 1 spec).
#[derive(Clone, Copy, Debug)]
pub struct WsHubConfig {
    pub hello_timeout: Duration,
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
    pub presence_grace: Duration,
}

impl Default for WsHubConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(15),
            ping_interval: Duration::from_secs(20),
            pong_timeout: Duration::from_secs(45),
            presence_grace: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseReason {
    SessionRevoked(Uuid),
    SlowConsumer,
}

fn signal_close(close_tx: &watch::Sender<Option<CloseReason>>, reason: CloseReason) {
    close_tx.send_if_modified(|current| match (*current, reason) {
        (Some(CloseReason::SessionRevoked(_)), _) => false,
        (Some(CloseReason::SlowConsumer), CloseReason::SlowConsumer) => false,
        _ => {
            *current = Some(reason);
            true
        }
    });
}

type ConnTarget = (
    mpsc::Sender<ServerWsFrame>,
    watch::Sender<Option<CloseReason>>,
);

fn send_targets(targets: Vec<ConnTarget>, frame: ServerWsFrame) {
    for (tx, close_tx) in targets {
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(frame.clone()) {
            signal_close(&close_tx, CloseReason::SlowConsumer);
        }
    }
}

fn poll_close_reason(close_rx: &mut watch::Receiver<Option<CloseReason>>) -> Option<CloseReason> {
    *close_rx.borrow_and_update()
}

fn pending_handshake_close(
    state: &AppState,
    session_id: Uuid,
    close_rx: &mut watch::Receiver<Option<CloseReason>>,
) -> Option<CloseReason> {
    if state.sessions.is_revoked(session_id) {
        return Some(CloseReason::SessionRevoked(session_id));
    }
    poll_close_reason(close_rx)
}

#[derive(Debug)]
struct TicketEntry {
    user_id: Uuid,
    session_id: Uuid,
    expires_at: Instant,
    seq: u64,
}

#[derive(Debug)]
struct ConnEntry {
    user_id: Uuid,
    session_id: Uuid,
    supports_user_updated: bool,
    supports_call_telemetry: bool,
    tx: mpsc::Sender<ServerWsFrame>,
    close_tx: watch::Sender<Option<CloseReason>>,
    chats: HashSet<Uuid>,
    removed_during_handshake: HashSet<Uuid>,
}

#[derive(Debug, Default)]
struct PresenceEntry {
    active_conns: usize,
    online: bool,
    grace_gen: u64,
}

#[derive(Debug)]
struct ThrottleState<K> {
    entries: HashMap<K, Instant>,
    last_prune_at: Option<Instant>,
}

impl<K> Default for ThrottleState<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            last_prune_at: None,
        }
    }
}

impl<K: Copy + Eq + std::hash::Hash> ThrottleState<K> {
    fn allow(&mut self, key: K, now: Instant, min_interval: Duration, max_entries: usize) -> bool {
        if let Some(&prev) = self.entries.get(&key)
            && now.saturating_duration_since(prev) < min_interval
        {
            return false;
        }

        let max_entries = max_entries.max(1);
        let should_prune = self.entries.len() >= max_entries
            || self
                .last_prune_at
                .is_none_or(|last| now.saturating_duration_since(last) >= min_interval);
        if should_prune {
            self.entries
                .retain(|_, prev| now.saturating_duration_since(*prev) < min_interval);
            self.last_prune_at = Some(now);
        }

        if self.entries.len() >= max_entries {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, prev)| **prev)
                .map(|(k, _)| *k);
            if let Some(oldest_key) = oldest_key {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(key, now);
        true
    }
}

#[derive(Debug, Default)]
struct HubInner {
    connections: HashMap<u64, ConnEntry>,
    user_conns: HashMap<Uuid, HashSet<u64>>,
    session_conns: HashMap<Uuid, HashSet<u64>>,
    chat_conns: HashMap<Uuid, HashSet<u64>>,
    presence: HashMap<Uuid, PresenceEntry>,
}

/// Real in-memory WebSocket fan-out hub, ticket store, and presence tracker.
#[derive(Debug)]
pub struct WsHub {
    pool: PgPool,
    config: WsHubConfig,
    next_conn_id: AtomicU64,
    next_ticket_seq: AtomicU64,
    tickets: Mutex<HashMap<[u8; 32], TicketEntry>>,
    call_telemetry_throttle: Mutex<ThrottleState<Uuid>>,
    typing_throttle: Mutex<ThrottleState<(Uuid, Uuid)>>,
    inner: Mutex<HubInner>,
}

type RegisteredConn = (
    u64,
    mpsc::Receiver<ServerWsFrame>,
    watch::Receiver<Option<CloseReason>>,
    bool,
);

impl WsHub {
    /// Creates a [`WsHub`] with default spec timings (5s hello, 20s ping, 45s pong, 5s grace).
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self::with_config(pool, WsHubConfig::default())
    }

    /// Creates a [`WsHub`] with explicit timing configuration (useful in tests).
    #[must_use]
    pub fn with_config(pool: PgPool, config: WsHubConfig) -> Self {
        Self {
            pool,
            config,
            next_conn_id: AtomicU64::new(1),
            next_ticket_seq: AtomicU64::new(1),
            tickets: Mutex::new(HashMap::new()),
            call_telemetry_throttle: Mutex::new(ThrottleState::default()),
            typing_throttle: Mutex::new(ThrottleState::default()),
            inner: Mutex::new(HubInner::default()),
        }
    }

    /// Issues a single-use WS ticket valid for 30 seconds.
    pub fn issue_ticket(&self, user_id: Uuid, session_id: Uuid) -> Result<String, AppError> {
        self.issue_ticket_with_limits(
            user_id,
            session_id,
            Instant::now(),
            WS_TICKET_MAX_ENTRIES,
            WS_TICKET_MAX_PER_USER,
        )
    }

    fn issue_ticket_with_limits(
        &self,
        user_id: Uuid,
        session_id: Uuid,
        now: Instant,
        max_entries: usize,
        max_per_user: usize,
    ) -> Result<String, AppError> {
        let max_entries = max_entries.max(1);
        let max_per_user = max_per_user.clamp(1, max_entries);

        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let ticket = URL_SAFE_NO_PAD.encode(raw);
        let hash = sha256_bytes(&ticket);
        let expires_at = now + Duration::from_secs(WS_TICKET_TTL_SECS);
        let seq = self.next_ticket_seq.fetch_add(1, Ordering::Relaxed);

        let mut guard = self
            .tickets
            .lock()
            .map_err(|_| AppError::new(ErrorCode::InternalError, "ticket store unavailable"))?;

        let user_ticket_count = guard
            .values()
            .filter(|entry| entry.user_id == user_id)
            .count();

        if guard.len() >= max_entries || user_ticket_count >= max_per_user {
            guard.retain(|_, entry| entry.expires_at >= now);
        }

        loop {
            let mut user_count = 0usize;
            let mut oldest_for_user: Option<([u8; 32], Instant, u64)> = None;
            for (&key, entry) in guard.iter() {
                if entry.user_id == user_id {
                    user_count += 1;
                    let order = (entry.expires_at, entry.seq);
                    if oldest_for_user.is_none_or(|(_, exp, s)| order < (exp, s)) {
                        oldest_for_user = Some((key, entry.expires_at, entry.seq));
                    }
                }
            }
            if user_count < max_per_user {
                break;
            }
            let Some((evict_key, _, _)) = oldest_for_user else {
                break;
            };
            guard.remove(&evict_key);
        }

        while guard.len() >= max_entries {
            let evict_key = guard
                .iter()
                .filter(|(_, entry)| entry.user_id == user_id)
                .min_by_key(|(_, entry)| (entry.expires_at, entry.seq))
                .or_else(|| {
                    guard
                        .iter()
                        .min_by_key(|(_, entry)| (entry.expires_at, entry.seq))
                })
                .map(|(&key, _)| key);
            let Some(evict_key) = evict_key else {
                break;
            };
            guard.remove(&evict_key);
        }

        guard.insert(
            hash,
            TicketEntry {
                user_id,
                session_id,
                expires_at,
                seq,
            },
        );
        Ok(ticket)
    }

    /// Atomically consumes a single-use WS ticket, returning `(user_id, session_id)` if valid.
    #[must_use]
    pub fn consume_ticket(&self, raw_ticket: &str) -> Option<(Uuid, Uuid)> {
        self.consume_ticket_at(raw_ticket, Instant::now())
    }

    #[must_use]
    fn consume_ticket_at(&self, raw_ticket: &str, now: Instant) -> Option<(Uuid, Uuid)> {
        if raw_ticket.is_empty() || raw_ticket.len() > 128 {
            return None;
        }
        let hash = sha256_bytes(raw_ticket);
        let entry = {
            let mut guard = self.tickets.lock().ok()?;
            guard.remove(&hash)?
        };
        if now <= entry.expires_at {
            Some((entry.user_id, entry.session_id))
        } else {
            None
        }
    }

    /// Registers a new connection in `user_conns` and updates presence refcount.
    ///
    /// Returns `(conn_id, rx, close_rx, became_online)`.
    fn register_connection(
        &self,
        user_id: Uuid,
        session_id: Uuid,
        supports_user_updated: bool,
        supports_call_telemetry: bool,
    ) -> Option<RegisteredConn> {
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(CONN_CHANNEL_CAPACITY);
        let (close_tx, close_rx) = watch::channel(None);

        let became_online = {
            let mut guard = self.inner.lock().ok()?;
            guard.connections.insert(
                conn_id,
                ConnEntry {
                    user_id,
                    session_id,
                    supports_user_updated,
                    supports_call_telemetry,
                    tx,
                    close_tx,
                    chats: HashSet::new(),
                    removed_during_handshake: HashSet::new(),
                },
            );
            guard.user_conns.entry(user_id).or_default().insert(conn_id);
            guard
                .session_conns
                .entry(session_id)
                .or_default()
                .insert(conn_id);

            let pres = guard.presence.entry(user_id).or_default();
            pres.active_conns = pres.active_conns.saturating_add(1);
            pres.grace_gen = pres.grace_gen.wrapping_add(1);
            if !pres.online {
                pres.online = true;
                true
            } else {
                false
            }
        };

        Some((conn_id, rx, close_rx, became_online))
    }

    /// Subscribes `conn_id` to `chat_ids` unless concurrently removed during handshake.
    fn subscribe_conn_chats(&self, conn_id: u64, chat_ids: &[Uuid]) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let mut to_subscribe = Vec::new();
        if let Some(conn) = guard.connections.get_mut(&conn_id) {
            for &chat_id in chat_ids {
                if !conn.removed_during_handshake.contains(&chat_id) && conn.chats.insert(chat_id) {
                    to_subscribe.push(chat_id);
                }
            }
        }
        for chat_id in to_subscribe {
            guard.chat_conns.entry(chat_id).or_default().insert(conn_id);
        }
    }

    /// Clears handshake removal tracking once snapshot/flush finishes.
    fn finish_handshake(&self, conn_id: u64) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some(conn) = guard.connections.get_mut(&conn_id)
        {
            conn.removed_during_handshake.clear();
        }
    }

    /// Returns `true` if `conn_id` is currently subscribed as an active member of `chat_id`.
    #[must_use]
    pub fn is_conn_in_chat(&self, conn_id: u64, chat_id: Uuid) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .connections
                    .get(&conn_id)
                    .map(|c| c.chats.contains(&chat_id))
            })
            .unwrap_or(false)
    }

    /// Enforces [`CALL_TELEMETRY_MIN_INTERVAL`] per `session_id` across all WS connections
    /// belonging to that session.
    #[must_use]
    pub fn allow_call_peer_telemetry(&self, session_id: Uuid, now: Instant) -> bool {
        let Ok(mut guard) = self.call_telemetry_throttle.lock() else {
            return false;
        };
        guard.allow(
            session_id,
            now,
            CALL_TELEMETRY_MIN_INTERVAL,
            CALL_TELEMETRY_MAX_ENTRIES,
        )
    }

    /// Enforces [`TYPING_MIN_INTERVAL`] per `(user_id, chat_id)` across all WS connections
    /// belonging to that user, pruning expired entries lazily and bounding map size.
    #[must_use]
    pub fn allow_typing(&self, user_id: Uuid, chat_id: Uuid, now: Instant) -> bool {
        self.allow_typing_with_limit(user_id, chat_id, now, TYPING_THROTTLE_MAX_ENTRIES)
    }

    #[must_use]
    fn allow_typing_with_limit(
        &self,
        user_id: Uuid,
        chat_id: Uuid,
        now: Instant,
        max_entries: usize,
    ) -> bool {
        let Ok(mut guard) = self.typing_throttle.lock() else {
            return false;
        };
        guard.allow((user_id, chat_id), now, TYPING_MIN_INTERVAL, max_entries)
    }

    /// Sends an ephemeral frame best-effort only to connections belonging to `session_id`
    /// (optionally requiring `WS_CAP_CALL_TELEMETRY`). Full or closed channels are ignored
    /// without marking the client as a slow consumer.
    #[must_use]
    pub fn send_to_session_best_effort(
        &self,
        session_id: Uuid,
        require_call_telemetry_cap: bool,
        frame: ServerWsFrame,
    ) -> bool {
        let targets: Vec<mpsc::Sender<ServerWsFrame>> = {
            let Ok(guard) = self.inner.lock() else {
                return false;
            };
            let Some(conn_ids) = guard.session_conns.get(&session_id) else {
                return false;
            };
            conn_ids
                .iter()
                .filter_map(|cid| guard.connections.get(cid))
                .filter(|conn| !require_call_telemetry_cap || conn.supports_call_telemetry)
                .map(|conn| conn.tx.clone())
                .collect()
        };

        let mut delivered = false;
        for tx in targets {
            if tx.try_send(frame.clone()).is_ok() {
                delivered = true;
            }
        }
        delivered
    }

    /// Broadcasts an ephemeral frame to every connected client.
    fn broadcast_all(&self, frame: ServerWsFrame) {
        let targets: Vec<ConnTarget> = {
            let Ok(guard) = self.inner.lock() else {
                return;
            };
            guard
                .connections
                .values()
                .map(|c| (c.tx.clone(), c.close_tx.clone()))
                .collect()
        };
        send_targets(targets, frame);
    }

    /// Publishes an ephemeral frame to all currently connected online users.
    ///
    /// `ServerWsFrame::UserUpdated` is gated on the `user_updated` capability so
    /// older clients that do not recognize this variant are not disconnected.
    pub async fn publish_global(&self, frame: ServerWsFrame) {
        if matches!(frame, ServerWsFrame::UserUpdated { .. }) {
            let targets: Vec<ConnTarget> = {
                let Ok(guard) = self.inner.lock() else {
                    return;
                };
                guard
                    .connections
                    .values()
                    .filter(|c| c.supports_user_updated)
                    .map(|c| (c.tx.clone(), c.close_tx.clone()))
                    .collect()
            };
            send_targets(targets, frame);
        } else {
            self.broadcast_all(frame);
        }
    }

    /// Publishes a chat frame to all subscribers of `chat_id`, optionally skipping one user.
    fn publish_chat_frame_inner(
        &self,
        chat_id: Uuid,
        frame: ServerWsFrame,
        exclude_user_id: Option<Uuid>,
    ) {
        let targets: Vec<ConnTarget> = {
            let Ok(guard) = self.inner.lock() else {
                return;
            };
            let Some(conn_ids) = guard.chat_conns.get(&chat_id) else {
                return;
            };
            conn_ids
                .iter()
                .filter_map(|cid| guard.connections.get(cid))
                .filter(|conn| exclude_user_id != Some(conn.user_id))
                .map(|conn| (conn.tx.clone(), conn.close_tx.clone()))
                .collect()
        };
        send_targets(targets, frame);
    }

    /// Unregisters a disconnected WS connection and schedules the 5s offline grace if refcount hits 0.
    fn unregister_connection(self: &Arc<Self>, conn_id: u64) {
        let grace_schedule = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let Some(conn) = guard.connections.remove(&conn_id) else {
                return;
            };
            for chat_id in conn.chats {
                if let Some(set) = guard.chat_conns.get_mut(&chat_id) {
                    set.remove(&conn_id);
                    if set.is_empty() {
                        guard.chat_conns.remove(&chat_id);
                    }
                }
            }
            if let Some(set) = guard.user_conns.get_mut(&conn.user_id) {
                set.remove(&conn_id);
                if set.is_empty() {
                    guard.user_conns.remove(&conn.user_id);
                }
            }
            if let Some(set) = guard.session_conns.get_mut(&conn.session_id) {
                set.remove(&conn_id);
                if set.is_empty() {
                    guard.session_conns.remove(&conn.session_id);
                }
            }

            let pres = guard.presence.entry(conn.user_id).or_default();
            pres.active_conns = pres.active_conns.saturating_sub(1);
            if pres.active_conns == 0 && pres.online {
                pres.grace_gen = pres.grace_gen.wrapping_add(1);
                Some((conn.user_id, pres.grace_gen))
            } else {
                None
            }
        };

        if let Some((user_id, expected_gen)) = grace_schedule {
            let hub = Arc::clone(self);
            let grace = self.config.presence_grace;
            tokio::spawn(async move {
                tokio::time::sleep(grace).await;
                let should_go_offline = {
                    let Ok(mut guard) = hub.inner.lock() else {
                        return;
                    };
                    if let Some(pres) = guard.presence.get_mut(&user_id)
                        && pres.active_conns == 0
                        && pres.online
                        && pres.grace_gen == expected_gen
                    {
                        pres.online = false;
                        guard.presence.remove(&user_id);
                        true
                    } else {
                        false
                    }
                };

                if should_go_offline {
                    let last_seen_at = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                        "UPDATE users SET last_seen_at = now() WHERE id = $1 RETURNING last_seen_at",
                    )
                    .bind(user_id)
                    .fetch_optional(&hub.pool)
                    .await
                    .ok()
                    .flatten()
                    .flatten()
                    .or_else(|| Some(Utc::now()));

                    // Re-check under the hub lock in case the user reconnected while SQL ran.
                    let offline_targets: Option<Vec<ConnTarget>> = {
                        let Ok(guard) = hub.inner.lock() else {
                            return;
                        };
                        let reconnected = guard
                            .presence
                            .get(&user_id)
                            .is_some_and(|pres| pres.online || pres.active_conns > 0);
                        (!reconnected).then(|| {
                            guard
                                .connections
                                .values()
                                .map(|c| (c.tx.clone(), c.close_tx.clone()))
                                .collect()
                        })
                    };

                    if let Some(targets) = offline_targets {
                        send_targets(
                            targets,
                            ServerWsFrame::PresenceChanged {
                                user_id,
                                online: false,
                                last_seen_at,
                            },
                        );
                    }
                }
            });
        }
    }

    /// Snapshot of currently online user IDs.
    #[must_use]
    pub fn online_user_ids_sync(&self) -> Vec<Uuid> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        guard
            .presence
            .iter()
            .filter_map(|(&uid, pres)| pres.online.then_some(uid))
            .collect()
    }
}

impl EventHub for WsHub {
    fn publish_chat_event(&self, chat_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.publish_chat_frame_inner(chat_id, frame, None);
        })
    }

    fn publish_user_event(&self, user_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let targets: Vec<ConnTarget> = {
                let Ok(guard) = self.inner.lock() else {
                    return;
                };
                let Some(conn_ids) = guard.user_conns.get(&user_id) else {
                    return;
                };
                conn_ids
                    .iter()
                    .filter_map(|cid| guard.connections.get(cid))
                    .map(|conn| (conn.tx.clone(), conn.close_tx.clone()))
                    .collect()
            };
            send_targets(targets, frame);
        })
    }

    fn publish_global(&self, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            WsHub::publish_global(self, frame).await;
        })
    }

    fn add_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let Some(conn_ids) = guard.user_conns.get(&user_id).cloned() else {
                return;
            };
            for conn_id in conn_ids {
                if let Some(conn) = guard.connections.get_mut(&conn_id) {
                    conn.removed_during_handshake.remove(&chat_id);
                    conn.chats.insert(chat_id);
                }
                guard.chat_conns.entry(chat_id).or_default().insert(conn_id);
            }
        })
    }

    fn remove_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let Some(conn_ids) = guard.user_conns.get(&user_id).cloned() else {
                return;
            };
            for conn_id in conn_ids {
                if let Some(conn) = guard.connections.get_mut(&conn_id) {
                    conn.chats.remove(&chat_id);
                    conn.removed_during_handshake.insert(chat_id);
                }
                if let Some(set) = guard.chat_conns.get_mut(&chat_id) {
                    set.remove(&conn_id);
                    if set.is_empty() {
                        guard.chat_conns.remove(&chat_id);
                    }
                }
            }
        })
    }

    fn revoke_sessions(&self, user_id: Uuid, session_ids: Vec<Uuid>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if session_ids.is_empty() {
                return;
            }
            let revoked_set: HashSet<Uuid> = session_ids.into_iter().collect();
            let targets: Vec<(watch::Sender<Option<CloseReason>>, Uuid)> = {
                let Ok(mut guard) = self.inner.lock() else {
                    return;
                };
                let Some(conn_ids) = guard.user_conns.get(&user_id).cloned() else {
                    return;
                };
                let mut out = Vec::new();
                for conn_id in conn_ids {
                    let matching = guard.connections.get(&conn_id).and_then(|c| {
                        revoked_set
                            .contains(&c.session_id)
                            .then(|| (c.close_tx.clone(), c.session_id, c.chats.clone()))
                    });
                    if let Some((close_tx, sid, chats)) = matching {
                        // Detach from all chat fan-out immediately so no more chat events reach it.
                        for chat_id in chats {
                            if let Some(set) = guard.chat_conns.get_mut(&chat_id) {
                                set.remove(&conn_id);
                                if set.is_empty() {
                                    guard.chat_conns.remove(&chat_id);
                                }
                            }
                        }
                        if let Some(conn) = guard.connections.get_mut(&conn_id) {
                            conn.chats.clear();
                        }
                        out.push((close_tx, sid));
                    }
                }
                out
            };

            for (close_tx, sid) in targets {
                signal_close(&close_tx, CloseReason::SessionRevoked(sid));
            }
        })
    }

    fn online_user_ids(&self) -> BoxFuture<'_, Vec<Uuid>> {
        Box::pin(async move { self.online_user_ids_sync() })
    }
}

/// Sync plan for a single chat during `Hello` handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatSyncPlan {
    UpToDate,
    Replay {
        from_exclusive: i64,
        to_inclusive: i64,
    },
    ResyncRequired,
}

/// Pure decision logic for `resync_required` per chat.
///
/// Triggers `ResyncRequired` when:
/// - the chat is new to the client (`client_cursor` is `None`),
/// - `client_cursor < 0`,
/// - `client_cursor > last_event_seq` (DB rollback / R3-M1),
/// - `client_cursor < joined_event_seq` (offline kick + re-add),
/// - `last_event_seq - client_cursor > 500`.
#[must_use]
pub const fn decide_chat_sync(
    client_cursor: Option<i64>,
    last_event_seq: i64,
    joined_event_seq: i64,
) -> ChatSyncPlan {
    let Some(cursor) = client_cursor else {
        return ChatSyncPlan::ResyncRequired;
    };
    if cursor < 0 || cursor > last_event_seq || cursor < joined_event_seq {
        return ChatSyncPlan::ResyncRequired;
    }
    if cursor == last_event_seq {
        return ChatSyncPlan::UpToDate;
    }
    let delta = last_event_seq.saturating_sub(cursor);
    if delta > MAX_REPLAY_EVENTS_PER_CHAT {
        return ChatSyncPlan::ResyncRequired;
    }
    ChatSyncPlan::Replay {
        from_exclusive: cursor,
        to_inclusive: last_event_seq,
    }
}

/// Verifies that fetched `chat_events` rows form a contiguous sequence
/// `(from_exclusive + 1)..=to_inclusive` with no 7-day pruning holes.
#[must_use]
pub fn validate_replay_contiguous(
    from_exclusive: i64,
    to_inclusive: i64,
    rows: &[(i64, serde_json::Value)],
) -> Option<Vec<ServerWsFrame>> {
    let expected_delta = to_inclusive.checked_sub(from_exclusive)?;
    let expected_len = usize::try_from(expected_delta).ok()?;
    if rows.len() != expected_len {
        return None;
    }

    let mut frames = Vec::with_capacity(expected_len);
    for (idx, (seq, payload)) in rows.iter().enumerate() {
        let offset = i64::try_from(idx).ok()?.checked_add(1)?;
        let expected_seq = from_exclusive.checked_add(offset)?;
        if *seq != expected_seq {
            return None;
        }
        let frame: ServerWsFrame = serde_json::from_value(payload.clone()).ok()?;
        frames.push(frame);
    }
    Some(frames)
}

/// Decides whether a buffered live frame should be delivered after `HelloAck` + replay.
#[must_use]
pub fn should_deliver_buffered_frame(
    frame: &ServerWsFrame,
    snapshot_cursors: &HashMap<Uuid, i64>,
) -> bool {
    if let Some((chat_id, event_seq)) = frame.persistent_event_cursor()
        && snapshot_cursors
            .get(&chat_id)
            .is_some_and(|&snap_seq| event_seq <= snap_seq)
    {
        return false;
    }
    true
}

/// `POST /api/v1/ws-ticket` — mints a 30-second single-use WebSocket handshake ticket.
pub async fn issue_ws_ticket(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<WsTicketResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::WsTicket)?;

    let ticket = state.ws_hub.issue_ticket(auth.user_id, auth.session_id)?;
    Ok(Json(WsTicketResponse {
        ticket,
        expires_in_secs: WS_TICKET_TTL_SECS,
    }))
}

/// `GET /api/v1/ws` — upgrades HTTP connection to WebSocket and executes the
/// `subscribe(buffer) -> DB snapshot + catch-up -> HelloAck + replay -> flush` protocol.
pub async fn ws_upgrade(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.max_message_size(ws_codec::WS_SERVER_MAX_MESSAGE_BYTES)
        .max_frame_size(ws_codec::WS_SERVER_MAX_FRAME_BYTES)
        .on_upgrade(move |socket| handle_ws_connection(state, socket))
}

async fn send_ws_frame(
    socket: &mut WebSocket,
    frame: &ServerWsFrame,
    codec: &mut ws_codec::WsCodecState,
) -> bool {
    let Ok(msg) = codec.encode_server_frame(frame) else {
        return false;
    };
    socket.send(msg).await.is_ok()
}

async fn send_ws_protocol_close(socket: &mut WebSocket, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: close_code::PROTOCOL,
            reason: reason.into(),
        })))
        .await;
}

async fn send_ws_error_and_close(
    socket: &mut WebSocket,
    code: ErrorCode,
    message: &str,
    codec: &mut ws_codec::WsCodecState,
) {
    let _ = send_ws_frame(
        socket,
        &ServerWsFrame::Error {
            error: ApiError::new(code, message),
        },
        codec,
    )
    .await;
    let _ = socket.send(Message::Close(None)).await;
}

async fn handle_close_reason(
    socket: &mut WebSocket,
    reason: CloseReason,
    codec: &mut ws_codec::WsCodecState,
) {
    match reason {
        CloseReason::SessionRevoked(sid) => {
            let _ = send_ws_frame(
                socket,
                &ServerWsFrame::SessionRevoked { session_id: sid },
                codec,
            )
            .await;
            let _ = socket.send(Message::Close(None)).await;
        }
        CloseReason::SlowConsumer => {
            send_ws_error_and_close(
                socket,
                ErrorCode::ServiceUnavailable,
                "slow consumer: reconnect to resync",
                codec,
            )
            .await;
        }
    }
}

struct HelloPayload {
    ticket: String,
    cursors: BTreeMap<Uuid, i64>,
    supports_user_updated: bool,
    supports_call_telemetry: bool,
    negotiated_compression: ws_codec::WsCompression,
}

#[derive(Clone, Copy, Debug)]
struct CallPeerTelemetryInput {
    call_id: Uuid,
    rtt_ms: u32,
    vad_threshold_db_tenths: Option<i16>,
    mic_gain_permille: Option<u16>,
}

fn is_valid_call_peer_telemetry(
    rtt_ms: u32,
    vad_threshold_db_tenths: Option<i16>,
    mic_gain_permille: Option<u16>,
) -> bool {
    rtt_ms <= CALL_TELEMETRY_MAX_RTT_MS
        && vad_threshold_db_tenths
            .is_none_or(|v| (VAD_THRESHOLD_MIN_TENTHS..=VAD_THRESHOLD_MAX_TENTHS).contains(&v))
        && mic_gain_permille.is_none_or(|g| g <= MIC_GAIN_MAX_PERMILLE)
}

fn build_call_peer_telemetry_frame(
    sender_user_id: Uuid,
    input: CallPeerTelemetryInput,
    recipient_is_admin: bool,
) -> ServerWsFrame {
    ServerWsFrame::CallPeerTelemetry {
        call_id: input.call_id,
        user_id: sender_user_id,
        rtt_ms: input.rtt_ms,
        vad_threshold_db_tenths: if recipient_is_admin {
            input.vad_threshold_db_tenths
        } else {
            None
        },
        mic_gain_permille: if recipient_is_admin {
            input.mic_gain_permille
        } else {
            None
        },
    }
}

async fn relay_call_peer_telemetry(
    pool: &PgPool,
    hub: &WsHub,
    sender_user_id: Uuid,
    sender_session_id: Uuid,
    input: CallPeerTelemetryInput,
) {
    let rows = match sqlx::query(
        "SELECT cp.session_id, u.is_admin \
         FROM calls c \
         JOIN call_participants sender \
           ON sender.call_id = c.id \
          AND sender.user_id = $2 \
          AND sender.state = 'joined' \
          AND sender.session_id = $3 \
         JOIN call_participants cp \
           ON cp.call_id = c.id \
          AND cp.state = 'joined' \
          AND cp.user_id <> $2 \
          AND cp.session_id IS NOT NULL \
         JOIN users u \
           ON u.id = cp.user_id \
          AND u.disabled_at IS NULL \
          AND u.deleted_at IS NULL \
         WHERE c.id = $1 \
           AND c.status = 'active'",
    )
    .bind(input.call_id)
    .bind(sender_user_id)
    .bind(sender_session_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(
                call_id = %input.call_id,
                user_id = %sender_user_id,
                error = %err,
                "call peer telemetry lookup failed"
            );
            return;
        }
    };

    for row in rows {
        let Ok(Some(recipient_session_id)) = row.try_get::<Option<Uuid>, _>("session_id") else {
            continue;
        };
        let Ok(is_admin) = row.try_get::<bool, _>("is_admin") else {
            continue;
        };
        let frame = build_call_peer_telemetry_frame(sender_user_id, input, is_admin);
        let _ = hub.send_to_session_best_effort(recipient_session_id, true, frame);
    }
}

async fn recv_hello_frame(
    socket: &mut WebSocket,
    timeout: Duration,
) -> Result<HelloPayload, (ErrorCode, &'static str)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err((ErrorCode::Unauthorized, "handshake timeout"));
        }
        let next = tokio::time::timeout(remaining, socket.recv()).await;
        match next {
            Err(_) => return Err((ErrorCode::Unauthorized, "handshake timeout")),
            Ok(None) | Ok(Some(Err(_))) => {
                return Err((ErrorCode::Unauthorized, "connection closed before hello"));
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Text(text)))) => {
                let parsed: ClientWsFrame = serde_json::from_str(&text)
                    .map_err(|_| (ErrorCode::BadRequest, "invalid JSON in hello frame"))?;
                match parsed {
                    ClientWsFrame::Hello {
                        ticket,
                        cursors,
                        capabilities,
                    } => {
                        let supports_user_updated =
                            capabilities.iter().any(|c| c == WS_CAP_USER_UPDATED);
                        let supports_call_telemetry =
                            capabilities.iter().any(|c| c == WS_CAP_CALL_TELEMETRY);
                        let negotiated_compression =
                            if capabilities.iter().any(|c| c == WS_CAP_ZSTD_V2) {
                                ws_codec::WsCompression::ZstdV2
                            } else if capabilities.iter().any(|c| c == WS_CAP_ZSTD_V1) {
                                ws_codec::WsCompression::ZstdV1
                            } else {
                                ws_codec::WsCompression::None
                            };
                        return Ok(HelloPayload {
                            ticket,
                            cursors,
                            supports_user_updated,
                            supports_call_telemetry,
                            negotiated_compression,
                        });
                    }
                    _ => return Err((ErrorCode::BadRequest, "first frame must be hello")),
                }
            }
            Ok(Some(Ok(Message::Binary(_)))) => {
                return Err((ErrorCode::BadRequest, "binary frames are not supported"));
            }
            Ok(Some(Ok(Message::Close(_)))) => {
                return Err((ErrorCode::Unauthorized, "connection closed before hello"));
            }
        }
    }
}

async fn verify_ws_session_active(
    state: &AppState,
    user_id: Uuid,
    session_id: Uuid,
) -> Result<(), (ErrorCode, &'static str)> {
    if state.sessions.is_revoked(session_id) {
        return Err((ErrorCode::SessionRevoked, "session has been revoked"));
    }

    let row = sqlx::query(
        "SELECT s.revoked_at, s.expires_at, u.disabled_at, u.deleted_at \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         WHERE s.id = $1 AND s.user_id = $2",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| (ErrorCode::ServiceUnavailable, "database unavailable"))?
    .ok_or((ErrorCode::Unauthorized, "session not found"))?;

    let revoked_at: Option<DateTime<Utc>> = row.try_get("revoked_at").unwrap_or(None);
    if revoked_at.is_some() {
        state.sessions.mark_revoked(&[session_id]);
        return Err((ErrorCode::SessionRevoked, "session has been revoked"));
    }

    let expires_at: DateTime<Utc> = row
        .try_get("expires_at")
        .map_err(|_| (ErrorCode::InternalError, "invalid session state"))?;
    if expires_at <= Utc::now() {
        return Err((ErrorCode::Unauthorized, "session expired"));
    }

    let disabled_at: Option<DateTime<Utc>> = row.try_get("disabled_at").unwrap_or(None);
    let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at").unwrap_or(None);
    if disabled_at.is_some() || deleted_at.is_some() {
        state.sessions.mark_revoked(&[session_id]);
        return Err((ErrorCode::Unauthorized, "account is inactive"));
    }

    Ok(())
}

struct SnapshotSyncResult {
    summaries: Vec<ChatSyncSummary>,
    snapshot_cursors: HashMap<Uuid, i64>,
    replay_frames: Vec<ServerWsFrame>,
    active_calls: Vec<CallSummaryDto>,
    chat_ids: Vec<Uuid>,
}

async fn load_sync_snapshot(
    pool: &PgPool,
    user_id: Uuid,
    session_id: Uuid,
    client_cursors: &BTreeMap<Uuid, i64>,
) -> Result<SnapshotSyncResult, AppError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;

    let session_row = sqlx::query(
        "SELECT s.revoked_at, s.expires_at, u.disabled_at, u.deleted_at \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         WHERE s.id = $1 AND s.user_id = $2",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "session not found"))?;

    let revoked_at: Option<DateTime<Utc>> = session_row.try_get("revoked_at")?;
    if revoked_at.is_some() {
        return Err(AppError::new(
            ErrorCode::SessionRevoked,
            "session has been revoked",
        ));
    }
    let expires_at: DateTime<Utc> = session_row.try_get("expires_at")?;
    if expires_at <= Utc::now() {
        return Err(AppError::new(ErrorCode::Unauthorized, "session expired"));
    }
    let disabled_at: Option<DateTime<Utc>> = session_row.try_get("disabled_at")?;
    let deleted_at: Option<DateTime<Utc>> = session_row.try_get("deleted_at")?;
    if disabled_at.is_some() || deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "account is inactive",
        ));
    }

    let chat_rows = sqlx::query(
        "SELECT cm.chat_id, cm.joined_event_seq, cm.last_read_seq, \
                cs.last_msg_seq, cs.last_event_seq \
         FROM chat_members cm \
         JOIN chats c ON c.id = cm.chat_id \
         JOIN chat_sequences cs ON cs.chat_id = cm.chat_id \
         WHERE cm.user_id = $1 AND cm.left_at IS NULL AND c.archived_at IS NULL \
         ORDER BY cm.chat_id ASC",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut summaries = Vec::with_capacity(chat_rows.len());
    let mut snapshot_cursors = HashMap::with_capacity(chat_rows.len());
    let mut replay_frames = Vec::new();
    let mut chat_ids = Vec::with_capacity(chat_rows.len());

    for row in chat_rows {
        let chat_id: Uuid = row.try_get("chat_id")?;
        let joined_event_seq: i64 = row.try_get("joined_event_seq")?;
        let last_read_seq: i64 = row.try_get("last_read_seq")?;
        let last_msg_seq: i64 = row.try_get("last_msg_seq")?;
        let last_event_seq: i64 = row.try_get("last_event_seq")?;

        chat_ids.push(chat_id);
        snapshot_cursors.insert(chat_id, last_event_seq);

        let unread_count = compute_unread_count(&mut tx, chat_id, user_id, last_read_seq).await?;
        let plan = decide_chat_sync(
            client_cursors.get(&chat_id).copied(),
            last_event_seq,
            joined_event_seq,
        );

        let resync_required = match plan {
            ChatSyncPlan::UpToDate => false,
            ChatSyncPlan::ResyncRequired => true,
            ChatSyncPlan::Replay {
                from_exclusive,
                to_inclusive,
            } => {
                let event_rows = sqlx::query(
                    "SELECT event_seq, payload \
                     FROM chat_events \
                     WHERE chat_id = $1 AND event_seq > $2 AND event_seq <= $3 \
                     ORDER BY event_seq ASC",
                )
                .bind(chat_id)
                .bind(from_exclusive)
                .bind(to_inclusive)
                .fetch_all(&mut *tx)
                .await?;

                let mut raw_events = Vec::with_capacity(event_rows.len());
                for ev in event_rows {
                    let seq: i64 = ev.try_get("event_seq")?;
                    let payload: serde_json::Value = ev.try_get("payload")?;
                    raw_events.push((seq, payload));
                }

                if let Some(frames) =
                    validate_replay_contiguous(from_exclusive, to_inclusive, &raw_events)
                {
                    replay_frames.extend(frames);
                    false
                } else {
                    true
                }
            }
        };

        summaries.push(ChatSyncSummary {
            chat_id,
            last_event_seq,
            last_msg_seq,
            unread_count,
            resync_required,
        });
    }

    let active_calls = load_active_calls_for_chats(&mut tx, &chat_ids).await?;
    tx.commit().await?;

    Ok(SnapshotSyncResult {
        summaries,
        snapshot_cursors,
        replay_frames,
        active_calls,
        chat_ids,
    })
}

async fn load_active_calls_for_chats(
    conn: &mut PgConnection,
    chat_ids: &[Uuid],
) -> Result<Vec<CallSummaryDto>, AppError> {
    if chat_ids.is_empty() {
        return Ok(Vec::new());
    }

    let call_rows = sqlx::query(
        "SELECT id, chat_id, kind, status, started_by, started_at \
         FROM calls \
         WHERE chat_id = ANY($1) AND status IN ('ringing', 'active') \
         ORDER BY started_at ASC",
    )
    .bind(chat_ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(call_rows.len());
    for row in call_rows {
        let call_id: Uuid = row.try_get("id")?;
        let kind_str: String = row.try_get("kind")?;
        let status_str: String = row.try_get("status")?;

        let participant_rows = sqlx::query(
            "SELECT user_id, state, muted, deafened, camera_on, joined_at \
             FROM call_participants \
             WHERE call_id = $1 \
             ORDER BY joined_at ASC NULLS LAST, user_id ASC",
        )
        .bind(call_id)
        .fetch_all(&mut *conn)
        .await?;

        let mut participants = Vec::with_capacity(participant_rows.len());
        for p in participant_rows {
            let state_str: String = p.try_get("state")?;
            participants.push(CallParticipantDto {
                user_id: p.try_get("user_id")?,
                state: parse_participant_state(&state_str),
                muted: p.try_get("muted")?,
                deafened: p.try_get("deafened")?,
                camera_on: p.try_get("camera_on")?,
                joined_at: p.try_get("joined_at")?,
            });
        }

        out.push(CallSummaryDto {
            id: call_id,
            chat_id: row.try_get("chat_id")?,
            kind: if kind_str == "dm" {
                CallKind::Dm
            } else {
                CallKind::Group
            },
            status: match status_str.as_str() {
                "ringing" => CallStatus::Ringing,
                "active" => CallStatus::Active,
                _ => CallStatus::Ended,
            },
            started_by: row.try_get("started_by")?,
            started_at: row.try_get("started_at")?,
            participants,
        });
    }

    Ok(out)
}

fn parse_participant_state(raw: &str) -> CallParticipantState {
    match raw {
        "ringing" => CallParticipantState::Ringing,
        "joined" => CallParticipantState::Joined,
        "declined" => CallParticipantState::Declined,
        _ => CallParticipantState::Left,
    }
}

struct WsConnCtx<'a> {
    state: &'a AppState,
    hub: &'a WsHub,
    conn_id: u64,
    user_id: Uuid,
    session_id: Uuid,
}

async fn dispatch_client_frame(
    ctx: &WsConnCtx<'_>,
    socket: &mut WebSocket,
    codec: &mut ws_codec::WsCodecState,
    frame: ClientWsFrame,
) -> bool {
    match frame {
        ClientWsFrame::Ping { seq } => {
            send_ws_frame(socket, &ServerWsFrame::Pong { seq }, codec).await
        }
        ClientWsFrame::Typing { chat_id } => {
            if ctx.hub.is_conn_in_chat(ctx.conn_id, chat_id) {
                if ctx.hub.allow_typing(ctx.user_id, chat_id, Instant::now()) {
                    ctx.hub.publish_chat_frame_inner(
                        chat_id,
                        ServerWsFrame::Typing {
                            chat_id,
                            user_id: ctx.user_id,
                        },
                        Some(ctx.user_id),
                    );
                }
            } else {
                let _ = send_ws_frame(
                    socket,
                    &ServerWsFrame::Error {
                        error: ApiError::new(
                            ErrorCode::Forbidden,
                            "not an active member of this chat",
                        ),
                    },
                    codec,
                )
                .await;
            }
            true
        }
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms,
            vad_threshold_db_tenths,
            mic_gain_permille,
        } => {
            if ctx
                .hub
                .allow_call_peer_telemetry(ctx.session_id, Instant::now())
            {
                if is_valid_call_peer_telemetry(rtt_ms, vad_threshold_db_tenths, mic_gain_permille)
                {
                    let input = CallPeerTelemetryInput {
                        call_id,
                        rtt_ms,
                        vad_threshold_db_tenths,
                        mic_gain_permille,
                    };
                    relay_call_peer_telemetry(
                        &ctx.state.pool,
                        ctx.hub,
                        ctx.user_id,
                        ctx.session_id,
                        input,
                    )
                    .await;
                } else {
                    let _ = send_ws_frame(
                        socket,
                        &ServerWsFrame::Error {
                            error: ApiError::new(
                                ErrorCode::BadRequest,
                                "invalid call telemetry payload",
                            ),
                        },
                        codec,
                    )
                    .await;
                }
            }
            true
        }
        ClientWsFrame::Hello { .. } => {
            let _ = send_ws_frame(
                socket,
                &ServerWsFrame::Error {
                    error: ApiError::new(ErrorCode::BadRequest, "handshake already completed"),
                },
                codec,
            )
            .await;
            true
        }
    }
}

async fn handle_ws_connection(state: AppState, mut socket: WebSocket) {
    let hub = Arc::clone(&state.ws_hub);
    let mut codec = ws_codec::WsCodecState::none();

    // 1. Wait for Hello { ticket, cursors, capabilities } within hello_timeout (15s).
    let hello = match recv_hello_frame(&mut socket, hub.config.hello_timeout).await {
        Ok(v) => v,
        Err((code, msg)) => {
            send_ws_error_and_close(&mut socket, code, msg, &mut codec).await;
            return;
        }
    };
    let HelloPayload {
        ticket,
        cursors,
        supports_user_updated,
        supports_call_telemetry,
        negotiated_compression,
    } = hello;

    // 2. Consume single-use ticket & verify active session/user in Postgres.
    let Some((user_id, session_id)) = hub.consume_ticket(&ticket) else {
        send_ws_error_and_close(
            &mut socket,
            ErrorCode::Unauthorized,
            "invalid or expired ws ticket",
            &mut codec,
        )
        .await;
        return;
    };

    if let Err((code, msg)) = verify_ws_session_active(&state, user_id, session_id).await {
        send_ws_error_and_close(&mut socket, code, msg, &mut codec).await;
        return;
    }

    // 3. STRICT ORDERING: subscribe(buffer) BEFORE DB snapshot!
    let Some((conn_id, mut rx, mut close_rx, became_online)) = hub.register_connection(
        user_id,
        session_id,
        supports_user_updated,
        supports_call_telemetry,
    ) else {
        send_ws_error_and_close(
            &mut socket,
            ErrorCode::InternalError,
            "ws hub unavailable",
            &mut codec,
        )
        .await;
        return;
    };

    // Close the TOCTOU window between verify_ws_session_active and register_connection.
    if let Some(reason) = pending_handshake_close(&state, session_id, &mut close_rx) {
        handle_close_reason(&mut socket, reason, &mut codec).await;
        hub.unregister_connection(conn_id);
        return;
    }

    // Pre-subscribe to currently active chats so any live event committed during
    // the snapshot is buffered in `rx` and never lost in the gap.
    let pre_chats: Vec<Uuid> = match sqlx::query_scalar(
        "SELECT cm.chat_id \
         FROM chat_members cm \
         JOIN chats c ON c.id = cm.chat_id \
         WHERE cm.user_id = $1 AND cm.left_at IS NULL AND c.archived_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await
    {
        Ok(ids) => ids,
        Err(_) => {
            hub.unregister_connection(conn_id);
            send_ws_error_and_close(
                &mut socket,
                ErrorCode::ServiceUnavailable,
                "database unavailable",
                &mut codec,
            )
            .await;
            return;
        }
    };
    hub.subscribe_conn_chats(conn_id, &pre_chats);

    if let Some(reason) = pending_handshake_close(&state, session_id, &mut close_rx) {
        handle_close_reason(&mut socket, reason, &mut codec).await;
        hub.unregister_connection(conn_id);
        return;
    }

    if became_online {
        hub.broadcast_all(ServerWsFrame::PresenceChanged {
            user_id,
            online: true,
            last_seen_at: None,
        });
    }

    // 4. Consistent DB snapshot + catch-up replay (also re-verifies session active in DB).
    let snapshot = match load_sync_snapshot(&state.pool, user_id, session_id, &cursors).await {
        Ok(s) => s,
        Err(err) => {
            if err.0.code == ErrorCode::SessionRevoked {
                state.sessions.mark_revoked(&[session_id]);
                handle_close_reason(
                    &mut socket,
                    CloseReason::SessionRevoked(session_id),
                    &mut codec,
                )
                .await;
            } else {
                send_ws_error_and_close(&mut socket, err.0.code, &err.0.message, &mut codec).await;
            }
            hub.unregister_connection(conn_id);
            return;
        }
    };
    hub.subscribe_conn_chats(conn_id, &snapshot.chat_ids);
    hub.finish_handshake(conn_id);

    if let Some(reason) = pending_handshake_close(&state, session_id, &mut close_rx) {
        handle_close_reason(&mut socket, reason, &mut codec).await;
        hub.unregister_connection(conn_id);
        return;
    }

    // 5. Send HelloAck (always Message::Text) + replay frames (batched when zstd negotiated).
    let negotiated_capabilities = match negotiated_compression {
        ws_codec::WsCompression::ZstdV2 => vec![WS_CAP_ZSTD_V2.to_owned()],
        ws_codec::WsCompression::ZstdV1 => vec![WS_CAP_ZSTD_V1.to_owned()],
        ws_codec::WsCompression::None => Vec::new(),
    };
    let hello_ack = ServerWsFrame::HelloAck {
        chats: snapshot.summaries,
        online_user_ids: hub.online_user_ids_sync(),
        active_calls: snapshot.active_calls,
        negotiated_capabilities,
    };
    if !send_ws_frame(&mut socket, &hello_ack, &mut codec).await {
        hub.unregister_connection(conn_id);
        return;
    }
    let Ok(mut codec) = ws_codec::WsCodecState::new(negotiated_compression) else {
        hub.unregister_connection(conn_id);
        return;
    };

    let Ok(replay_messages) = codec.encode_server_replay_messages(&snapshot.replay_frames) else {
        hub.unregister_connection(conn_id);
        return;
    };
    for msg in replay_messages {
        if let Some(reason) = poll_close_reason(&mut close_rx) {
            handle_close_reason(&mut socket, reason, &mut codec).await;
            hub.unregister_connection(conn_id);
            return;
        }
        if socket.send(msg).await.is_err() {
            hub.unregister_connection(conn_id);
            return;
        }
    }

    // 6. Flush buffered live events, deduplicating persistent events <= snapshot_last_event_seq.
    loop {
        if let Some(reason) = poll_close_reason(&mut close_rx) {
            handle_close_reason(&mut socket, reason, &mut codec).await;
            hub.unregister_connection(conn_id);
            return;
        }
        let Ok(frame) = rx.try_recv() else {
            break;
        };
        if should_deliver_buffered_frame(&frame, &snapshot.snapshot_cursors)
            && !send_ws_frame(&mut socket, &frame, &mut codec).await
        {
            hub.unregister_connection(conn_id);
            return;
        }
    }

    // 7. Live event loop with 20s Ping / 45s Pong timeout.
    let conn_ctx = WsConnCtx {
        state: &state,
        hub: &hub,
        conn_id,
        user_id,
        session_id,
    };
    let mut ping_interval = tokio::time::interval(hub.config.ping_interval);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so first ping fires after ping_interval.
    ping_interval.tick().await;
    let mut last_pong = Instant::now();

    loop {
        if let Some(reason) = poll_close_reason(&mut close_rx) {
            handle_close_reason(&mut socket, reason, &mut codec).await;
            break;
        }
        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                if let Some(reason) = poll_close_reason(&mut close_rx) {
                    handle_close_reason(&mut socket, reason, &mut codec).await;
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if last_pong.elapsed() >= hub.config.pong_timeout {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            outbound = rx.recv() => {
                if let Some(reason) = poll_close_reason(&mut close_rx) {
                    handle_close_reason(&mut socket, reason, &mut codec).await;
                    break;
                }
                match outbound {
                    Some(frame) => {
                        if !send_ws_frame(&mut socket, &frame, &mut codec).await {
                            break;
                        }
                    }
                    None => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Pong(_))) => {
                        last_pong = Instant::now();
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientWsFrame>(&text) {
                            Ok(frame) => {
                                if !dispatch_client_frame(&conn_ctx, &mut socket, &mut codec, frame).await {
                                    break;
                                }
                            }
                            Err(_) => {
                                let _ = send_ws_frame(
                                    &mut socket,
                                    &ServerWsFrame::Error {
                                        error: ApiError::new(
                                            ErrorCode::BadRequest,
                                            "invalid websocket frame",
                                        ),
                                    },
                                    &mut codec,
                                )
                                .await;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(payload))) => {
                        if !codec.compression().is_enabled() {
                            let _ = send_ws_frame(
                                &mut socket,
                                &ServerWsFrame::Error {
                                    error: ApiError::new(
                                        ErrorCode::BadRequest,
                                        "binary frames are not supported",
                                    ),
                                },
                                &mut codec,
                            )
                            .await;
                            send_ws_protocol_close(&mut socket, "binary frames are not supported")
                                .await;
                            break;
                        }
                        match codec.decode_client_binary_frame(&payload) {
                            Ok(frame) => {
                                if !dispatch_client_frame(&conn_ctx, &mut socket, &mut codec, frame).await {
                                    break;
                                }
                            }
                            Err(_) => {
                                send_ws_protocol_close(&mut socket, "invalid ws_zstd frame")
                                    .await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }

    hub.unregister_connection(conn_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_chat_sync_covers_all_resync_and_replay_cases() {
        // New chat for client -> resync.
        assert_eq!(decide_chat_sync(None, 0, 0), ChatSyncPlan::ResyncRequired);
        assert_eq!(decide_chat_sync(None, 10, 0), ChatSyncPlan::ResyncRequired);

        // Negative cursor -> resync.
        assert_eq!(
            decide_chat_sync(Some(-1), 10, 0),
            ChatSyncPlan::ResyncRequired
        );

        // DB rollback: client_cursor > last_event_seq (R3-M1) -> resync.
        assert_eq!(
            decide_chat_sync(Some(15), 10, 0),
            ChatSyncPlan::ResyncRequired
        );

        // Offline kick + re-add: client_cursor < joined_event_seq -> resync.
        assert_eq!(
            decide_chat_sync(Some(5), 20, 12),
            ChatSyncPlan::ResyncRequired
        );

        // Gap > 500 -> resync.
        assert_eq!(
            decide_chat_sync(Some(0), 501, 0),
            ChatSyncPlan::ResyncRequired
        );

        // Gap == 500 -> replay allowed.
        assert_eq!(
            decide_chat_sync(Some(0), 500, 0),
            ChatSyncPlan::Replay {
                from_exclusive: 0,
                to_inclusive: 500,
            }
        );

        // Exact match -> up to date.
        assert_eq!(decide_chat_sync(Some(10), 10, 5), ChatSyncPlan::UpToDate);
    }

    #[test]
    fn validate_replay_contiguous_detects_pruning_holes() {
        let chat_id = Uuid::new_v4();
        let ev = |seq: i64| {
            let frame = ServerWsFrame::ChatUpdated {
                chat_id,
                event_seq: seq,
                title: Some(format!("T{seq}")),
            };
            (seq, serde_json::to_value(&frame).unwrap())
        };

        // Contiguous 3..=5 -> ok.
        let rows = vec![ev(3), ev(4), ev(5)];
        let frames = validate_replay_contiguous(2, 5, &rows).unwrap();
        assert_eq!(frames.len(), 3);

        // Missing seq 3 (pruned) -> None.
        let pruned = vec![ev(4), ev(5)];
        assert!(validate_replay_contiguous(2, 5, &pruned).is_none());

        // Internal gap (3, 5) -> None.
        let gapped = vec![ev(3), ev(5)];
        assert!(validate_replay_contiguous(2, 5, &gapped).is_none());
    }

    #[test]
    fn buffered_frame_deduplication_filters_already_snapshotted_events() {
        let chat_id = Uuid::new_v4();
        let mut cursors = HashMap::new();
        cursors.insert(chat_id, 10);

        let old_ev = ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: 10,
            title: None,
        };
        let new_ev = ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: 11,
            title: None,
        };
        let ephemeral = ServerWsFrame::Typing {
            chat_id,
            user_id: Uuid::new_v4(),
        };

        assert!(!should_deliver_buffered_frame(&old_ev, &cursors));
        assert!(should_deliver_buffered_frame(&new_ev, &cursors));
        assert!(should_deliver_buffered_frame(&ephemeral, &cursors));
    }

    #[tokio::test]
    async fn full_channel_triggers_slow_consumer_and_revoke_never_drops() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = Arc::new(WsHub::new(pool));
        let (user_id, session_id, chat_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (conn_id, _rx, mut close_rx, _) = hub
            .register_connection(user_id, session_id, false, false)
            .unwrap();
        hub.subscribe_conn_chats(conn_id, &[chat_id]);

        for seq in 1..=CONN_CHANNEL_CAPACITY {
            let frame = ServerWsFrame::ChatUpdated {
                chat_id,
                event_seq: seq as i64,
                title: None,
            };
            hub.publish_chat_event(chat_id, frame).await;
        }
        assert_eq!(poll_close_reason(&mut close_rx), None);

        let overflow = ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: (CONN_CHANNEL_CAPACITY + 1) as i64,
            title: None,
        };
        hub.publish_chat_event(chat_id, overflow).await;
        assert_eq!(
            poll_close_reason(&mut close_rx),
            Some(CloseReason::SlowConsumer)
        );

        hub.revoke_sessions(user_id, vec![session_id]).await;
        assert_eq!(
            poll_close_reason(&mut close_rx),
            Some(CloseReason::SessionRevoked(session_id))
        );
        hub.publish_user_event(user_id, ServerWsFrame::Typing { chat_id, user_id })
            .await;
        assert_eq!(
            poll_close_reason(&mut close_rx),
            Some(CloseReason::SessionRevoked(session_id))
        );
    }

    #[tokio::test]
    async fn presence_grace_skips_offline_broadcast_if_reconnected_during_sql() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sql_started = Arc::new(tokio::sync::Notify::new());
        let release_sql = Arc::new(tokio::sync::Notify::new());
        let (started_tx, release_rx) = (Arc::clone(&sql_started), Arc::clone(&release_sql));
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                started_tx.notify_one();
                release_rx.notified().await;
                drop(stream);
            }
            drop(listener);
        });

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy(&format!("postgres://u:p@{addr}/db"))
            .unwrap();
        let cfg = WsHubConfig {
            presence_grace: Duration::from_millis(20),
            ..WsHubConfig::default()
        };
        let hub = Arc::new(WsHub::with_config(pool, cfg));
        let (user_a, user_b) = (Uuid::new_v4(), Uuid::new_v4());
        let (_, mut obs_rx, _, _) = hub
            .register_connection(user_b, Uuid::new_v4(), false, false)
            .unwrap();
        let (conn_a1, _, _, _) = hub
            .register_connection(user_a, Uuid::new_v4(), false, false)
            .unwrap();

        hub.unregister_connection(conn_a1);
        tokio::time::timeout(Duration::from_secs(2), sql_started.notified())
            .await
            .unwrap();
        let (_, _, _, became_online) = hub
            .register_connection(user_a, Uuid::new_v4(), false, false)
            .unwrap();
        assert!(became_online);
        release_sql.notify_one();
        tokio::time::sleep(Duration::from_millis(120)).await;

        assert!(matches!(
            obs_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(hub.online_user_ids_sync().contains(&user_a));
    }

    #[tokio::test]
    async fn publish_global_user_updated_only_targets_capable_connections() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = Arc::new(WsHub::new(pool));
        let (_, mut legacy_rx, _, _) = hub
            .register_connection(Uuid::new_v4(), Uuid::new_v4(), false, false)
            .unwrap();
        let (_, mut capable_rx, _, _) = hub
            .register_connection(Uuid::new_v4(), Uuid::new_v4(), true, false)
            .unwrap();

        let updated = ServerWsFrame::UserUpdated {
            user: rudis_proto::UserSummaryDto {
                id: Uuid::new_v4(),
                username: Some("alice".to_owned()),
                display_name: "Alice".to_owned(),
                kind: rudis_proto::UserKind::Registered,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
        };
        let hub_trait: Arc<dyn EventHub> = hub.clone();
        hub_trait.publish_global(updated.clone()).await;

        assert!(matches!(
            legacy_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(capable_rx.try_recv().ok(), Some(updated));
    }

    #[tokio::test]
    async fn send_to_session_best_effort_targets_only_matching_capable_session_and_never_closes_slow_consumer()
     {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = Arc::new(WsHub::new(pool));
        let user_id = Uuid::new_v4();
        let target_session = Uuid::new_v4();
        let other_session = Uuid::new_v4();
        let legacy_session = Uuid::new_v4();

        let (_, mut target_rx, mut target_close_rx, _) = hub
            .register_connection(user_id, target_session, false, true)
            .unwrap();
        let (_, mut other_rx, _, _) = hub
            .register_connection(user_id, other_session, false, true)
            .unwrap();
        let (_, mut legacy_rx, _, _) = hub
            .register_connection(user_id, legacy_session, false, false)
            .unwrap();

        let frame = ServerWsFrame::CallRemoteAudioControl {
            call_id: Uuid::new_v4(),
            actor_user_id: Uuid::new_v4(),
            target_user_id: user_id,
            vad_threshold_db_tenths: Some(-350),
            mic_gain_permille: Some(1250),
        };

        assert!(hub.send_to_session_best_effort(target_session, true, frame.clone()));
        assert_eq!(target_rx.try_recv().ok(), Some(frame.clone()));
        assert!(matches!(
            other_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            legacy_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // Legacy session without call_telemetry capability is skipped when cap is required.
        assert!(!hub.send_to_session_best_effort(legacy_session, true, frame.clone()));
        assert!(matches!(
            legacy_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        // Delivering without requiring the capability reaches the legacy session.
        assert!(hub.send_to_session_best_effort(legacy_session, false, frame.clone()));
        assert_eq!(legacy_rx.try_recv().ok(), Some(frame.clone()));

        // Fill target_rx to capacity and verify best-effort drops without marking SlowConsumer.
        for _ in 0..CONN_CHANNEL_CAPACITY {
            assert!(hub.send_to_session_best_effort(target_session, true, frame.clone()));
        }
        assert_eq!(poll_close_reason(&mut target_close_rx), None);
        assert!(!hub.send_to_session_best_effort(target_session, true, frame));
        assert_eq!(poll_close_reason(&mut target_close_rx), None);
    }

    #[test]
    fn call_peer_telemetry_validation_and_admin_redaction() {
        assert!(is_valid_call_peer_telemetry(0, None, None));
        assert!(is_valid_call_peer_telemetry(
            CALL_TELEMETRY_MAX_RTT_MS,
            Some(VAD_THRESHOLD_MIN_TENTHS),
            Some(0),
        ));
        assert!(is_valid_call_peer_telemetry(
            42,
            Some(VAD_THRESHOLD_MAX_TENTHS),
            Some(MIC_GAIN_MAX_PERMILLE),
        ));

        assert!(!is_valid_call_peer_telemetry(
            CALL_TELEMETRY_MAX_RTT_MS + 1,
            None,
            None,
        ));
        assert!(!is_valid_call_peer_telemetry(
            42,
            Some(VAD_THRESHOLD_MIN_TENTHS - 1),
            None,
        ));
        assert!(!is_valid_call_peer_telemetry(
            42,
            Some(VAD_THRESHOLD_MAX_TENTHS + 1),
            None,
        ));
        assert!(!is_valid_call_peer_telemetry(
            42,
            None,
            Some(MIC_GAIN_MAX_PERMILLE + 1),
        ));

        let call_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        let input = CallPeerTelemetryInput {
            call_id,
            rtt_ms: 55,
            vad_threshold_db_tenths: Some(-420),
            mic_gain_permille: Some(1100),
        };

        assert_eq!(
            build_call_peer_telemetry_frame(sender_id, input, true),
            ServerWsFrame::CallPeerTelemetry {
                call_id,
                user_id: sender_id,
                rtt_ms: 55,
                vad_threshold_db_tenths: Some(-420),
                mic_gain_permille: Some(1100),
            }
        );
        assert_eq!(
            build_call_peer_telemetry_frame(sender_id, input, false),
            ServerWsFrame::CallPeerTelemetry {
                call_id,
                user_id: sender_id,
                rtt_ms: 55,
                vad_threshold_db_tenths: None,
                mic_gain_permille: None,
            }
        );
    }

    #[tokio::test]
    async fn call_peer_telemetry_throttle_persists_across_reconnect_and_prunes_expired() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = Arc::new(WsHub::new(pool));
        let user_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let other_session_id = Uuid::new_v4();

        let (conn_1, _rx1, _close1, _) = hub
            .register_connection(user_id, session_id, false, true)
            .unwrap();
        let (conn_2, _rx2, _close2, _) = hub
            .register_connection(user_id, session_id, false, true)
            .unwrap();
        let (other_conn, _rx3, _close3, _) = hub
            .register_connection(user_id, other_session_id, false, true)
            .unwrap();

        let t0 = Instant::now();
        // First frame from conn_1 succeeds; immediate follow-up from parallel conn_2 is throttled.
        assert!(hub.allow_call_peer_telemetry(session_id, t0));
        assert!(!hub.allow_call_peer_telemetry(session_id, t0 + Duration::from_millis(500)));
        assert!(!hub.allow_call_peer_telemetry(session_id, t0 + Duration::from_millis(1499)));

        // Another session has an independent throttle window.
        assert!(hub.allow_call_peer_telemetry(other_session_id, t0 + Duration::from_millis(500)));

        // Once CALL_TELEMETRY_MIN_INTERVAL elapses, the shared session window opens again.
        let t1 = t0 + CALL_TELEMETRY_MIN_INTERVAL;
        assert!(hub.allow_call_peer_telemetry(session_id, t1));

        // Closing one of two connections keeps the throttle entry active for the remaining conn.
        hub.unregister_connection(conn_1);
        assert!(
            hub.call_telemetry_throttle
                .lock()
                .unwrap()
                .entries
                .contains_key(&session_id)
        );
        assert!(!hub.allow_call_peer_telemetry(session_id, t1 + Duration::from_millis(100)));

        // Closing the second (last) connection does NOT reset the throttle window.
        hub.unregister_connection(conn_2);
        assert!(
            hub.call_telemetry_throttle
                .lock()
                .unwrap()
                .entries
                .contains_key(&session_id)
        );

        // Reconnecting with the same session_id within CALL_TELEMETRY_MIN_INTERVAL is still throttled.
        let (conn_reconnected, _rx4, _close4, _) = hub
            .register_connection(user_id, session_id, false, true)
            .unwrap();
        assert!(!hub.allow_call_peer_telemetry(session_id, t1 + Duration::from_millis(200)));

        // Once CALL_TELEMETRY_MIN_INTERVAL elapses, expired entries (including other_session_id)
        // are pruned and the reconnected session is allowed again.
        let t2 = t1 + CALL_TELEMETRY_MIN_INTERVAL;
        assert!(hub.allow_call_peer_telemetry(session_id, t2));
        {
            let guard = hub.call_telemetry_throttle.lock().unwrap();
            assert!(guard.entries.contains_key(&session_id));
            assert!(!guard.entries.contains_key(&other_session_id));
        }

        hub.unregister_connection(conn_reconnected);
        hub.unregister_connection(other_conn);
    }

    #[tokio::test]
    async fn typing_throttle_bounds_rate_per_user_chat_and_caps_memory() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = WsHub::new(pool);
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let chat_1 = Uuid::new_v4();
        let chat_2 = Uuid::new_v4();

        let t0 = Instant::now();
        let mut allowed = 0usize;
        for i in 0..30u64 {
            if hub.allow_typing(user_a, chat_1, t0 + Duration::from_millis(i * 10)) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 1, "30 rapid typing frames must allow only 1");

        // Independent per-chat and per-user windows remain open.
        assert!(hub.allow_typing(user_a, chat_2, t0 + Duration::from_millis(50)));
        assert!(hub.allow_typing(user_b, chat_1, t0 + Duration::from_millis(50)));

        // Still throttled right before TYPING_MIN_INTERVAL elapses.
        assert!(!hub.allow_typing(
            user_a,
            chat_1,
            t0 + TYPING_MIN_INTERVAL - Duration::from_millis(1)
        ));

        // Window reopens at TYPING_MIN_INTERVAL and prunes expired entries.
        let t1 = t0 + TYPING_MIN_INTERVAL + Duration::from_millis(100);
        assert!(hub.allow_typing(user_a, chat_1, t1));
        {
            let guard = hub.typing_throttle.lock().unwrap();
            assert!(guard.entries.contains_key(&(user_a, chat_1)));
            assert!(!guard.entries.contains_key(&(user_a, chat_2)));
            assert!(!guard.entries.contains_key(&(user_b, chat_1)));
        }

        // Memory cap evicts oldest entry so map size never exceeds max_entries.
        for i in 0..6u64 {
            assert!(hub.allow_typing_with_limit(
                Uuid::new_v4(),
                chat_1,
                t1 + Duration::from_millis(i + 1),
                3,
            ));
        }
        assert_eq!(hub.typing_throttle.lock().unwrap().entries.len(), 3);
    }

    #[tokio::test]
    async fn typing_and_telemetry_throttle_fast_reject_without_hub_inner_contention() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = WsHub::new(pool);
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let chat_1 = Uuid::new_v4();
        let sess_a = Uuid::new_v4();
        let sess_b = Uuid::new_v4();

        // Holding HubInner must not block typing or call-telemetry throttling.
        let _hub_inner_guard = hub.inner.lock().unwrap();

        let t0 = Instant::now();
        assert!(hub.allow_typing(user_b, chat_1, t0));
        assert!(hub.allow_typing(user_a, chat_1, t0 + Duration::from_millis(1000)));

        // At t0 + 1600ms, user_b is expired while user_a is still within TYPING_MIN_INTERVAL.
        // A rejected frame for user_a must O(1) fast-reject without scanning/pruning the map.
        assert!(!hub.allow_typing(user_a, chat_1, t0 + Duration::from_millis(1600)));
        assert!(
            hub.typing_throttle
                .lock()
                .unwrap()
                .entries
                .contains_key(&(user_b, chat_1)),
            "fast-rejected typing frame must not run O(N) retain prune"
        );

        // Same invariant for call_telemetry_throttle.
        assert!(hub.allow_call_peer_telemetry(sess_b, t0));
        assert!(hub.allow_call_peer_telemetry(sess_a, t0 + Duration::from_millis(1000)));
        assert!(!hub.allow_call_peer_telemetry(sess_a, t0 + Duration::from_millis(1600)));
        assert!(
            hub.call_telemetry_throttle
                .lock()
                .unwrap()
                .entries
                .contains_key(&sess_b),
            "fast-rejected telemetry frame must not run O(N) retain prune"
        );
    }

    #[tokio::test]
    async fn ws_ticket_overflow_does_not_invalidate_other_users_live_tickets() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = WsHub::new(pool);

        let t0 = Instant::now();
        let (user_a, sess_a) = (Uuid::new_v4(), Uuid::new_v4());
        let (user_b, sess_b) = (Uuid::new_v4(), Uuid::new_v4());
        let (user_c, sess_c) = (Uuid::new_v4(), Uuid::new_v4());
        let (attacker, sess_attacker) = (Uuid::new_v4(), Uuid::new_v4());

        let ticket_a = hub
            .issue_ticket_with_limits(user_a, sess_a, t0, 4, 2)
            .unwrap();
        let ticket_b = hub
            .issue_ticket_with_limits(user_b, sess_b, t0 + Duration::from_millis(1), 4, 2)
            .unwrap();
        let ticket_c = hub
            .issue_ticket_with_limits(user_c, sess_c, t0 + Duration::from_millis(2), 4, 2)
            .unwrap();
        let _attacker_initial = hub
            .issue_ticket_with_limits(attacker, sess_attacker, t0 + Duration::from_millis(3), 4, 2)
            .unwrap();

        // Attacker floods past the global ceiling; other users' live tickets must stay valid.
        for i in 0..5u64 {
            let _ = hub
                .issue_ticket_with_limits(
                    attacker,
                    sess_attacker,
                    t0 + Duration::from_millis(4 + i),
                    4,
                    2,
                )
                .unwrap();
            assert!(hub.tickets.lock().unwrap().len() <= 4);
        }

        let check_at = t0 + Duration::from_millis(10);
        assert_eq!(
            hub.consume_ticket_at(&ticket_a, check_at),
            Some((user_a, sess_a))
        );
        assert_eq!(
            hub.consume_ticket_at(&ticket_b, check_at),
            Some((user_b, sess_b))
        );
        assert_eq!(
            hub.consume_ticket_at(&ticket_c, check_at),
            Some((user_c, sess_c))
        );

        // When distinct users fill the ceiling, a new user only evicts the single oldest ticket.
        let pool2 = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub2 = WsHub::new(pool2);
        let mut issued = Vec::new();
        for i in 0..4u64 {
            let (uid, sid) = (Uuid::new_v4(), Uuid::new_v4());
            let tok = hub2
                .issue_ticket_with_limits(uid, sid, t0 + Duration::from_millis(i), 4, 2)
                .unwrap();
            issued.push((uid, sid, tok));
        }
        let (new_uid, new_sid) = (Uuid::new_v4(), Uuid::new_v4());
        let new_tok = hub2
            .issue_ticket_with_limits(new_uid, new_sid, t0 + Duration::from_millis(5), 4, 2)
            .unwrap();
        assert_eq!(hub2.tickets.lock().unwrap().len(), 4);

        let verify_at = t0 + Duration::from_millis(6);
        assert_eq!(hub2.consume_ticket_at(&issued[0].2, verify_at), None);
        for (uid, sid, tok) in &issued[1..] {
            assert_eq!(hub2.consume_ticket_at(tok, verify_at), Some((*uid, *sid)));
        }
        assert_eq!(
            hub2.consume_ticket_at(&new_tok, verify_at),
            Some((new_uid, new_sid))
        );
    }

    #[tokio::test]
    async fn ws_ticket_per_user_limit_evicts_expired_and_oldest_within_ceiling() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = WsHub::new(pool);

        let t0 = Instant::now();
        let (user_a, sess_a) = (Uuid::new_v4(), Uuid::new_v4());
        let (user_b, sess_b) = (Uuid::new_v4(), Uuid::new_v4());
        let (user_c, sess_c) = (Uuid::new_v4(), Uuid::new_v4());

        let t1 = hub
            .issue_ticket_with_limits(user_a, sess_a, t0, 5, 2)
            .unwrap();
        let t2 = hub
            .issue_ticket_with_limits(user_a, sess_a, t0 + Duration::from_secs(1), 5, 2)
            .unwrap();
        let tb = hub
            .issue_ticket_with_limits(user_b, sess_b, t0 + Duration::from_secs(1), 5, 2)
            .unwrap();

        // Third live ticket for user_a evicts only user_a's oldest ticket (t1).
        let t3 = hub
            .issue_ticket_with_limits(user_a, sess_a, t0 + Duration::from_secs(2), 5, 2)
            .unwrap();
        assert_eq!(hub.tickets.lock().unwrap().len(), 3);
        assert_eq!(
            hub.consume_ticket_at(&t1, t0 + Duration::from_secs(2)),
            None
        );

        // Issue a fresh ticket for user_c that stays live past t2/t3/tb expiration.
        let tc_issued_at = t0 + Duration::from_secs(WS_TICKET_TTL_SECS);
        let tc = hub
            .issue_ticket_with_limits(user_c, sess_c, tc_issued_at, 5, 2)
            .unwrap();

        // Once t2, t3, and tb have expired, issuing a new ticket for user_a prunes expired
        // entries first and keeps user_c's live ticket intact.
        let after_expiry = t0 + Duration::from_secs(WS_TICKET_TTL_SECS + 5);
        let t4 = hub
            .issue_ticket_with_limits(user_a, sess_a, after_expiry, 5, 2)
            .unwrap();
        assert_eq!(hub.tickets.lock().unwrap().len(), 2);
        assert_eq!(hub.consume_ticket_at(&t2, after_expiry), None);
        assert_eq!(hub.consume_ticket_at(&t3, after_expiry), None);
        assert_eq!(hub.consume_ticket_at(&tb, after_expiry), None);
        assert_eq!(
            hub.consume_ticket_at(&tc, after_expiry),
            Some((user_c, sess_c))
        );
        assert_eq!(
            hub.consume_ticket_at(&t4, after_expiry),
            Some((user_a, sess_a))
        );
    }

    #[tokio::test]
    async fn ws_ticket_consume_negative_cases_reuse_expired_and_unknown() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = WsHub::new(pool);

        let (user_id, session_id) = (Uuid::new_v4(), Uuid::new_v4());
        let ticket = hub.issue_ticket(user_id, session_id).unwrap();

        // Single-use: first consume succeeds, second returns None.
        assert_eq!(hub.consume_ticket(&ticket), Some((user_id, session_id)));
        assert_eq!(hub.consume_ticket(&ticket), None);

        // Unknown, empty, and overlong tickets return None.
        assert_eq!(hub.consume_ticket("nonexistent-ticket"), None);
        assert_eq!(hub.consume_ticket(""), None);
        assert_eq!(hub.consume_ticket(&"a".repeat(129)), None);

        // Expired ticket returns None and is removed from storage.
        let t0 = Instant::now();
        let expired_ticket = hub
            .issue_ticket_with_limits(
                user_id,
                session_id,
                t0,
                WS_TICKET_MAX_ENTRIES,
                WS_TICKET_MAX_PER_USER,
            )
            .unwrap();
        assert_eq!(
            hub.consume_ticket_at(
                &expired_ticket,
                t0 + Duration::from_secs(WS_TICKET_TTL_SECS + 1),
            ),
            None
        );
        assert!(hub.tickets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ws_legacy_client_without_cap_stays_text_and_rejects_binary() {
        use futures_util::{SinkExt, StreamExt};
        use std::net::SocketAddr;
        use tokio_tungstenite::tungstenite::Message as TMessage;

        assert_eq!(
            WsHubConfig::default().hello_timeout,
            Duration::from_secs(15)
        );

        // 1. Without ws_zstd_v1/v2, even large frames and replay batches stay Message::Text.
        let large_frame = ServerWsFrame::ChatUpdated {
            chat_id: Uuid::new_v4(),
            event_seq: 42,
            title: Some("A".repeat(512)),
        };
        let encoded =
            ws_codec::encode_server_frame(&large_frame, ws_codec::WsCompression::None).unwrap();
        assert!(matches!(encoded, Message::Text(_)));
        let replay = ws_codec::encode_server_replay_messages(
            &[large_frame.clone(), large_frame],
            ws_codec::WsCompression::None,
        )
        .unwrap();
        assert_eq!(replay.len(), 2);
        assert!(replay.iter().all(|m| matches!(m, Message::Text(_))));

        // 2. Sending a binary frame before Hello (or on a non-zstd connection) receives
        // a Text Error and closes the WebSocket.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://rudis:rudis@127.0.0.1:5432/rudis_test")
            .unwrap();
        let state = AppState::new(
            pool,
            crate::config::ServerConfig::for_test([7u8; 32], Vec::new()),
            Arc::new(crate::config::NoopLiveKitClient { healthy: true }),
            Arc::new(crate::config::NoopEventHub),
        )
        .unwrap();
        let listener = crate::bind_tcp_listener(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::build_router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/ws"))
            .await
            .unwrap();
        ws.send(TMessage::Binary(vec![0x01, 0x02, 0x03].into()))
            .await
            .unwrap();

        let first = ws.next().await.unwrap().unwrap();
        let TMessage::Text(err_text) = first else {
            panic!("expected Text error frame, got {first:?}");
        };
        let parsed: ServerWsFrame = serde_json::from_str(&err_text).unwrap();
        assert!(matches!(
            parsed,
            ServerWsFrame::Error {
                error: ApiError {
                    code: ErrorCode::BadRequest,
                    ..
                }
            }
        ));

        let next = ws.next().await;
        assert!(
            matches!(next, None | Some(Ok(TMessage::Close(_)))),
            "expected socket to close after binary frame, got {next:?}"
        );
        server.abort();
    }
}
