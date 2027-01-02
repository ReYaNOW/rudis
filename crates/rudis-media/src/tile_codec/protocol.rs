//! Binary wire protocol for `rudis.screen_tile.v1` (`TileBatch` `0x01`, `TileAck` `0x02`,
//! `ScrollShift` `0x03`), RFC-1982 `u16` sequence comparison, and zip-bomb-safe decompression.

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
/// Packet type byte for `ScrollShift` (sender -> viewer, 12 bytes).
pub const PACKET_TYPE_SCROLL: u8 = 0x03;
/// Exact wire length of a [`ScrollShift`] packet.
pub const SCROLL_PACKET_LEN: usize = 12;
/// `TileBatch.flags` bit indicating the body after the 14-byte header is a single zstd frame.
pub const BATCH_FLAG_ZSTD_BODY: u8 = 0x01;
/// `TileAck.flags` bit indicating bits `0..7` carry the decoder's `applied_scroll_seq`.
pub const ACK_FLAG_HAS_SCROLL_SEQ: u8 = 0x80;
/// Bitmask for the 7-bit `applied_scroll_seq` stored in `TileAck.flags` (and `TileBatch.flags >> 1`).
pub const ACK_SCROLL_SEQ_MASK: u8 = 0x7F;
/// Hard ceiling on decompressed bytes for a single tile (`32 * 32 * 4 = 4096`).
pub const MAX_TILE_DECOMPRESSED_BYTES: usize = (TILE_SIZE as usize) * (TILE_SIZE as usize) * 4;
/// Hard ceiling on decompressed bytes for a zstd-compressed `TileBatch` body (`16 KiB`).
pub const MAX_BATCH_DECOMPRESSED_BYTES: usize = 16_384;
/// Exact uncompressed RGB8 byte size for a `32x32` tile.
pub const TILE_RGB_BYTES: usize = (TILE_SIZE as usize) * (TILE_SIZE as usize) * 3;
/// Exact payload length for [`TileCodecKind::SolidFill`] (`[r, g, b]`).
pub const SOLID_FILL_BYTES: usize = 3;
/// Submode byte for [`TileCodecKind::IndexedZstd`]: 2-color 4-bit AA-blend.
pub const INDEXED_SUBMODE_AA2: u8 = 0x00;
/// Submode byte for [`TileCodecKind::IndexedZstd`]: up to 16-color indexed palette.
pub const INDEXED_SUBMODE_PALETTE16: u8 = 0x01;
/// Packed 4-bit pixel data length for a `32x32` tile (`1024 / 2 = 512` bytes).
pub const INDEXED_PACKED_PIXELS_BYTES: usize = ((TILE_SIZE as usize) * (TILE_SIZE as usize)) / 2;
/// Exact decompressed payload length for `IndexedZstd` submode `0x00` (`1 + 6 + 512 = 519` bytes).
pub const INDEXED_AA2_RAW_BYTES: usize = 1 + 6 + INDEXED_PACKED_PIXELS_BYTES;
/// Maximum palette length for `IndexedZstd` submode `0x01`.
pub const MAX_INDEXED_PALETTE_LEN: usize = 16;
/// Packed 2-bit pixel data length for [`TileCodecKind::IndexedAa2Bit`] (`1024 / 4 = 256` bytes).
pub const INDEXED_AA2BIT_PACKED_BYTES: usize = ((TILE_SIZE as usize) * (TILE_SIZE as usize)) / 4;
/// Exact payload length for [`TileCodecKind::IndexedAa2Bit`] (`6 + 256 = 262` bytes).
pub const INDEXED_AA2BIT_BYTES: usize = 6 + INDEXED_AA2BIT_PACKED_BYTES;

pub(crate) const BATCH_HEADER_LEN: usize = 14;
pub(crate) const BATCH_ENTRY_HEADER_LEN: usize = 8;
pub(crate) const ACK_HEADER_LEN: usize = 10;
pub(crate) const ACK_ENTRY_LEN: usize = 5;
pub(crate) const MAX_ACK_ENTRIES_PER_PACKET: usize =
    (MAX_TILE_PACKET_SEND - ACK_HEADER_LEN) / ACK_ENTRY_LEN;
