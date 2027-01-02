//! Wire codec for `ws_zstd_v1` and `ws_zstd_v2` compressed WebSocket frames and replay batching.
//!
//! Frame format (only negotiated *after* `Hello` / `HelloAck` exchange, which
//! always uses `Message::Text`):
//! - `Message::Text`: plain JSON frame (always used when compression is `None`,
//!   for `HelloAck`, when the serialized single frame is below the mode's
//!   threshold, or in `ws_zstd_v2` when `compressed.len() + 1 >= json.len()`).
//! - `Message::Binary([0x01, zstd...])`: single JSON frame compressed at level 3
//!   with `WindowLog <= 17` (and static `WS_ZSTD_V2_DICT` under `ws_zstd_v2`).
//! - `Message::Binary([0x02, zstd...])`: replay batch JSON array
//!   (`Vec<ServerWsFrame>`) accumulated up to `16 KiB` uncompressed JSON.
//!   A single frame exceeding `16 KiB` is never dropped and is emitted
//!   immediately as a single frame.

use std::io::{Read, Write};
use std::sync::OnceLock;

use axum::extract::ws::Message;
use rudis_proto::ws::WS_ZSTD_V2_DICT;
use rudis_proto::{ClientWsFrame, ServerWsFrame};

/// Binary prefix for a single zstd-compressed JSON WebSocket frame.
pub const WS_ZSTD_PREFIX_SINGLE: u8 = 0x01;
/// Binary prefix for a zstd-compressed JSON array batch (`Vec<ServerWsFrame>`).
pub const WS_ZSTD_PREFIX_BATCH: u8 = 0x02;
/// Zstd compression level for `ws_zstd_v1` and `ws_zstd_v2`.
pub const WS_ZSTD_LEVEL: i32 = 3;
/// Maximum zstd window log (`2^17 = 128 KiB`) for both encoder and decoder.
pub const WS_ZSTD_WINDOW_LOG: u32 = 17;
/// Minimum serialized JSON byte length to apply zstd compression under `ws_zstd_v1`.
pub const WS_ZSTD_MIN_COMPRESS_BYTES: usize = 128;
/// Minimum serialized JSON byte length to attempt zstd compression under `ws_zstd_v2`.
pub const WS_ZSTD_V2_MIN_COMPRESS_BYTES: usize = 64;
/// Maximum uncompressed JSON size of a single `0x02` replay batch (`16 KiB`).
pub const WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES: usize = 16 * 1024;
/// Hard ceiling on decompressed payload size (`1 MiB`) to defeat zip bombs.
pub const MAX_WS_DECOMPRESSED_BYTES: usize = 1_048_576;
/// Server-side WebSocket maximum message size (`256 KiB`).
pub const WS_SERVER_MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// Server-side WebSocket maximum frame size (`256 KiB`).
pub const WS_SERVER_MAX_FRAME_BYTES: usize = 256 * 1024;

/// Negotiated WebSocket wire compression mode for a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WsCompression {
    #[default]
    None,
    ZstdV1,
    ZstdV2,
}

impl WsCompression {
    /// Returns `true` when binary zstd frames (`0x01`/`0x02`) are enabled.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Minimum serialized JSON byte length to attempt compression on a single frame.
    #[must_use]
    pub const fn min_compress_bytes(self) -> usize {
        match self {
            Self::None => usize::MAX,
            Self::ZstdV1 => WS_ZSTD_MIN_COMPRESS_BYTES,
            Self::ZstdV2 => WS_ZSTD_V2_MIN_COMPRESS_BYTES,
        }
    }
}

static ZSTD_V2_ENCODER_DICT: OnceLock<zstd::dict::EncoderDictionary<'static>> = OnceLock::new();
static ZSTD_V2_DECODER_DICT: OnceLock<zstd::dict::DecoderDictionary<'static>> = OnceLock::new();

fn encoder_dict_v2() -> &'static zstd::dict::EncoderDictionary<'static> {
    ZSTD_V2_ENCODER_DICT
        .get_or_init(|| zstd::dict::EncoderDictionary::copy(WS_ZSTD_V2_DICT, WS_ZSTD_LEVEL))
}

fn decoder_dict_v2() -> &'static zstd::dict::DecoderDictionary<'static> {
    ZSTD_V2_DECODER_DICT.get_or_init(|| zstd::dict::DecoderDictionary::copy(WS_ZSTD_V2_DICT))
}

