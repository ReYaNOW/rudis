//! Wire codec for `ws_zstd_v1` compressed WebSocket frames and replay batching.
//!
//! Frame format (only negotiated *after* `Hello` / `HelloAck` exchange, which
//! always uses `Message::Text`):
//! - `Message::Text`: plain JSON frame (always used when `zstd_enabled == false`
//!   or when the serialized single frame is `< 128` bytes, or for `HelloAck`).
//! - `Message::Binary([0x01, zstd...])`: single JSON frame compressed at level 3
//!   with `WindowLog <= 17`.
//! - `Message::Binary([0x02, zstd...])`: replay batch JSON array
//!   (`Vec<ServerWsFrame>`) accumulated up to `16 KiB` uncompressed JSON.
//!   A single frame exceeding `16 KiB` is never dropped and is emitted
//!   immediately as a `0x01` single frame.

use std::io::{Read, Write};

use axum::extract::ws::Message;
use rudis_proto::{ClientWsFrame, ServerWsFrame};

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
/// Maximum uncompressed JSON size of a single `0x02` replay batch (`16 KiB`).
pub const WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES: usize = 16 * 1024;
/// Hard ceiling on decompressed payload size (`1 MiB`) to defeat zip bombs.
pub const MAX_WS_DECOMPRESSED_BYTES: usize = 1_048_576;
/// Server-side WebSocket maximum message size (`256 KiB`).
pub const WS_SERVER_MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// Server-side WebSocket maximum frame size (`256 KiB`).
pub const WS_SERVER_MAX_FRAME_BYTES: usize = 256 * 1024;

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

fn encode_binary_prefixed(prefix: u8, json_bytes: &[u8]) -> Result<Message, WsCodecError> {
    let compressed = compress_zstd(json_bytes)?;
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(prefix);
    out.extend_from_slice(&compressed);
    Ok(Message::Binary(out.into()))
}

/// Encodes a single [`ServerWsFrame`] according to the negotiated `zstd_enabled` state.
///
/// `ServerWsFrame::HelloAck` is always encoded as `Message::Text` regardless of
/// `zstd_enabled` to enforce the `Text -> Binary` handshake boundary.
pub fn encode_server_frame(
    frame: &ServerWsFrame,
    zstd_enabled: bool,
) -> Result<Message, WsCodecError> {
    let json = serde_json::to_string(frame)?;
    if !zstd_enabled
        || matches!(frame, ServerWsFrame::HelloAck { .. })
        || json.len() < WS_ZSTD_MIN_COMPRESS_BYTES
    {
        return Ok(Message::Text(json.into()));
    }
    encode_binary_prefixed(WS_ZSTD_PREFIX_SINGLE, json.as_bytes())
}