pub(crate) const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Compresses `data` using a reusable `zstd::bulk::Compressor` when available,
/// falling back to one-shot `zstd::bulk::compress` if the reusable context is absent.
pub(crate) fn compress_zstd_with(
    compressor: Option<&mut zstd::bulk::Compressor<'static>>,
    data: &[u8],
) -> Option<Vec<u8>> {
    match compressor {
        Some(c) => c.compress(data).ok(),
        None => zstd::bulk::compress(data, ZSTD_COMPRESSION_LEVEL).ok(),
    }
}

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
    /// Solid-color fill: 3 bytes `[r, g, b]` covering the entire tile.
    SolidFill = 3,
    /// `zstd`-compressed indexed/AA tile (submode `0x00` 2-color 4-bit AA, `0x01` <=16-color palette).
    IndexedZstd = 4,
    /// Uncompressed 2-color 2-bit AA tile (`[bg_rgb(3), fg_rgb(3), 256B packed 2-bit alphas]`),
    /// designed to be compressed at batch level via [`BATCH_FLAG_ZSTD_BODY`].
    IndexedAa2Bit = 5,
    /// Uncompressed <=16-color indexed palette tile (`[palette_len(1), palette_rgb(len*3),
    /// 512B packed 4-bit indices]`), designed to be compressed at batch level via
    /// [`BATCH_FLAG_ZSTD_BODY`] without per-tile zstd framing overhead.
    IndexedPalette16Raw = 6,
}

