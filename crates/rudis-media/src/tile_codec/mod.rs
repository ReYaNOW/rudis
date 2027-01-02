//! 32x32 tile-based screen-share codec for 12-15 KB/s low-bandwidth mode.
//!
//! Designed around:
//! - Zero overhead on normal networks (`TileEncoder::push_frame_rgba` is a no-op with 0 subscribers).
//! - Hybrid per-tile compression choosing `min(ZstdRgb, Vp8Tile)` (VP8 `Rgb8` with 20B RIFF header stripped).
//! - `64x64` supertiles (`scale = 2`) under heavy motion (`> 35%` dirty tiles) with `is_full_res`
//!   refinement once motion settles.
//! - RFC-1982 `u16` sequence comparison, 3s keepalive ACKs, 10s subscriber expiry, and monotonic
//!   `stream_epoch`.
//! - Speech-adaptive token-bucket pacer (`38-45 kbps` during speech, `55-65 kbps` during silence).

mod codecs;
pub mod decoder;
pub mod encoder;
mod frame_ops;
pub mod protocol;
#[cfg(test)]
mod tests;

pub use decoder::{DecodedCanvasView, TileDecoder};
pub use encoder::{SpeechBudgetState, TileEncoder, TileSubscriberParams};
pub use protocol::{
    BATCH_FLAG_ZSTD_BODY, MAX_BATCH_DECOMPRESSED_BYTES, MAX_TILE_DECOMPRESSED_BYTES,
    PACKET_TYPE_ACK, PACKET_TYPE_BATCH, PACKET_TYPE_SCROLL, SCROLL_PACKET_LEN, ScrollShift,
    TILE_MAGIC, TileAck, TileAckEntry, TileBatch, TileCodecError, TileCodecKind, TileEntry, seq_ge,
    seq_gt, seq_lt,
};

/// Tile edge length in pixels.
pub const TILE_SIZE: u32 = 32;
/// Maximum outgoing UDP/DataChannel packet size in bytes (MTU-safe).
pub const MAX_TILE_PACKET_SEND: usize = 1200;
/// Maximum accepted incoming packet size in bytes.
pub const MAX_TILE_PACKET_RECV: usize = 1400;
/// Maximum concurrent low-bandwidth subscribers sharing one encoder.
pub const MAX_SUBSCRIBERS: usize = 8;

/// Clamping bounds for subscriber requests (`WantScreenTiles`).
pub const MIN_SUBSCRIBER_W: u16 = 160;
pub const MAX_SUBSCRIBER_W: u16 = 1920;
pub const MIN_SUBSCRIBER_H: u16 = 90;
pub const MAX_SUBSCRIBER_H: u16 = 1080;
pub const MIN_BUDGET_KBPS: u16 = 20;
pub const MAX_BUDGET_KBPS: u16 = 120;
