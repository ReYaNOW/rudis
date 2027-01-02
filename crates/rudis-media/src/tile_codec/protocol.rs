//! Binary wire protocol for `rudis.screen_tile.v1` (`TileBatch` `0x01`, `TileAck` `0x02`),
//! RFC-1982 `u16` sequence comparison, and zip-bomb-safe decompression.

use std::fmt;
use std::io::Read;

use super::{
    MAX_SUBSCRIBER_H, MAX_SUBSCRIBER_W, MAX_TILE_PACKET_RECV, MAX_TILE_PACKET_SEND, TILE_SIZE,
};

/// Packet magic bytes `"RT"`.
pub const TILE_MAGIC: [u8; 2] = [0x52, 0x54];
/// Packet type byte for `TileBatch` (sender -> viewer).
pub const PACKET_TYPE_BATCH: u8 = 0x01;
/// Packet type byte for `TileAck` (viewer -> sender).
pub const PACKET_TYPE_ACK: u8 = 0x02;
/// Hard ceiling on decompressed bytes for a single tile (`32 * 32 * 4 = 4096`).
pub const MAX_TILE_DECOMPRESSED_BYTES: usize = (TILE_SIZE as usize) * (TILE_SIZE as usize) * 4;
/// Exact uncompressed RGB8 byte size for a `32x32` tile.
pub const TILE_RGB_BYTES: usize = (TILE_SIZE as usize) * (TILE_SIZE as usize) * 3;

pub(crate) const BATCH_HEADER_LEN: usize = 14;
pub(crate) const BATCH_ENTRY_HEADER_LEN: usize = 8;
pub(crate) const ACK_HEADER_LEN: usize = 10;
pub(crate) const ACK_ENTRY_LEN: usize = 5;
pub(crate) const MAX_ACK_ENTRIES_PER_PACKET: usize =
    (MAX_TILE_PACKET_SEND - ACK_HEADER_LEN) / ACK_ENTRY_LEN;

/// Errors returned by tile codec parsing, encoding, and decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TileCodecError {
    PacketTooLarge,
    Truncated,
    InvalidMagic,
    InvalidPacketType(u8),
    InvalidEpoch,
    StaleEpoch,
    InvalidGeometry,
    InvalidTileSize(u8),
    InvalidCodec(u8),
    InvalidScale(u8),
    InvalidResFlag(u8),
    TileOutOfBounds,
    ZipBomb,
    InvalidPayload,
    EncodeFailed,
}

impl fmt::Display for TileCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PacketTooLarge => write!(f, "tile packet exceeds size limit"),
            Self::Truncated => write!(f, "tile packet truncated"),
            Self::InvalidMagic => write!(f, "invalid tile packet magic"),
            Self::InvalidPacketType(t) => write!(f, "invalid tile packet type {t:#04x}"),
            Self::InvalidEpoch => write!(f, "invalid stream_epoch"),
            Self::StaleEpoch => write!(f, "stale stream_epoch"),
            Self::InvalidGeometry => write!(f, "invalid tile frame geometry"),
            Self::InvalidTileSize(s) => write!(f, "invalid tile_size {s}"),
            Self::InvalidCodec(c) => write!(f, "invalid tile codec {c}"),
            Self::InvalidScale(s) => write!(f, "invalid tile scale {s}"),
            Self::InvalidResFlag(r) => write!(f, "invalid ack res_flag {r}"),
            Self::TileOutOfBounds => write!(f, "tile_idx out of bounds"),
            Self::ZipBomb => write!(f, "tile payload exceeded decompressed byte limit"),
            Self::InvalidPayload => write!(f, "invalid or corrupt tile payload"),
            Self::EncodeFailed => write!(f, "tile encoding failed"),
        }
    }
}

impl std::error::Error for TileCodecError {}

/// Per-tile wire compression codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TileCodecKind {
    /// Lossless `zstd`-compressed `32x32` RGB8 block.
    ZstdRgb = 1,
    /// Lossy VP8 bitstream (`ColorType::Rgb8`) with 20-byte RIFF/WebP header stripped.
    Vp8Tile = 2,
}

