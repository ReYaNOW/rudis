//! Frozen Stage 1 WebSocket framing and per-chat sync models.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ApiError;
use crate::models::{CallSummaryDto, ChatDto, ChatMemberRole, MessageDto, UserSummaryDto};

/// Capability advertised by clients in [`ClientWsFrame::Hello`] that support
/// [`ServerWsFrame::UserUpdated`] frames.
pub const WS_CAP_USER_UPDATED: &str = "user_updated";

/// Capability advertised by clients in [`ClientWsFrame::Hello`] that support
/// [`ServerWsFrame::CallPeerTelemetry`] and [`ServerWsFrame::CallRemoteAudioControl`] frames.
pub const WS_CAP_CALL_TELEMETRY: &str = "call_telemetry";

/// Capability advertised by clients in [`ClientWsFrame::Hello`] that support
/// zstd-compressed binary WebSocket frames after [`ServerWsFrame::HelloAck`].
pub const WS_CAP_ZSTD_V1: &str = "ws_zstd_v1";

/// Capability advertised by clients in [`ClientWsFrame::Hello`] that support
/// dictionary-assisted zstd-compressed binary WebSocket frames (`ws_zstd_v2`)
/// after [`ServerWsFrame::HelloAck`].
pub const WS_CAP_ZSTD_V2: &str = "ws_zstd_v2";

/// Static raw-content zstd dictionary shared by `rudis-server` and `rudis-core`
/// for `ws_zstd_v2` WebSocket frame compression.
pub const WS_ZSTD_V2_DICT: &[u8] = include_bytes!("../assets/ws_zstd_v2.dict");

/// Frames sent by a client over `/api/v1/ws`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientWsFrame {
    /// Initial handshake authenticating with a single-use WS ticket and
    /// reporting the client's last known per-chat `event_seq` cursors.
    Hello {
        ticket: String,
        #[serde(default)]
        cursors: BTreeMap<Uuid, i64>,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    /// Ephemeral typing indicator for a chat.
    Typing { chat_id: Uuid },
    /// Application-level ping.
    Ping {
        #[serde(default)]
        seq: u64,
    },
    /// Ephemeral per-call telemetry reported by a joined participant.
    CallPeerTelemetry {
        call_id: Uuid,
        /// Measured local WebRTC RTT to SFU in milliseconds (`1..=60_000`, or `0` if unavailable).
        rtt_ms: u32,
        /// Current VAD threshold in tenths of dBFS (`-600..=-100`, i.e. `-60.0..=-10.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vad_threshold_db_tenths: Option<i16>,
        /// Current microphone input gain in permille (`0..=2000`, i.e. `0.0..=2.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mic_gain_permille: Option<u16>,
    },
}

/// Per-chat sync state returned in [`ServerWsFrame::HelloAck`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncSummary {
    pub chat_id: Uuid,
    pub last_event_seq: i64,
    pub last_msg_seq: i64,
    pub unread_count: u64,
    pub resync_required: bool,
}

/// Kind of membership mutation carried by [`ServerWsFrame::ChatMemberChanged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatMemberChangeKind {
    Added,
    Removed,
    Left,
    RoleChanged,
}

