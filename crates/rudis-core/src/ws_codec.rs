//! Client-side wire codec for `ws_zstd_v1` compressed WebSocket frames.
//!
//! Frame format (only negotiated *after* `Hello` / `HelloAck` exchange, which
//! always uses `WsMessage::Text`):
//! - `WsMessage::Text`: plain JSON frame (always used for `Hello` / `HelloAck`,
//!   when `zstd_enabled == false`, or when the serialized frame is `< 128` bytes).
//! - `WsMessage::Binary([0x01, zstd...])`: single JSON frame compressed at level 3
//!   with `WindowLog <= 17`.
//! - `WsMessage::Binary([0x02, zstd...])`: server replay batch JSON array
//!   (`Vec<ServerWsFrame>`) compressed with zstd (`WindowLog <= 17`).

use std::io::{Read, Write};

use rudis_proto::{ClientWsFrame, ServerWsFrame};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Binary prefix for a single zstd-compressed JSON WebSocket frame.
pub const WS_ZSTD_PREFIX_SINGLE: u8 = 0x01;
/// Binary prefix for a zstd-compressed JSON array batch (`Vec<ServerWsFrame>`).
pub const WS_ZSTD_PREFIX_BATCH: u8 = 0x02;
/// Zstd compression level for `ws_zstd_v1`.
pub const WS_ZSTD_LEVEL: i32 = 3;
/// Maximum zstd window log (`2^17 = 128 KiB`) for both encoder and decoder.
pub const WS_ZSTD_WINDOW_LOG: u32 = 17;
/// Minimum serialized JSON byte length to apply zstd compression.
pub const WS_ZSTD_MIN_COMPRESS_BYTES: usize = 128;
/// Hard ceiling on decompressed payload size (`1 MiB`) to defeat zip bombs.
pub const MAX_WS_DECOMPRESSED_BYTES: usize = 1_048_576;
/// Client-side WebSocket maximum message size (`1 MiB`).
pub const WS_CLIENT_MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Client-side WebSocket maximum frame size (`1 MiB`).
pub const WS_CLIENT_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Errors returned while encoding or decoding `ws_zstd_v1` WebSocket payloads.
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

/// Compresses `input` using zstd level 3 with `WindowLog <= 17`.
pub fn compress_zstd(input: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), WS_ZSTD_LEVEL)
        .map_err(WsCodecError::Compress)?;
    encoder
        .window_log(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Compress)?;
    encoder.write_all(input).map_err(WsCodecError::Compress)?;
    encoder.finish().map_err(WsCodecError::Compress)
}