impl TileCodecKind {
    pub fn from_u8(v: u8) -> Result<Self, TileCodecError> {
        match v {
            1 => Ok(Self::ZstdRgb),
            2 => Ok(Self::Vp8Tile),
            3 => Ok(Self::SolidFill),
            4 => Ok(Self::IndexedZstd),
            5 => Ok(Self::IndexedAa2Bit),
            6 => Ok(Self::IndexedPalette16Raw),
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
        self.encode_with_compressor(None)
    }

    /// Serializes a `TileBatch` using an optional reusable `zstd::bulk::Compressor`.
    pub(crate) fn encode_with_compressor(
        &self,
        compressor: Option<&mut zstd::bulk::Compressor<'static>>,
    ) -> Result<Vec<u8>, TileCodecError> {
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

        let zstd_body = (self.flags & BATCH_FLAG_ZSTD_BODY) != 0;
        let max_raw_body = if zstd_body {
            MAX_BATCH_DECOMPRESSED_BYTES
        } else {
            MAX_TILE_PACKET_SEND - BATCH_HEADER_LEN
        };

        let mut body_len = 0usize;
        for entry in &self.entries {
            if entry.scale != 1 && entry.scale != 2 {
                return Err(TileCodecError::InvalidScale(entry.scale));
            }
            if entry.payload.is_empty() || entry.payload.len() > u16::MAX as usize {
                return Err(TileCodecError::InvalidPayload);
            }
            body_len = body_len
                .checked_add(BATCH_ENTRY_HEADER_LEN)
                .and_then(|n| n.checked_add(entry.payload.len()))
                .ok_or(TileCodecError::PacketTooLarge)?;
            if body_len > max_raw_body {
                return Err(TileCodecError::PacketTooLarge);
            }
        }

        let mut body = Vec::with_capacity(body_len);
        for entry in &self.entries {
            append_batch_entry(&mut body, entry);
        }

        let wire_body = if zstd_body {
            let compressed =
                compress_zstd_with(compressor, &body).ok_or(TileCodecError::EncodeFailed)?;
            if BATCH_HEADER_LEN + compressed.len() > MAX_TILE_PACKET_SEND {
                return Err(TileCodecError::PacketTooLarge);
            }
            compressed
        } else {
            body
        };

        let mut out = Vec::with_capacity(BATCH_HEADER_LEN + wire_body.len());
        write_batch_header(
            &mut out,
            self.stream_epoch,
            self.frame_w,
            self.frame_h,
            self.tile_size,
            self.flags,
            self.entries.len() as u8,
        );
        out.extend_from_slice(&wire_body);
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

        let decompressed;
        let body: &[u8] = if (flags & BATCH_FLAG_ZSTD_BODY) != 0 {
            decompressed = decompress_zstd_batch(&bytes[BATCH_HEADER_LEN..])?;
            &decompressed
        } else {
            &bytes[BATCH_HEADER_LEN..]
        };

        let mut offset = 0usize;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let entry_hdr_end = offset
                .checked_add(BATCH_ENTRY_HEADER_LEN)
                .ok_or(TileCodecError::Truncated)?;
            if entry_hdr_end > body.len() {
                return Err(TileCodecError::Truncated);
            }
            let tile_idx = u16::from_be_bytes([body[offset], body[offset + 1]]);
            let tile_ver = u16::from_be_bytes([body[offset + 2], body[offset + 3]]);
            let codec = TileCodecKind::from_u8(body[offset + 4])?;
            let scale = body[offset + 5];
            if scale != 1 && scale != 2 {
                return Err(TileCodecError::InvalidScale(scale));
            }
            if u32::from(tile_idx) >= total_tiles {
                return Err(TileCodecError::TileOutOfBounds);
            }
            let payload_len = u16::from_be_bytes([body[offset + 6], body[offset + 7]]) as usize;
            if payload_len == 0 {
                return Err(TileCodecError::InvalidPayload);
            }
            let payload_end = entry_hdr_end
                .checked_add(payload_len)
                .ok_or(TileCodecError::Truncated)?;
            if payload_end > body.len() {
                return Err(TileCodecError::Truncated);
            }
            entries.push(TileEntry {
                tile_idx,
                tile_ver,
                codec,
                scale,
                payload: body[entry_hdr_end..payload_end].to_vec(),
            });
            offset = payload_end;
        }

        if offset != body.len() {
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

pub(crate) fn write_batch_header(
    out: &mut Vec<u8>,
    stream_epoch: u32,
    frame_w: u16,
    frame_h: u16,
    tile_size: u8,
    flags: u8,
    count: u8,
) {
    out.extend_from_slice(&TILE_MAGIC);
    out.push(PACKET_TYPE_BATCH);
    out.extend_from_slice(&stream_epoch.to_be_bytes());
    out.extend_from_slice(&frame_w.to_be_bytes());
    out.extend_from_slice(&frame_h.to_be_bytes());
    out.push(tile_size);
    out.push(flags);
    out.push(count);
}

pub(crate) fn append_batch_entry(out: &mut Vec<u8>, entry: &TileEntry) {
    out.extend_from_slice(&entry.tile_idx.to_be_bytes());
    out.extend_from_slice(&entry.tile_ver.to_be_bytes());
    out.push(entry.codec as u8);
    out.push(entry.scale);
    out.extend_from_slice(&(entry.payload.len() as u16).to_be_bytes());
    out.extend_from_slice(&entry.payload);
}

/// 12-byte vertical scroll shift command (`0x03`, sender -> viewer).
///
/// Wire layout (big-endian): `magic[2] | 0x03 | stream_epoch:u32 | dy:i16 | flags:u8 | reserved:u16`.
/// `dy` is the destination pixel displacement: a row at `y` moves to `y + dy`
/// (e.g. scrolling down a page moves content up -> negative `dy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollShift {
    pub stream_epoch: u32,
    pub dy: i16,
    pub flags: u8,
    pub reserved: u16,
}

impl ScrollShift {
    /// Serializes a 12-byte `ScrollShift` packet.
    pub fn encode(&self) -> Result<Vec<u8>, TileCodecError> {
        if self.stream_epoch == 0 {
            return Err(TileCodecError::InvalidEpoch);
        }
        if self.dy == 0 {
            return Err(TileCodecError::InvalidPayload);
        }
        let mut out = Vec::with_capacity(SCROLL_PACKET_LEN);
        out.extend_from_slice(&TILE_MAGIC);
        out.push(PACKET_TYPE_SCROLL);
        out.extend_from_slice(&self.stream_epoch.to_be_bytes());
        out.extend_from_slice(&self.dy.to_be_bytes());
        out.push(self.flags);
        out.extend_from_slice(&self.reserved.to_be_bytes());
        Ok(out)
    }

    /// Parses and validates a 12-byte `ScrollShift` packet.
    pub fn decode(bytes: &[u8]) -> Result<Self, TileCodecError> {
        if bytes.len() > MAX_TILE_PACKET_RECV {
            return Err(TileCodecError::PacketTooLarge);
        }
        if bytes.len() < SCROLL_PACKET_LEN {
            return Err(TileCodecError::Truncated);
        }
        if bytes.len() > SCROLL_PACKET_LEN {
            return Err(TileCodecError::InvalidPayload);
        }
        if bytes[0..2] != TILE_MAGIC {
            return Err(TileCodecError::InvalidMagic);
        }
        if bytes[2] != PACKET_TYPE_SCROLL {
            return Err(TileCodecError::InvalidPacketType(bytes[2]));
        }
        let stream_epoch = u32::from_be_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
        if stream_epoch == 0 {
            return Err(TileCodecError::InvalidEpoch);
        }
        let dy = i16::from_be_bytes([bytes[7], bytes[8]]);
        if dy == 0 {
            return Err(TileCodecError::InvalidPayload);
        }
        let flags = bytes[9];
        let reserved = u16::from_be_bytes([bytes[10], bytes[11]]);
        Ok(Self {
            stream_epoch,
            dy,
            flags,
            reserved,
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
    decompress_zstd_bounded(payload, 12, MAX_TILE_DECOMPRESSED_BYTES, TILE_RGB_BYTES)
}

/// Zip-bomb-safe zstd decompression for a `TileBatch` body (`BATCH_FLAG_ZSTD_BODY`).
///
/// Caps the zstd decompression window at `2^14 = 16_384` bytes (`MAX_BATCH_DECOMPRESSED_BYTES`)
/// via `window_log_max(14)` before reading, and rejects any payload decompressing beyond
/// `MAX_BATCH_DECOMPRESSED_BYTES`.
pub fn decompress_zstd_batch(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    let init_cap = payload
        .len()
        .saturating_mul(2)
        .min(MAX_BATCH_DECOMPRESSED_BYTES);
    decompress_zstd_bounded(payload, 14, MAX_BATCH_DECOMPRESSED_BYTES, init_cap)
}

fn decompress_zstd_bounded(
    payload: &[u8],
    window_log_max: u32,
    max_bytes: usize,
    init_cap: usize,
) -> Result<Vec<u8>, TileCodecError> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(payload)
        .map_err(|_| TileCodecError::InvalidPayload)?;
    decoder
        .window_log_max(window_log_max)
        .map_err(|_| TileCodecError::InvalidPayload)?;
    let mut limited = decoder.take((max_bytes + 1) as u64);
    let mut out = Vec::with_capacity(init_cap);
    if let Err(err) = limited.read_to_end(&mut out) {
        if err.to_string().contains("too much memory") {
            return Err(TileCodecError::ZipBomb);
        }
        return Err(TileCodecError::InvalidPayload);
    }
    if out.len() > max_bytes {
        return Err(TileCodecError::ZipBomb);
    }
    Ok(out)
}

pub(crate) struct BatchPackState {
    pub(crate) raw_body: Vec<u8>,
    pub(crate) last_compressed: Option<Vec<u8>>,
    pub(crate) last_compressed_raw_len: usize,
}

impl BatchPackState {
    pub(crate) fn new() -> Self {
        Self {
            raw_body: Vec::new(),
            last_compressed: None,
            last_compressed_raw_len: 0,
        }
    }

    pub(crate) fn estimated_wire_len(&self) -> usize {
        let body_est = match &self.last_compressed {
            Some(comp) => comp.len().saturating_add(
                self.raw_body
                    .len()
                    .saturating_sub(self.last_compressed_raw_len),
            ),
            None => self.raw_body.len(),
        };
        BATCH_HEADER_LEN.saturating_add(body_est)
    }

    /// Tentatively appends `entry` to `raw_body`, checking whether the resulting batch fits
    /// within `budget_limit` either uncompressed or compressed as one zstd frame
    /// (`BATCH_FLAG_ZSTD_BODY`). Avoids O(N^2) per-tile recompression by deferring
    /// `zstd::bulk::compress` while uncompressed or guaranteed within the remaining
    /// compressed headroom.
    pub(crate) fn try_append(
        &mut self,
        entry: &TileEntry,
        budget_limit: usize,
        use_zstd: bool,
        compressor: Option<&mut zstd::bulk::Compressor<'static>>,
    ) -> bool {
        const ZSTD_HEADROOM_MARGIN: usize = 64;
        let entry_len = BATCH_ENTRY_HEADER_LEN + entry.payload.len();
        let max_raw = if use_zstd {
            MAX_BATCH_DECOMPRESSED_BYTES
        } else {
            budget_limit.saturating_sub(BATCH_HEADER_LEN)
        };
        if self.raw_body.len().saturating_add(entry_len) > max_raw {
            return false;
        }

        let prev_len = self.raw_body.len();
        append_batch_entry(&mut self.raw_body, entry);

        if BATCH_HEADER_LEN + self.raw_body.len() <= budget_limit {
            self.last_compressed = None;
            self.last_compressed_raw_len = 0;
            return true;
        }

        if !use_zstd {
            self.raw_body.truncate(prev_len);
            return false;
        }

        if let Some(ref comp) = self.last_compressed {
            let delta_raw = self
                .raw_body
                .len()
                .saturating_sub(self.last_compressed_raw_len);
            if BATCH_HEADER_LEN
                .saturating_add(comp.len())
                .saturating_add(delta_raw)
                .saturating_add(ZSTD_HEADROOM_MARGIN)
                <= budget_limit
            {
                return true;
            }
        }

        if let Some(comp) = compress_zstd_with(compressor, &self.raw_body)
            && BATCH_HEADER_LEN + comp.len() <= budget_limit
        {
            self.last_compressed_raw_len = self.raw_body.len();
            self.last_compressed = Some(comp);
            return true;
        }

        self.raw_body.truncate(prev_len);
        false
    }
}