fn flush_replay_batch(
    batch_items: &mut Vec<String>,
    out: &mut Vec<Message>,
) -> Result<(), WsCodecError> {
    if batch_items.is_empty() {
        return Ok(());
    }
    if batch_items.len() == 1 {
        let single = batch_items.remove(0);
        if single.len() < WS_ZSTD_MIN_COMPRESS_BYTES {
            out.push(Message::Text(single.into()));
        } else {
            out.push(encode_binary_prefixed(
                WS_ZSTD_PREFIX_SINGLE,
                single.as_bytes(),
            )?);
        }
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
    out.push(encode_binary_prefixed(WS_ZSTD_PREFIX_BATCH, &array_json)?);
    Ok(())
}

/// Encodes a slice of replay [`ServerWsFrame`]s into outbound WebSocket messages.
///
/// When `zstd_enabled` is `true`, frames are batched into `0x02` zstd-compressed
/// JSON arrays up to `16 KiB` uncompressed. Any single frame larger than `16 KiB`
/// flushes the current batch and is emitted immediately as a `0x01` single frame.
pub fn encode_server_replay_messages(
    frames: &[ServerWsFrame],
    zstd_enabled: bool,
) -> Result<Vec<Message>, WsCodecError> {
    if !zstd_enabled {
        return frames
            .iter()
            .map(|frame| encode_server_frame(frame, false))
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
            flush_replay_batch(&mut batch_items, &mut messages)?;
            batch_uncompressed_len = 2;
            messages.push(encode_binary_prefixed(
                WS_ZSTD_PREFIX_SINGLE,
                item_json.as_bytes(),
            )?);
            continue;
        }

        let extra = if batch_items.is_empty() {
            item_json.len()
        } else {
            item_json.len().saturating_add(1)
        };
        if !batch_items.is_empty()
            && batch_uncompressed_len.saturating_add(extra) > WS_ZSTD_BATCH_MAX_UNCOMPRESSED_BYTES
        {
            flush_replay_batch(&mut batch_items, &mut messages)?;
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

    flush_replay_batch(&mut batch_items, &mut messages)?;
    Ok(messages)
}

/// Decodes an inbound client `Message::Binary` payload under `ws_zstd_v1`.
pub fn decode_client_binary_frame(payload: &[u8]) -> Result<ClientWsFrame, WsCodecError> {
    let Some((&prefix, rest)) = payload.split_first() else {
        return Err(WsCodecError::EmptyPayload);
    };
    match prefix {
        WS_ZSTD_PREFIX_SINGLE => {
            let decompressed = decompress_zstd_bounded(rest)?;
            serde_json::from_slice::<ClientWsFrame>(&decompressed).map_err(WsCodecError::Json)
        }
        other => Err(WsCodecError::UnknownPrefix(other)),
    }
}

/// Decodes an outbound server [`Message`] (`Text`, `0x01`, or `0x02`) back into
/// one or more [`ServerWsFrame`]s.
pub fn decode_server_message(msg: &Message) -> Result<Vec<ServerWsFrame>, WsCodecError> {
    match msg {
        Message::Text(text) => {
            let frame: ServerWsFrame = serde_json::from_str(text)?;
            Ok(vec![frame])
        }
        Message::Binary(bytes) => {
            let Some((&prefix, rest)) = bytes.split_first() else {
                return Err(WsCodecError::EmptyPayload);
            };
            let decompressed = decompress_zstd_bounded(rest)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_proto::{MessageDto, WS_CAP_ZSTD_V1};
    use uuid::Uuid;

    fn sample_message_created(body_len: usize, seq: i64) -> ServerWsFrame {
        let chat_id = Uuid::new_v4();
        let msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            sender_id: Uuid::new_v4(),
            seq,
            body: "x".repeat(body_len),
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
    fn ws_zstd_single_frame_roundtrip() {
        let frame = sample_message_created(512, 1);
        let encoded = encode_server_frame(&frame, true).unwrap();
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

        let decoded = decode_server_message(&encoded).unwrap();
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
        let decoded_client = decode_client_binary_frame(&wire).unwrap();
        assert_eq!(decoded_client, client_frame);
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

        let messages = encode_server_replay_messages(&frames, true).unwrap();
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
            roundtripped.extend(decode_server_message(msg).unwrap());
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
        // but must be rejected immediately by bounded streaming decompression (> 1 MiB).
        let bomb_raw = vec![0u8; MAX_WS_DECOMPRESSED_BYTES + 1024];
        let compressed = compress_zstd(&bomb_raw).unwrap();
        assert!(compressed.len() < WS_SERVER_MAX_MESSAGE_BYTES);

        let mut payload = Vec::with_capacity(1 + compressed.len());
        payload.push(WS_ZSTD_PREFIX_SINGLE);
        payload.extend_from_slice(&compressed);

        let err = decode_client_binary_frame(&payload).unwrap_err();
        assert!(
            matches!(err, WsCodecError::DecompressedTooLarge),
            "expected DecompressedTooLarge, got {err:?}"
        );

        // Negative cases: empty payload, unknown prefix (including 0x02 from client),
        // corrupt zstd stream, and non-UTF8 / non-JSON decompressed bytes.
        assert!(matches!(
            decode_client_binary_frame(&[]),
            Err(WsCodecError::EmptyPayload)
        ));
        assert!(matches!(
            decode_client_binary_frame(&[WS_ZSTD_PREFIX_BATCH, 0x28, 0xb5]),
            Err(WsCodecError::UnknownPrefix(WS_ZSTD_PREFIX_BATCH))
        ));
        assert!(matches!(
            decode_client_binary_frame(&[0xff, 0x00]),
            Err(WsCodecError::UnknownPrefix(0xff))
        ));
        assert!(matches!(
            decode_client_binary_frame(&[WS_ZSTD_PREFIX_SINGLE, 0xde, 0xad, 0xbe, 0xef]),
            Err(WsCodecError::Decompress(_))
        ));

        let invalid_utf8 = compress_zstd(&[0xff, 0xfe, 0xfd, 0x00]).unwrap();
        let mut garbage_wire = vec![WS_ZSTD_PREFIX_SINGLE];
        garbage_wire.extend_from_slice(&invalid_utf8);
        assert!(matches!(
            decode_client_binary_frame(&garbage_wire),
            Err(WsCodecError::Json(_))
        ));
    }

    #[test]
    fn ws_zstd_small_frame_under_128b_uses_text() {
        let pong = ServerWsFrame::Pong { seq: 7 };
        let encoded = encode_server_frame(&pong, true).unwrap();
        assert!(
            matches!(encoded, Message::Text(_)),
            "small frame (< 128 B) must stay Message::Text even with zstd enabled"
        );
        assert_eq!(decode_server_message(&encoded).unwrap(), vec![pong]);

        let typing = ServerWsFrame::Typing {
            chat_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
        };
        let typing_len = serde_json::to_string(&typing).unwrap().len();
        assert!(typing_len < WS_ZSTD_MIN_COMPRESS_BYTES);
        let encoded_typing = encode_server_frame(&typing, true).unwrap();
        assert!(matches!(encoded_typing, Message::Text(_)));

        // HelloAck must ALWAYS be Message::Text even if large and zstd_enabled is passed as true.
        let hello_ack = ServerWsFrame::HelloAck {
            chats: Vec::new(),
            online_user_ids: (0..10).map(|_| Uuid::new_v4()).collect(),
            active_calls: Vec::new(),
            negotiated_capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
        };
        assert!(serde_json::to_string(&hello_ack).unwrap().len() >= WS_ZSTD_MIN_COMPRESS_BYTES);
        let encoded_ack = encode_server_frame(&hello_ack, true).unwrap();
        assert!(
            matches!(encoded_ack, Message::Text(_)),
            "HelloAck must always be Message::Text"
        );
    }
}