/// Decompresses a zstd payload using streaming `Read::take(MAX_WS_DECOMPRESSED_BYTES + 1)`
/// and `WindowLog <= 17` to protect against zip bombs.
pub fn decompress_zstd_bounded(compressed: &[u8]) -> Result<Vec<u8>, WsCodecError> {
    let mut decoder =
        zstd::stream::read::Decoder::new(compressed).map_err(WsCodecError::Decompress)?;
    decoder
        .window_log_max(WS_ZSTD_WINDOW_LOG)
        .map_err(WsCodecError::Decompress)?;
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

/// Encodes a single [`ClientWsFrame`] according to the negotiated `zstd_enabled` state.
///
/// `ClientWsFrame::Hello` is always encoded as `WsMessage::Text` regardless of
/// `zstd_enabled` to enforce the `Text -> Binary` handshake boundary.
pub fn encode_client_frame(
    frame: &ClientWsFrame,
    zstd_enabled: bool,
) -> Result<WsMessage, WsCodecError> {
    let json = serde_json::to_string(frame)?;
    if !zstd_enabled
        || matches!(frame, ClientWsFrame::Hello { .. })
        || json.len() < WS_ZSTD_MIN_COMPRESS_BYTES
    {
        return Ok(WsMessage::Text(json.into()));
    }
    let compressed = compress_zstd(json.as_bytes())?;
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(WS_ZSTD_PREFIX_SINGLE);
    out.extend_from_slice(&compressed);
    Ok(WsMessage::Binary(out.into()))
}

/// Decodes an inbound server `WsMessage::Binary` payload under `ws_zstd_v1`.
///
/// Supports `0x01` (single `ServerWsFrame`) and `0x02` (`Vec<ServerWsFrame>`).
pub fn decode_server_binary_frames(payload: &[u8]) -> Result<Vec<ServerWsFrame>, WsCodecError> {
    let Some((&prefix, rest)) = payload.split_first() else {
        return Err(WsCodecError::EmptyPayload);
    };
    match prefix {
        WS_ZSTD_PREFIX_SINGLE => {
            let decompressed = decompress_zstd_bounded(rest)?;
            let frame: ServerWsFrame = serde_json::from_slice(&decompressed)?;
            Ok(vec![frame])
        }
        WS_ZSTD_PREFIX_BATCH => {
            let decompressed = decompress_zstd_bounded(rest)?;
            let frames: Vec<ServerWsFrame> = serde_json::from_slice(&decompressed)?;
            Ok(frames)
        }
        other => Err(WsCodecError::UnknownPrefix(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_proto::{MessageDto, WS_CAP_ZSTD_V1};
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn sample_message_created(body_len: usize, seq: i64) -> ServerWsFrame {
        let chat_id = Uuid::new_v4();
        let msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            sender_id: Uuid::new_v4(),
            seq,
            body: "a".repeat(body_len),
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
    fn encode_client_hello_is_always_text_and_small_frames_stay_text() {
        let hello = ClientWsFrame::Hello {
            ticket: "t".repeat(256),
            cursors: BTreeMap::new(),
            capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
        };
        assert!(matches!(
            encode_client_frame(&hello, true).unwrap(),
            WsMessage::Text(_)
        ));

        let ping = ClientWsFrame::Ping { seq: 1 };
        assert!(matches!(
            encode_client_frame(&ping, true).unwrap(),
            WsMessage::Text(_)
        ));
    }

    #[test]
    fn decode_server_binary_0x01_0x02_and_reject_invalid_prefix_and_zip_bomb() {
        // 0x01 single frame
        let f1 = sample_message_created(256, 1);
        let raw_single = serde_json::to_vec(&f1).unwrap();
        let mut p1 = vec![WS_ZSTD_PREFIX_SINGLE];
        p1.extend_from_slice(&compress_zstd(&raw_single).unwrap());
        assert_eq!(decode_server_binary_frames(&p1).unwrap(), vec![f1.clone()]);

        // 0x02 batch frame
        let f2 = sample_message_created(256, 2);
        let raw_batch = serde_json::to_vec(&vec![f1.clone(), f2.clone()]).unwrap();
        let mut p2 = vec![WS_ZSTD_PREFIX_BATCH];
        p2.extend_from_slice(&compress_zstd(&raw_batch).unwrap());
        assert_eq!(decode_server_binary_frames(&p2).unwrap(), vec![f1, f2]);

        // Empty and unknown prefix
        assert!(matches!(
            decode_server_binary_frames(&[]),
            Err(WsCodecError::EmptyPayload)
        ));
        assert!(matches!(
            decode_server_binary_frames(&[0x99, 0x00]),
            Err(WsCodecError::UnknownPrefix(0x99))
        ));

        // Zip bomb: 2 MiB zeros compresses tiny, must fail with DecompressedTooLarge
        let bomb_raw = vec![b'0'; MAX_WS_DECOMPRESSED_BYTES + 65_536];
        let mut bomb_payload = vec![WS_ZSTD_PREFIX_SINGLE];
        bomb_payload.extend_from_slice(&compress_zstd(&bomb_raw).unwrap());
        assert!(matches!(
            decode_server_binary_frames(&bomb_payload),
            Err(WsCodecError::DecompressedTooLarge)
        ));
    }
}