impl TileCodecKind {
    pub fn from_u8(v: u8) -> Result<Self, TileCodecError> {
        match v {
            1 => Ok(Self::ZstdRgb),
            2 => Ok(Self::Vp8Tile),
            other => Err(TileCodecError::InvalidCodec(other)),
        }
    }
}

/// Single encoded tile inside a [`TileBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileEntry {
    pub tile_idx: u16,
    pub tile_ver: u16,
    pub codec: TileCodecKind,
    /// `1` = native `32x32`, `2` = `64x64` supertile downscaled to `32x32`.
    pub scale: u8,
    pub payload: Vec<u8>,
}

/// Sender -> viewer batch of encoded tiles (`0x01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileBatch {
    pub stream_epoch: u32,
    pub frame_w: u16,
    pub frame_h: u16,
    pub tile_size: u8,
    pub flags: u8,
    pub entries: Vec<TileEntry>,
}

impl TileBatch {
    /// Serializes a `TileBatch`, enforcing `<= MAX_TILE_PACKET_SEND` (1200 bytes).
    pub fn encode(&self) -> Result<Vec<u8>, TileCodecError> {
        if self.stream_epoch == 0 {
            return Err(TileCodecError::InvalidEpoch);
        }
        if self.frame_w == 0
            || self.frame_w > MAX_SUBSCRIBER_W
            || self.frame_h == 0
            || self.frame_h > MAX_SUBSCRIBER_H
        {
            return Err(TileCodecError::InvalidGeometry);
        }
        if self.tile_size != TILE_SIZE as u8 {
            return Err(TileCodecError::InvalidTileSize(self.tile_size));
        }
        if self.entries.len() > u8::MAX as usize {
            return Err(TileCodecError::PacketTooLarge);
        }

        let mut total_len = BATCH_HEADER_LEN;
        for entry in &self.entries {
            if entry.scale != 1 && entry.scale != 2 {
                return Err(TileCodecError::InvalidScale(entry.scale));
            }
            if entry.payload.is_empty() || entry.payload.len() > u16::MAX as usize {
                return Err(TileCodecError::InvalidPayload);
            }
            total_len = total_len
                .checked_add(BATCH_ENTRY_HEADER_LEN)
                .and_then(|n| n.checked_add(entry.payload.len()))
                .ok_or(TileCodecError::PacketTooLarge)?;
            if total_len > MAX_TILE_PACKET_SEND {
                return Err(TileCodecError::PacketTooLarge);
            }
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&TILE_MAGIC);
        out.push(PACKET_TYPE_BATCH);
        out.extend_from_slice(&self.stream_epoch.to_be_bytes());
        out.extend_from_slice(&self.frame_w.to_be_bytes());
        out.extend_from_slice(&self.frame_h.to_be_bytes());
        out.push(self.tile_size);
        out.push(self.flags);
        out.push(self.entries.len() as u8);

        for entry in &self.entries {
            out.extend_from_slice(&entry.tile_idx.to_be_bytes());
            out.extend_from_slice(&entry.tile_ver.to_be_bytes());
            out.push(entry.codec as u8);
            out.push(entry.scale);
            out.extend_from_slice(&(entry.payload.len() as u16).to_be_bytes());
            out.extend_from_slice(&entry.payload);
        }

        Ok(out)
    }