/// Frames sent by `rudis-server` over `/api/v1/ws`.
///
/// Persistent events carry `(chat_id, event_seq)` and are stored in `chat_events`.
/// Ephemeral events are delivered live only and are not persisted in `chat_events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerWsFrame {
    // -- Handshake / control / ephemeral --
    HelloAck {
        chats: Vec<ChatSyncSummary>,
        online_user_ids: Vec<Uuid>,
        active_calls: Vec<CallSummaryDto>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        negotiated_capabilities: Vec<String>,
    },
    Pong {
        seq: u64,
    },
    Error {
        error: ApiError,
    },

    // -- Persistent chat events (written to chat_events with monotonic event_seq) --
    MessageCreated {
        chat_id: Uuid,
        event_seq: i64,
        message: Box<MessageDto>,
    },
    MessageEdited {
        chat_id: Uuid,
        event_seq: i64,
        message_id: Uuid,
        body: String,
        edited_at: DateTime<Utc>,
    },
    MessageDeleted {
        chat_id: Uuid,
        event_seq: i64,
        message_id: Uuid,
        deleted_at: DateTime<Utc>,
    },
    ReactionAdded {
        chat_id: Uuid,
        event_seq: i64,
        message_id: Uuid,
        user_id: Uuid,
        emoji: String,
    },
    ReactionRemoved {
        chat_id: Uuid,
        event_seq: i64,
        message_id: Uuid,
        user_id: Uuid,
        emoji: String,
    },
    ChatUpdated {
        chat_id: Uuid,
        event_seq: i64,
        title: Option<String>,
    },
    ChatMemberChanged {
        chat_id: Uuid,
        event_seq: i64,
        user_id: Uuid,
        change: ChatMemberChangeKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<ChatMemberRole>,
    },

    // -- Ephemeral domain events --
    ChatCreated {
        chat: Box<ChatDto>,
    },
    ReadReceipt {
        chat_id: Uuid,
        last_read_seq: i64,
        unread_count: u64,
    },
    PresenceChanged {
        user_id: Uuid,
        online: bool,
        last_seen_at: Option<DateTime<Utc>>,
    },
    Typing {
        chat_id: Uuid,
        user_id: Uuid,
    },
    CallRinging {
        call: Box<CallSummaryDto>,
    },
    CallUpdated {
        call: Box<CallSummaryDto>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accepted_session_id: Option<Uuid>,
    },
    CallEnded {
        call_id: Uuid,
        chat_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_reason: Option<String>,
    },
    SessionRevoked {
        session_id: Uuid,
    },
    UserUpdated {
        user: UserSummaryDto,
    },
    /// Ephemeral per-call participant telemetry broadcast to joined participants.
    /// `vad_threshold_db_tenths` and `mic_gain_permille` are included only for server admins.
    CallPeerTelemetry {
        call_id: Uuid,
        user_id: Uuid,
        rtt_ms: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vad_threshold_db_tenths: Option<i16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mic_gain_permille: Option<u16>,
    },
    /// Ephemeral admin remote microphone sensitivity override for a joined call participant.
    CallRemoteAudioControl {
        call_id: Uuid,
        actor_user_id: Uuid,
        target_user_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vad_threshold_db_tenths: Option<i16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mic_gain_permille: Option<u16>,
    },
}

impl ServerWsFrame {
    /// Returns `Some((chat_id, event_seq))` for persistent chat events, or `None`
    /// for control and ephemeral frames.
    #[must_use]
    pub const fn persistent_event_cursor(&self) -> Option<(Uuid, i64)> {
        match *self {
            Self::MessageCreated {
                chat_id, event_seq, ..
            }
            | Self::MessageEdited {
                chat_id, event_seq, ..
            }
            | Self::MessageDeleted {
                chat_id, event_seq, ..
            }
            | Self::ReactionAdded {
                chat_id, event_seq, ..
            }
            | Self::ReactionRemoved {
                chat_id, event_seq, ..
            }
            | Self::ChatUpdated {
                chat_id, event_seq, ..
            }
            | Self::ChatMemberChanged {
                chat_id, event_seq, ..
            } => Some((chat_id, event_seq)),
            Self::HelloAck { .. }
            | Self::Pong { .. }
            | Self::Error { .. }
            | Self::ChatCreated { .. }
            | Self::ReadReceipt { .. }
            | Self::PresenceChanged { .. }
            | Self::Typing { .. }
            | Self::CallRinging { .. }
            | Self::CallUpdated { .. }
            | Self::CallEnded { .. }
            | Self::SessionRevoked { .. }
            | Self::UserUpdated { .. }
            | Self::CallPeerTelemetry { .. }
            | Self::CallRemoteAudioControl { .. } => None,
        }
    }
}