/// Errors returned while encoding or decoding compressed WebSocket payloads.
#[derive(Debug, thiserror::Error)]
pub enum WsCodecError {
    #[error("empty binary websocket frame")]
    EmptyPayload,
    #[error("unknown binary websocket prefix: 0x{0:02x}")]
    UnknownPrefix(u8),
    #[error("decompressed websocket frame exceeds {MAX_WS_DECOMPRESSED_BYTES} bytes")]
    DecompressedTooLarge,
    #[error("zstd compression failed: {0}")]
    Compress(#[source] std::io::Error),
    #[error("zstd decompression failed: {0}")]
    Decompress(#[source] std::io::Error),
    #[error("websocket payload is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

fn map_zstd_decompress_err(code: usize) -> WsCodecError {
    WsCodecError::Decompress(std::io::Error::other(zstd::zstd_safe::get_error_name(code)))
}

fn read_bounded_decoder<R: Read>(decoder: R) -> Result<Vec<u8>, WsCodecError> {
    let mut out = Vec::new();
    let limit = u64::try_from(MAX_WS_DECOMPRESSED_BYTES)
        .unwrap_or(1_048_576)
        .saturating_add(1);
    let mut limited = decoder.take(limit);
    limited
        .read_to_end(&mut out)
        .map_err(WsCodecError::Decompress)?;
    if out.len() > MAX_WS_DECOMPRESSED_BYTES {
        return Err(WsCodecError::DecompressedTooLarge);
    }
    Ok(out)
}

/// Compresses `input` using `ws_zstd_v1` (zstd level 3 with `WindowLog <= 17`).
pub fn compress_zstd(input: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), WS_ZSTD_LEVEL)
        .map_err(WsCodecError::Compress)?;
    encoder
        .window_log(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Compress)?;
    encoder.write_all(input).map_err(WsCodecError::Compress)?;
    encoder.finish().map_err(WsCodecError::Compress)
}

/// Compresses `input` using `ws_zstd_v2` (level 3, `WindowLog <= 17`, static dictionary).
pub fn compress_zstd_v2(input: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut compressor = zstd::bulk::Compressor::with_prepared_dictionary(encoder_dict_v2())
        .map_err(WsCodecError::Compress)?;
    compressor
        .window_log(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Compress)?;
    compressor.compress(input).map_err(WsCodecError::Compress)
}

/// Decompresses a `ws_zstd_v1` payload using streaming `Read::take(MAX_WS_DECOMPRESSED_BYTES + 1)`
/// and `WindowLog <= 17` to protect against zip bombs.
pub fn decompress_zstd_bounded(compressed: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut decoder =
        zstd::stream::read::Decoder::new(compressed).map_err(WsCodecError::Decompress)?;
    decoder
        .window_log_max(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Decompress)?;
    read_bounded_decoder(decoder)
}

/// Decompresses a `ws_zstd_v2` payload using the prepared static dictionary,
/// `WindowLogMax <= 17`, and streaming `Read::take(MAX_WS_DECOMPRESSED_BYTES + 1)`.
pub fn decompress_zstd_v2_bounded(compressed: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut decoder =
        zstd::stream::read::Decoder::with_prepared_dictionary(compressed, decoder_dict_v2())
            .map_err(WsCodecError::Decompress)?;
    decoder
        .window_log_max(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Decompress)?;
    read_bounded_decoder(decoder)
}

/// Per-connection reusable zstd codec state (`bulk::Compressor` + streaming `DCtx`).
pub struct WsCodecState {
    compression: WsCompression,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    dctx: Option<zstd::zstd_safe::DCtx<'static>>,
}

impl WsCodecState {
    /// Creates an uncompressed codec state without allocating zstd contexts.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            compression: WsCompression::None,
            compressor: None,
            dctx: None,
        }
    }

    /// Creates a per-connection codec state with reusable zstd contexts for `compression`.
    pub fn new(compression: WsCompression) -> Result<Self, WsCodecError> {
        match compression {
            WsCompression::None => Ok(Self::none()),
            WsCompression::ZstdV1 => {
                let mut compressor =
                    zstd::bulk::Compressor::new(WS_ZSTD_LEVEL).map_err(WsCodecError::Compress)?;
                compressor
                    .window_log(WS_ZSTD_WINDOW_LOG)
                    .map_err(WsCodecError::Compress)?;
                let mut dctx = zstd::zstd_safe::DCtx::create();
                dctx.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                    WS_ZSTD_WINDOW_LOG,
                ))
                .map_err(map_zstd_decompress_err)?;
                Ok(Self {
                    compression,
                    compressor: Some(compressor),
                    dctx: Some(dctx),
                })
            }
            WsCompression::ZstdV2 => {
                let mut compressor =
                    zstd::bulk::Compressor::with_prepared_dictionary(encoder_dict_v2())
                        .map_err(WsCodecError::Compress)?;
                compressor
                    .window_log(WS_ZSTD_WINDOW_LOG)
                    .map_err(WsCodecError::Compress)?;
                let mut dctx = zstd::zstd_safe::DCtx::create();
                dctx.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                    WS_ZSTD_WINDOW_LOG,
                ))
                .map_err(map_zstd_decompress_err)?;
                dctx.ref_ddict(decoder_dict_v2().as_ddict())
                    .map_err(map_zstd_decompress_err)?;
                Ok(Self {
                    compression,
                    compressor: Some(compressor),
                    dctx: Some(dctx),
                })
            }
        }
    }

    /// Returns the negotiated compression mode for this codec state.
    #[must_use]
    pub const fn compression(&self) -> WsCompression {
        self.compression
    }

    /// Compresses `input` reusing this connection's `zstd::bulk::Compressor`.
    pub fn compress(&mut self, input: &[u8]) -> Result<Vec<u8>, WsCodecError> {
        match self.compressor.as_mut() {
            Some(compressor) => compressor.compress(input).map_err(WsCodecError::Compress),
            None => match self.compression {
                WsCompression::ZstdV2 => compress_zstd_v2(input),
                WsCompression::None | WsCompression::ZstdV1 => compress_zstd(input),
            },
        }
    }

    /// Decompresses `compressed` reusing this connection's `DCtx` with `WindowLogMax(17)`
    /// and a hard streaming ceiling of `MAX_WS_DECOMPRESSED_BYTES`.
    pub fn decompress_bounded(&mut self, compressed: &[u8]) -> Result<Vec<u8>, WsCodecError> {
        match self.dctx.as_mut() {
            Some(dctx) => {
                dctx.reset(zstd::zstd_safe::ResetDirective::SessionOnly)
                    .map_err(map_zstd_decompress_err)?;
                let decoder = zstd::stream::read::Decoder::with_context(compressed, dctx);
                read_bounded_decoder(decoder)
            }
            None => match self.compression {
                WsCompression::ZstdV2 => decompress_zstd_v2_bounded(compressed),
                WsCompression::None | WsCompression::ZstdV1 => decompress_zstd_bounded(compressed),
            },
        }
    }

    fn encode_binary_prefixed(
        &mut self,
        prefix: u8,
        json_bytes: &[u8],
    ) -> Result<Message, WsCodecError> {
        let compressed = self.compress(json_bytes)?;
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(prefix);
        out.extend_from_slice(&compressed);
        Ok(Message::Binary(out.into()))
    }

    fn encode_single_json(&mut self, json: String) -> Result<Message, WsCodecError> {
        if !self.compression.is_enabled() || json.len() < self.compression.min_compress_bytes() {
            return Ok(Message::Text(json.into()));
        }
        let compressed = self.compress(json.as_bytes())?;
        if self.compression == WsCompression::ZstdV2
            && compressed.len().saturating_add(1) >= json.len()
        {
            return Ok(Message::Text(json.into()));
        }
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(WS_ZSTD_PREFIX_SINGLE);
        out.extend_from_slice(&compressed);
        Ok(Message::Binary(out.into()))
    }

    /// Encodes a single [`ServerWsFrame`] according to this connection's compression mode.
    ///
    /// `ServerWsFrame::HelloAck` is always encoded as `Message::Text`.
    pub fn encode_server_frame(&mut self, frame: &ServerWsFrame) -> Result<Message, WsCodecError> {
        let json = serde_json::to_string(frame)?;
        if matches!(frame, ServerWsFrame::HelloAck { .. }) {
            return Ok(Message::Text(json.into()));
        }
        self.encode_single_json(json)
    }

    fn flush_replay_batch(
        &mut self,
        batch_items: &mut Vec<String>,
        out: &mut Vec<Message>,
    ) -> Result<(), WsCodecError> {
        if batch_items.is_empty() {
            return Ok(());
        }
        if batch_items.len() == 1 {
            let single = batch_items.remove(0);
            out.push(self.encode_single_json(single)?);
            return Ok(());
        }

        let total_len: usize = 2
            + batch_items.len().saturating_sub(1)
            + batch_items.iter().map(String::len).sum::<usize>();
        let mut array_json = Vec::with_capacity(total_len);
        array_json.push(b'[');
        for (idx, item) in batch_items.drain(..).enumerate() {
            if idx > 0 {
                array_json.push(b',');
            }
            array_json.extend_from_slice(item.as_bytes());
        }
        array_json.push(b']');
        out.push(self.encode_binary_prefixed(WS_ZSTD_PREFIX_BATCH, &array_json)?);
        Ok(())
    }

    /// Encodes a slice of replay [`ServerWsFrame`]s into outbound WebSocket messages.
    pub fn encode_server_replay_messages(
        &mut self,
        frames: &[ServerWsFrame],
    ) -> Result<Vec<Message>, WsCodecError> {
        if !self.compression.is_enabled() {
            return frames
                .iter()
                .map(|frame| self.encode_server_frame(frame))
                .collect();
        }

        let mut messages = Vec::new();
        let mut batch_items: Vec<String> = Vec::new();
        // Uncompressed JSON array length: starts with "[]" (2 bytes).
        let mut batch_uncompressed_len: usize = 2;

        for frame in frames {
            let item_json = serde_json::to_string(frame)?;
            // Check if this single frame alone exceeds the 16 KiB batch budget (even as `[item]`).
            if item_json.len().saturating_add(2) > WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES {
                self.flush_replay_batch(&mut batch_items, &mut messages)?;
                batch_uncompressed_len = 2;
                messages.push(self.encode_single_json(item_json)?);
                continue;
            }

            let extra = if batch_items.is_empty() {
                item_json.len()
            } else {
                item_json.len().saturating_add(1)
            };
            if !batch_items.is_empty()
                && batch_uncompressed_len.saturating_add(extra)
                    > WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES
            {
                self.flush_replay_batch(&mut batch_items, &mut messages)?;
                batch_uncompressed_len = 2;
            }

            let added = if batch_items.is_empty() {
                item_json.len()
            } else {
                item_json.len().saturating_add(1)
            };
            batch_uncompressed_len = batch_uncompressed_len.saturating_add(added);
            batch_items.push(item_json);
        }

        self.flush_replay_batch(&mut batch_items, &mut messages)?;
        Ok(messages)
    }

    /// Decodes an inbound client `Message::Binary` payload using this connection's mode.
    pub fn decode_client_binary_frame(
        &mut self,
        payload: &[u8],
    ) -> Result<ClientWsFrame, WsCodecError> {
        let Some((&prefix, rest)) = payload.split_first() else {
            return Err(WsCodecError::EmptyPayload);
        };
        match prefix {
            WS_ZSTD_PREFIX_SINGLE => {
                let decompressed = self.decompress_bounded(rest)?;
                serde_json::from_slice::<ClientWsFrame>(&decompressed).map_err(WsCodecError::Json)
            }
            other => Err(WsCodecError::UnknownPrefix(other)),
        }
    }

    /// Decodes an outbound server [`Message`] (`Text`, `0x01`, or `0x02`) back into
    /// one or more [`ServerWsFrame`]s.
    pub fn decode_server_message(
        &mut self,
        msg: &Message,
    ) -> Result<Vec<ServerWsFrame>, WsCodecError> {
        match msg {
            Message::Text(text) => {
                let frame: ServerWsFrame = serde_json::from_str(text)?;
                Ok(vec![frame])
            }
            Message::Binary(bytes) => {
                let Some((&prefix, rest)) = bytes.split_first() else {
                    return Err(WsCodecError::EmptyPayload);
                };
                let decompressed = self.decompress_bounded(rest)?;
                match prefix {
                    WS_ZSTD_PREFIX_SINGLE => {
                        let frame: ServerWsFrame = serde_json::from_slice(&decompressed)?;
                        Ok(vec![frame])
                    }
                    WS_ZSTD_PREFIX_BATCH => {
                        let frames: Vec<ServerWsFrame> = serde_json::from_slice(&decompressed)?;
                        Ok(frames)
                    }
                    other => Err(WsCodecError::UnknownPrefix(other)),
                }
            }
            _ => Err(WsCodecError::EmptyPayload),
        }
    }
}