    /// Parses and validates a `TileBatch` packet (`<= MAX_TILE_PACKET_RECV`).
    pub fn decode(bytes: &[u8]) -> Result<Self, TileCodecError> {
        if bytes.len() > MAX_TILE_PACKET_RECV {
            return Err(TileCodecError::PacketTooLarge);
        }
        if bytes.len() < BATCH_HEADER_LEN {
            return Err(TileCodecError::Truncated);
        }
        if bytes[0..2] != TILE_MAGIC {
            return Err(TileCodecError::InvalidMagic);
        }
        if bytes[2] != PACKET_TYPE_BATCH {
            return Err(TileCodecError::InvalidPacketType(bytes[2]));
        }

        let stream_epoch = u32::from_be_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
        if stream_epoch == 0 {
            return Err(TileCodecError::InvalidEpoch);
        }
        let frame_w = u16::from_be_bytes([bytes[7], bytes[8]]);
        let frame_h = u16::from_be_bytes([bytes[9], bytes[10]]);
        if frame_w == 0 || frame_w > MAX_SUBSCRIBER_W || frame_h == 0 || frame_h > MAX_SUBSCRIBER_H
        {
            return Err(TileCodecError::InvalidGeometry);
        }
        let tile_size = bytes[11];
        if tile_size != TILE_SIZE as u8 {
            return Err(TileCodecError::InvalidTileSize(tile_size));
        }
        let flags = bytes[12];
        let count = bytes[13] as usize;

        let cols = u32::from(frame_w).div_ceil(TILE_SIZE);
        let rows = u32::from(frame_h).div_ceil(TILE_SIZE);
        let total_tiles = cols.saturating_mul(rows);

        let mut offset = BATCH_HEADER_LEN;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let entry_hdr_end = offset
                .checked_add(BATCH_ENTRY_HEADER_LEN)
                .ok_or(TileCodecError::Truncated)?;
            if entry_hdr_end > bytes.len() {
                return Err(TileCodecError::Truncated);
            }
            let tile_idx = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
            let tile_ver = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
            let codec = TileCodecKind::from_u8(bytes[offset + 4])?;
            let scale = bytes[offset + 5];
            if scale != 1 && scale != 2 {
                return Err(TileCodecError::InvalidScale(scale));
            }
            if u32::from(tile_idx) >= total_tiles {
                return Err(TileCodecError::TileOutOfBounds);
            }
            let payload_len = u16::from_be_bytes([bytes[offset + 6], bytes[offset + 7]]) as usize;
            if payload_len == 0 {
                return Err(TileCodecError::InvalidPayload);
            }
            let payload_end = entry_hdr_end
                .checked_add(payload_len)
                .ok_or(TileCodecError::Truncated)?;
            if payload_end > bytes.len() {
                return Err(TileCodecError::Truncated);
            }
            entries.push(TileEntry {
                tile_idx,
                tile_ver,
                codec,
                scale,
                payload: bytes[entry_hdr_end..payload_end].to_vec(),
            });
            offset = payload_end;
        }

        if offset != bytes.len() {
            return Err(TileCodecError::InvalidPayload);
        }

        Ok(Self {
            stream_epoch,
            frame_w,
            frame_h,
            tile_size,
            flags,
            entries,
        })
    }
}

/// Single tile acknowledgement inside a [`TileAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileAckEntry {
    pub tile_idx: u16,
    pub tile_ver: u16,
    /// `0` = coarse (`scale = 2`), `1` = full resolution (`scale = 1`).
    pub res_flag: u8,
}

/// Viewer -> sender acknowledgement / keepalive packet (`0x02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileAck {
    pub stream_epoch: u32,
    pub flags: u8,
    pub entries: Vec<TileAckEntry>,
}

impl TileAck {
    /// Serializes a `TileAck`, enforcing `<= MAX_TILE_PACKET_SEND` (1200 bytes).
    pub fn encode(&self) -> Result<Vec<u8>, TileCodecError> {
        if self.stream_epoch == 0 && !self.entries.is_empty() {
            return Err(TileCodecError::InvalidEpoch);
        }
        if self.entries.len() > MAX_ACK_ENTRIES_PER_PACKET {
            return Err(TileCodecError::PacketTooLarge);
        }
        let total_len = ACK_HEADER_LEN + self.entries.len() * ACK_ENTRY_LEN;
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&TILE_MAGIC);
        out.push(PACKET_TYPE_ACK);
        out.extend_from_slice(&self.stream_epoch.to_be_bytes());
        out.push(self.flags);
        out.extend_from_slice(&(self.entries.len() as u16).to_be_bytes());

