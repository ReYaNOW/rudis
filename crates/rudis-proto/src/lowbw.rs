//! Low-bandwidth (`Survival`) LiveKit DataChannel signaling protocol types.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::EffectiveNetworkMode;

/// Reliable LiveKit DataChannel topic for low-bandwidth control messages.
pub const LOWBW_DATA_TOPIC: &str = "rudis.lowbw.v1";

/// Lossy LiveKit DataChannel topic for binary tiled screen-share packets and ACKs.
pub const SCREEN_TILE_DATA_TOPIC: &str = "rudis.screen_tile.v1";

/// Control messages exchanged over [`LOWBW_DATA_TOPIC`] (`rudis.lowbw.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LowBwControlMessage {
    /// Announces the sender's current effective network mode and video budget.
    PeerModeAnnounce {
        mode: EffectiveNetworkMode,
        max_video_kbps: u16,
    },
    /// Requests a tiled diff screen-share stream from `target_user_id`.
    WantScreenTiles {
        target_user_id: Uuid,
        max_w: u16,
        max_h: u16,
        budget_kbps: u16,
    },
    /// Stops an active tiled diff screen-share stream from `target_user_id`.
    StopScreenTiles { target_user_id: Uuid },
}