/// Encodes a single [`ServerWsFrame`] according to the negotiated [`WsCompression`] mode.
///
/// `ServerWsFrame::HelloAck` is always encoded as `Message::Text` regardless of
/// `compression` to enforce the `Text -> Binary` handshake boundary.
pub fn encode_server_frame(
    frame: &ServerWsFrame,
    compression: WsCompression,
) -> Result<Message, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.encode_server_frame(frame)
}

/// Encodes a slice of replay [`ServerWsFrame`]s into outbound WebSocket messages.
///
/// When `compression` is enabled, frames are batched into `0x02` zstd-compressed
/// JSON arrays up to `16 KiB` uncompressed. Any single frame larger than `16 KiB`
/// flushes the current batch and is emitted immediately as a single frame.
pub fn encode_server_replay_messages(
    frames: &[ServerWsFrame],
    compression: WsCompression,
) -> Result<Vec<Message>, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.encode_server_replay_messages(frames)
}

/// Decodes an inbound client `Message::Binary` payload under the negotiated [`WsCompression`].
pub fn decode_client_binary_frame(
    payload: &[u8],
    compression: WsCompression,
) -> Result<ClientWsFrame, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.decode_client_binary_frame(payload)
}

/// Decodes an outbound server [`Message`] (`Text`, `0x01`, or `0x02`) back into
/// one or more [`ServerWsFrame`]s.
pub fn decode_server_message(
    msg: &Message,
    compression: WsCompression,
) -> Result<Vec<ServerWsFrame>, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.decode_server_message(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_proto::ws::WS_CAP_ZSTD_V2;
    use rudis_proto::{MessageDto, WS_CAP_ZSTD_V1};
    use uuid::Uuid;

    fn sample_message_created(body_len: usize, seq: i64) -> ServerWsFrame {
        sample_message_created_body("x".repeat(body_len), seq)
    }

    fn sample_message_created_body(body: String, seq: i64) -> ServerWsFrame {
        let chat_id = Uuid::new_v4();
        let msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            sender_id: Uuid::new_v4(),
            seq,
            body,
            reply_to_id: None,
            client_msg_id: Uuid::new_v4(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        };
        ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: seq,
            message: Box::new(msg),
        }
    }

    #[test]
    fn ws_zstd_v1_single_frame_roundtrip() {
        let frame = sample_message_created(512, 1);
        let encoded = encode_server_frame(&frame, WsCompression::ZstdV1).unwrap();
        let Message::Binary(ref bytes) = encoded else {
            panic!("expected binary frame for >= 128 byte payload");
        };
        assert_eq!(bytes[0], WS_ZSTD_PREFIX_SINGLE);
        let raw_len = serde_json::to_vec(&frame).unwrap().len();
        assert!(
            bytes.len() < raw_len,
            "compressed payload ({}) should be smaller than raw JSON ({})",
            bytes.len(),
            raw_len
        );

        let decoded = decode_server_message(&encoded, WsCompression::ZstdV1).unwrap();
        assert_eq!(decoded, vec![frame]);

        // Client -> Server 0x01 roundtrip as well.
        let client_frame = ClientWsFrame::CallPeerTelemetry {
            call_id: Uuid::new_v4(),
            rtt_ms: 42,
            vad_threshold_db_tenths: Some(-400),
            mic_gain_permille: Some(1000),
        };
        let raw_client = serde_json::to_vec(&client_frame).unwrap();
        let compressed = compress_zstd(&raw_client).unwrap();
        let mut wire = Vec::with_capacity(1 + compressed.len());
        wire.push(WS_ZSTD_PREFIX_SINGLE);
        wire.extend_from_slice(&compressed);
        let decoded_client = decode_client_binary_frame(&wire, WsCompression::ZstdV1).unwrap();
        assert_eq!(decoded_client, client_frame);
    }

    #[test]
    fn ws_zstd_v2_single_and_batch_roundtrip_with_reused_codec() {
        let mut codec = WsCodecState::new(WsCompression::ZstdV2).unwrap();

        let f1 = sample_message_created_body("hello from ws_zstd_v2!".to_string(), 1);
        let f2 = sample_message_created_body("second message in batch".to_string(), 2);
        let f3 = ServerWsFrame::ReadReceipt {
            chat_id: Uuid::new_v4(),
            last_read_seq: 42,
            unread_count: 0,
        };

        // Single frame roundtrip
        let encoded_single = codec.encode_server_frame(&f1).unwrap();
        let Message::Binary(ref single_bytes) = encoded_single else {
            panic!("expected binary frame for ws_zstd_v2 MessageCreated");
        };
        assert_eq!(single_bytes[0], WS_ZSTD_PREFIX_SINGLE);
        assert_eq!(
            codec.decode_server_message(&encoded_single).unwrap(),
            vec![f1.clone()]
        );

        // Batch roundtrip reusing the same WsCodecState
        let batch = vec![f1, f2, f3];
        let encoded_batch = codec.encode_server_replay_messages(&batch).unwrap();
        assert_eq!(encoded_batch.len(), 1);
        let Message::Binary(ref batch_bytes) = encoded_batch[0] else {
            panic!("expected 0x02 binary batch frame");
        };
        assert_eq!(batch_bytes[0], WS_ZSTD_PREFIX_BATCH);
        assert_eq!(
            codec.decode_server_message(&encoded_batch[0]).unwrap(),
            batch
        );

        // Client -> Server 0x01 roundtrip under ZstdV2
        let client_frame = ClientWsFrame::CallPeerTelemetry {
            call_id: Uuid::new_v4(),
            rtt_ms: 55,
            vad_threshold_db_tenths: Some(-350),
            mic_gain_permille: Some(1100),
        };
        let raw_client = serde_json::to_vec(&client_frame).unwrap();
        let compressed = codec.compress(&raw_client).unwrap();
        let mut wire = Vec::with_capacity(1 + compressed.len());
        wire.push(WS_ZSTD_PREFIX_SINGLE);
        wire.extend_from_slice(&compressed);
        assert_eq!(
            codec.decode_client_binary_frame(&wire).unwrap(),
            client_frame
        );
    }

    #[test]
    fn ws_zstd_v2_falls_back_to_text_when_compression_does_not_shrink() {
        let mut codec = WsCodecState::new(WsCompression::ZstdV2).unwrap();

        // Short frame below 64 bytes -> Text
        let pong = ServerWsFrame::Pong { seq: 9 };
        assert!(matches!(
            codec.encode_server_frame(&pong).unwrap(),
            Message::Text(_)
        ));

        // Incompressible payload >= 64 bytes must fall back to Message::Text
        // whenever `compressed.len() + 1 >= raw.len()`.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut noisy = String::with_capacity(72);
        let alphabet =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*()-_=+[]{}|;,.<>?/~";
        for _ in 0..72 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let idx = usize::try_from(x % (alphabet.len() as u64)).unwrap();
            noisy.push(alphabet[idx] as char);
        }
        assert!(noisy.len() >= WS_ZSTD_V2_MIN_COMPRESS_BYTES);
        let compressed = codec.compress(noisy.as_bytes()).unwrap();
        assert!(
            compressed.len() + 1 >= noisy.len(),
            "test fixture should be incompressible (raw={}, compressed={})",
            noisy.len(),
            compressed.len()
        );
        let encoded = codec.encode_single_json(noisy.clone()).unwrap();
        assert!(
            matches!(encoded, Message::Text(ref t) if t.as_str() == noisy),
            "ZstdV2 must fall back to Message::Text when compressed+1 >= raw"
        );

        // HelloAck is always Text even under ZstdV2.
        let hello_ack = ServerWsFrame::HelloAck {
            chats: Vec::new(),
            online_user_ids: (0..10).map(|_| Uuid::new_v4()).collect(),
            active_calls: Vec::new(),
            negotiated_capabilities: vec![WS_CAP_ZSTD_V2.to_owned()],
        };
        assert!(matches!(
            codec.encode_server_frame(&hello_ack).unwrap(),
            Message::Text(_)
        ));
    }

    #[test]
    fn ws_zstd_v2_compresses_typical_frames_better_than_v1_and_raw() {
        let frames = vec![
            sample_message_created_body("Привет, как дела?".to_string(), 1),
            sample_message_created_body("ok, joining the call in 2 min".to_string(), 2),
            ServerWsFrame::Typing {
                chat_id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
            },
            ServerWsFrame::ReadReceipt {
                chat_id: Uuid::new_v4(),
                last_read_seq: 128,
                unread_count: 0,
            },
            ServerWsFrame::PresenceChanged {
                user_id: Uuid::new_v4(),
                online: false,
                last_seen_at: Some(Utc::now()),
            },
            ServerWsFrame::CallPeerTelemetry {
                call_id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                rtt_ms: 48,
                vad_threshold_db_tenths: Some(-420),
                mic_gain_permille: Some(1000),
            },
        ];

        let mut v1 = WsCodecState::new(WsCompression::ZstdV1).unwrap();
        let mut v2 = WsCodecState::new(WsCompression::ZstdV2).unwrap();

        let mut total_raw = 0usize;
        let mut total_v1 = 0usize;
        let mut total_v2 = 0usize;

        for frame in &frames {
            let raw_len = serde_json::to_string(frame).unwrap().len();
            let v1_msg = v1.encode_server_frame(frame).unwrap();
            let v2_msg = v2.encode_server_frame(frame).unwrap();

            let msg_len = |m: &Message| match m {
                Message::Text(t) => t.len(),
                Message::Binary(b) => b.len(),
                _ => 0,
            };
            total_raw += raw_len;
            total_v1 += msg_len(&v1_msg);
            total_v2 += msg_len(&v2_msg);

            assert_eq!(
                v1.decode_server_message(&v1_msg).unwrap(),
                vec![frame.clone()]
            );
            assert_eq!(
                v2.decode_server_message(&v2_msg).unwrap(),
                vec![frame.clone()]
            );
        }

        assert!(
            total_v2 < total_v1,
            "expected ws_zstd_v2 ({total_v2} B) to beat ws_zstd_v1 ({total_v1} B) on typical frames"
        );
        assert!(
            total_v2 < total_raw,
            "expected ws_zstd_v2 ({total_v2} B) to beat raw JSON ({total_raw} B)"
        );
    }

    #[test]
    fn ws_zstd_batch_splits_at_16kib_and_sends_oversized_single_as_0x01() {
        // 5 frames of ~5 KiB each (~25 KiB total) plus 1 oversized frame of ~20 KiB,
        // plus 2 more normal frames -> must split batches at <= 16 KiB and emit
        // the oversized frame as 0x01 without dropping it.
        let mut frames = Vec::new();
        for seq in 1..=5 {
            frames.push(sample_message_created(5_000, seq));
        }
        frames.push(sample_message_created(20_000, 6));
        frames.push(sample_message_created(2_000, 7));
        frames.push(sample_message_created(2_000, 8));

        let messages = encode_server_replay_messages(&frames, WsCompression::ZstdV1).unwrap();
        assert!(
            messages.len() >= 4,
            "expected multiple batches plus oversized single frame, got {}",
            messages.len()
        );

        let mut saw_batch = false;
        let mut saw_single_oversized = false;
        let mut roundtripped = Vec::new();

        for msg in &messages {
            let Message::Binary(bytes) = msg else {
                panic!("expected binary message for large replay frames");
            };
            let decompressed = decompress_zstd_bounded(&bytes[1..]).unwrap();
            match bytes[0] {
                WS_ZSTD_PREFIX_BATCH => {
                    saw_batch = true;
                    assert!(
                        decompressed.len() <= WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES,
                        "batch uncompressed size {} exceeded 16 KiB",
                        decompressed.len()
                    );
                }
                WS_ZSTD_PREFIX_SINGLE => {
                    if decompressed.len() > WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES {
                        saw_single_oversized = true;
                    }
                }
                other => panic!("unexpected prefix 0x{other:02x}"),
            }
            roundtripped.extend(decode_server_message(msg, WsCompression::ZstdV1).unwrap());
        }

        assert!(saw_batch, "expected at least one 0x02 batch frame");
        assert!(
            saw_single_oversized,
            "expected oversized single frame to be sent as 0x01"
        );
        assert_eq!(roundtripped, frames);
    }

    #[test]
    fn ws_zstd_zip_bomb_over_1mib_returns_protocol_error() {
        // 2 MiB of zeros compresses to < 200 bytes in zstd, well under 256 KiB wire limit,
        // but must be rejected immediately by bounded streaming decompression (> 1 MiB)
        // for both ZstdV1 and ZstdV2.
        let bomb_raw = vec![0u8; MAX_WS_DECOMPRESSED_BYTES + 1024];

        for mode in [WsCompression::ZstdV1, WsCompression::ZstdV2] {
            let mut codec = WsCodecState::new(mode).unwrap();
            let compressed = codec.compress(&bomb_raw).unwrap();
            assert!(compressed.len() < WS_SERVER_MAX_MESSAGE_BYTES);

            let mut payload = Vec::with_capacity(1 + compressed.len());
            payload.push(WS_ZSTD_PREFIX_SINGLE);
            payload.extend_from_slice(&compressed);

            let err = codec.decode_client_binary_frame(&payload).unwrap_err();
            assert!(
                matches!(err, WsCodecError::DecompressedTooLarge),
                "expected DecompressedTooLarge for {mode:?}, got {err:?}"
            );

            // Negative cases: empty payload, unknown prefix (including 0x02 from client),
            // corrupt zstd stream, and non-UTF8 / non-JSON decompressed bytes.
            assert!(matches!(
                codec.decode_client_binary_frame(&[]),
                Err(WsCodecError::EmptyPayload)
            ));
            assert!(matches!(
                codec.decode_client_binary_frame(&[WS_ZSTD_PREFIX_BATCH, 0x28, 0xb5]),
                Err(WsCodecError::UnknownPrefix(WS_ZSTD_PREFIX_BATCH))
            ));
            assert!(matches!(
                codec.decode_client_binary_frame(&[0xff, 0x00]),
                Err(WsCodecError::UnknownPrefix(0xff))
            ));
            assert!(matches!(
                codec.decode_client_binary_frame(&[WS_ZSTD_PREFIX_SINGLE, 0xde, 0xad, 0xbe, 0xef]),
                Err(WsCodecError::Decompress(_))
            ));

            let invalid_utf8 = codec.compress(&[0xff, 0xfe, 0xfd, 0x00]).unwrap();
            let mut garbage_wire = vec![WS_ZSTD_PREFIX_SINGLE];
            garbage_wire.extend_from_slice(&invalid_utf8);
            assert!(matches!(
                codec.decode_client_binary_frame(&garbage_wire),
                Err(WsCodecError::Json(_))
            ));
        }
    }

    #[test]
    fn ws_zstd_small_frame_under_128b_uses_text_in_v1() {
        let pong = ServerWsFrame::Pong { seq: 7 };
        let encoded = encode_server_frame(&pong, WsCompression::ZstdV1).unwrap();
        assert!(
            matches!(encoded, Message::Text(_)),
            "small frame (< 128 B) must stay Message::Text even with zstd_v1 enabled"
        );
        assert_eq!(
            decode_server_message(&encoded, WsCompression::ZstdV1).unwrap(),
            vec![pong]
        );

        let typing = ServerWsFrame::Typing {
            chat_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
        };
        let typing_len = serde_json::to_string(&typing).unwrap().len();
        assert!(typing_len < WS_ZSTD_MIN_COMPRESS_BYTES);
        let encoded_typing = encode_server_frame(&typing, WsCompression::ZstdV1).unwrap();
        assert!(matches!(encoded_typing, Message::Text(_)));

        // HelloAck must ALWAYS be Message::Text even if large and zstd is enabled.
        let hello_ack = ServerWsFrame::HelloAck {
            chats: Vec::new(),
            online_user_ids: (0..10).map(|_| Uuid::new_v4()).collect(),
            active_calls: Vec::new(),
            negotiated_capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
        };
        assert!(serde_json::to_string(&hello_ack).unwrap().len() >= WS_ZSTD_MIN_COMPRESS_BYTES);
        let encoded_ack = encode_server_frame(&hello_ack, WsCompression::ZstdV1).unwrap();
        assert!(
            matches!(encoded_ack, Message::Text(_)),
            "HelloAck must always be Message::Text"
        );
    }
}