        for entry in &self.entries {
            if entry.res_flag > 1 {
                return Err(TileCodecError::InvalidResFlag(entry.res_flag));
            }
            out.extend_from_slice(&entry.tile_idx.to_be_bytes());
            out.extend_from_slice(&entry.tile_ver.to_be_bytes());
            out.push(entry.res_flag);
        }
        Ok(out)
    }

    /// Parses and validates a `TileAck` packet (`<= MAX_TILE_PACKET_RECV`).
    pub fn decode(bytes: &[u8]) -> Result<Self, TileCodecError> {
        if bytes.len() > MAX_TILE_PACKET_RECV {
            return Err(TileCodecError::PacketTooLarge);
        }
        if bytes.len() < ACK_HEADER_LEN {
            return Err(TileCodecError::Truncated);
        }
        if bytes[0..2] != TILE_MAGIC {
            return Err(TileCodecError::InvalidMagic);
        }
        if bytes[2] != PACKET_TYPE_ACK {
            return Err(TileCodecError::InvalidPacketType(bytes[2]));
        }

        let stream_epoch = u32::from_be_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
        let flags = bytes[7];
        let ack_count = u16::from_be_bytes([bytes[8], bytes[9]]) as usize;
        if stream_epoch == 0 && ack_count > 0 {
            return Err(TileCodecError::InvalidEpoch);
        }

        let expected_len = ACK_HEADER_LEN
            .checked_add(ack_count.saturating_mul(ACK_ENTRY_LEN))
            .ok_or(TileCodecError::Truncated)?;
        if expected_len != bytes.len() {
            return Err(TileCodecError::Truncated);
        }

        let mut entries = Vec::with_capacity(ack_count);
        let mut offset = ACK_HEADER_LEN;
        for _ in 0..ack_count {
            let tile_idx = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
            let tile_ver = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
            let res_flag = bytes[offset + 4];
            if res_flag > 1 {
                return Err(TileCodecError::InvalidResFlag(res_flag));
            }
            entries.push(TileAckEntry {
                tile_idx,
                tile_ver,
                res_flag,
            });
            offset += ACK_ENTRY_LEN;
        }

        Ok(Self {
            stream_epoch,
            flags,
            entries,
        })
    }
}

/// RFC-1982 serial number comparison: returns `true` iff `a` is strictly newer than `b` in `u16`.
#[inline]
pub const fn seq_gt(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

/// RFC-1982 serial number comparison: returns `true` iff `a >= b` in `u16`.
#[inline]
pub const fn seq_ge(a: u16, b: u16) -> bool {
    a == b || seq_gt(a, b)
}

/// RFC-1982 serial number comparison: returns `true` iff `a` is strictly older than `b` in `u16`.
#[inline]
pub const fn seq_lt(a: u16, b: u16) -> bool {
    seq_gt(b, a)
}

/// Zip-bomb-safe zstd decompression for a single tile payload.
///
/// Caps the zstd decompression window at `2^12 = 4096` bytes (`MAX_TILE_DECOMPRESSED_BYTES`)
/// via `window_log_max(12)` before reading, and uses `Read::take(MAX_TILE_DECOMPRESSED_BYTES + 1)`
/// so any payload decompressing beyond `32 * 32 * 4` bytes is rejected immediately without
/// unbounded allocation.
pub fn decompress_zstd_tile(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(payload)
        .map_err(|_| TileCodecError::InvalidPayload)?;
    decoder
        .window_log_max(12)
        .map_err(|_| TileCodecError::InvalidPayload)?;
    let mut limited = decoder.take((MAX_TILE_DECOMPRESSED_BYTES + 1) as u64);
    let mut out = Vec::with_capacity(TILE_RGB_BYTES);
    if let Err(err) = limited.read_to_end(&mut out) {
        if err.to_string().contains("too much memory") {
            return Err(TileCodecError::ZipBomb);
        }
        return Err(TileCodecError::InvalidPayload);
    }
    if out.len() > MAX_TILE_DECOMPRESSED_BYTES {
        return Err(TileCodecError::ZipBomb);
    }
    Ok(out)
}
