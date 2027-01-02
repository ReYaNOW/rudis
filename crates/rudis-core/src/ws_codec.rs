//! Client-side wire codec for `ws_zstd_v1` and `ws_zstd_v2` compressed WebSocket frames.
//!
//! Frame format (only negotiated *after* `Hello` / `HelloAck` exchange, which
//! always uses `WsMessage::Text`):
//! - `WsMessage::Text`: plain JSON frame (always used for `Hello` / `HelloAck`,
//!   when compression is `None`, when the serialized frame is below the mode's
//!   threshold, or in `ws_zstd_v2` when `compressed.len() + 1 >= json.len()`).
//! - `WsMessage::Binary([0x01, zstd...])`: single JSON frame compressed at level 3
//!   with `WindowLog <= 17` (and static `WS_ZSTD_V2_DICT` under `ws_zstd_v2`).
//! - `WsMessage::Binary([0x02, zstd...])`: server replay batch JSON array
//!   (`Vec<ServerWsFrame>`) compressed with zstd (`WindowLog <= 17`).

use std::io::{Read, Write};
use std::sync::OnceLock;

use rudis_proto::ws::WS_ZSTD_V2_DICT;
use rudis_proto::{ClientWsFrame, ServerWsFrame};
use tokio_tungstenite::tungstenite::Message as WsMessage;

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
/// Hard ceiling on decompressed payload size (`1 MiB`) to defeat zip bombs.
pub const MAX_WS_DECOMPRESSED_BYTES: usize = 1_048_576;
/// Client-side WebSocket maximum message size (`1 MiB`).
pub const WS_CLIENT_MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Client-side WebSocket maximum frame size (`1 MiB`).
pub const WS_CLIENT_MAX_FRAME_BYTES: usize = 1024 * 1024;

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

    fn encode_single_json(&mut self, json: String) -> Result<WsMessage, WsCodecError> {
        if !self.compression.is_enabled() || json.len() < self.compression.min_compress_bytes() {
            return Ok(WsMessage::Text(json.into()));
        }
        let compressed = self.compress(json.as_bytes())?;
        if self.compression == WsCompression::ZstdV2
            && compressed.len().saturating_add(1) >= json.len()
        {
            return Ok(WsMessage::Text(json.into()));
        }
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(WS_ZSTD_PREFIX_SINGLE);
        out.extend_from_slice(&compressed);
        Ok(WsMessage::Binary(out.into()))
    }

    /// Encodes a single [`ClientWsFrame`] according to this connection's compression mode.
    ///
    /// `ClientWsFrame::Hello` is always encoded as `WsMessage::Text`.
    pub fn encode_client_frame(
        &mut self,
        frame: &ClientWsFrame,
    ) -> Result<WsMessage, WsCodecError> {
        let json = serde_json::to_string(frame)?;
        if matches!(frame, ClientWsFrame::Hello { .. }) {
            return Ok(WsMessage::Text(json.into()));
        }
        self.encode_single_json(json)
    }

    /// Decodes an inbound server `WsMessage::Binary` payload using this connection's mode.
    ///
    /// Supports `0x01` (single `ServerWsFrame`) and `0x02` (`Vec<ServerWsFrame>`).
    pub fn decode_server_binary_frames(
        &mut self,
        payload: &[u8],
    ) -> Result<Vec<ServerWsFrame>, WsCodecError> {
        let Some((&prefix, rest)) = payload.split_first() else {
            return Err(WsCodecError::EmptyPayload);
        };
        match prefix {
            WS_ZSTD_PREFIX_SINGLE => {
                let decompressed = self.decompress_bounded(rest)?;
                let frame: ServerWsFrame = serde_json::from_slice(&decompressed)?;
                Ok(vec![frame])
            }
            WS_ZSTD_PREFIX_BATCH => {
                let decompressed = self.decompress_bounded(rest)?;
                let frames: Vec<ServerWsFrame> = serde_json::from_slice(&decompressed)?;
                Ok(frames)
            }
            other => Err(WsCodecError::UnknownPrefix(other)),
        }
    }
}

/// Encodes a single [`ClientWsFrame`] according to the negotiated [`WsCompression`] mode.
///
/// `ClientWsFrame::Hello` is always encoded as `WsMessage::Text` regardless of
/// `compression` to enforce the `Text -> Binary` handshake boundary.
pub fn encode_client_frame(
    frame: &ClientWsFrame,
    compression: WsCompression,
) -> Result<WsMessage, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.encode_client_frame(frame)
}

/// Decodes an inbound server `WsMessage::Binary` payload under the negotiated [`WsCompression`].
///
/// Supports `0x01` (single `ServerWsFrame`) and `0x02` (`Vec<ServerWsFrame>`).
pub fn decode_server_binary_frames(
    payload: &[u8],
    compression: WsCompression,
) -> Result<Vec<ServerWsFrame>, WsCodecError> {
    let mut codec = WsCodecState::new(compression)?;
    codec.decode_server_binary_frames(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_proto::ws::WS_CAP_ZSTD_V2;
    use rudis_proto::{MessageDto, WS_CAP_ZSTD_V1};
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn sample_message_created(body_len: usize, seq: i64) -> ServerWsFrame {
        sample_message_created_body("a".repeat(body_len), seq)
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
    fn encode_client_hello_is_always_text_and_small_frames_stay_text() {
        let hello = ClientWsFrame::Hello {
            ticket: "t".repeat(256),
            cursors: BTreeMap::new(),
            capabilities: vec![WS_CAP_ZSTD_V2.to_owned(), WS_CAP_ZSTD_V1.to_owned()],
        };
        assert!(matches!(
            encode_client_frame(&hello, WsCompression::ZstdV1).unwrap(),
            WsMessage::Text(_)
        ));
        assert!(matches!(
            encode_client_frame(&hello, WsCompression::ZstdV2).unwrap(),
            WsMessage::Text(_)
        ));

        let ping = ClientWsFrame::Ping { seq: 1 };
        assert!(matches!(
            encode_client_frame(&ping, WsCompression::ZstdV1).unwrap(),
            WsMessage::Text(_)
        ));
        assert!(matches!(
            encode_client_frame(&ping, WsCompression::ZstdV2).unwrap(),
            WsMessage::Text(_)
        ));
    }

    #[test]
    fn decode_server_binary_0x01_0x02_and_reject_invalid_prefix_and_zip_bomb() {
        for mode in [WsCompression::ZstdV1, WsCompression::ZstdV2] {
            let mut codec = WsCodecState::new(mode).unwrap();

            // 0x01 single frame
            let f1 = sample_message_created(256, 1);
            let raw_single = serde_json::to_vec(&f1).unwrap();
            let mut p1 = vec![WS_ZSTD_PREFIX_SINGLE];
            p1.extend_from_slice(&codec.compress(&raw_single).unwrap());
            assert_eq!(
                codec.decode_server_binary_frames(&p1).unwrap(),
                vec![f1.clone()]
            );

            // 0x02 batch frame
            let f2 = sample_message_created(256, 2);
            let raw_batch = serde_json::to_vec(&vec![f1.clone(), f2.clone()]).unwrap();
            let mut p2 = vec![WS_ZSTD_PREFIX_BATCH];
            p2.extend_from_slice(&codec.compress(&raw_batch).unwrap());
            assert_eq!(
                codec.decode_server_binary_frames(&p2).unwrap(),
                vec![f1, f2]
            );

            // Empty and unknown prefix
            assert!(matches!(
                codec.decode_server_binary_frames(&[]),
                Err(WsCodecError::EmptyPayload)
            ));
            assert!(matches!(
                codec.decode_server_binary_frames(&[0x99, 0x00]),
                Err(WsCodecError::UnknownPrefix(0x99))
            ));

            // Zip bomb: > 1 MiB zeros compresses tiny, must fail with DecompressedTooLarge
            let bomb_raw = vec![b'0'; MAX_WS_DECOMPRESSED_BYTES + 65_536];
            let mut bomb_payload = vec![WS_ZSTD_PREFIX_SINGLE];
            bomb_payload.extend_from_slice(&codec.compress(&bomb_raw).unwrap());
            assert!(matches!(
                codec.decode_server_binary_frames(&bomb_payload),
                Err(WsCodecError::DecompressedTooLarge)
            ));
        }
    }

    #[test]
    fn ws_zstd_v2_client_roundtrip_and_text_fallback_when_not_smaller() {
        let mut codec = WsCodecState::new(WsCompression::ZstdV2).unwrap();

        // CallPeerTelemetry is ~135 B JSON and compresses well with the static dictionary.
        let telemetry = ClientWsFrame::CallPeerTelemetry {
            call_id: Uuid::new_v4(),
            rtt_ms: 42,
            vad_threshold_db_tenths: Some(-400),
            mic_gain_permille: Some(1000),
        };
        let raw_len = serde_json::to_string(&telemetry).unwrap().len();
        let encoded = codec.encode_client_frame(&telemetry).unwrap();
        let WsMessage::Binary(ref bytes) = encoded else {
            panic!("expected binary frame for ws_zstd_v2 CallPeerTelemetry");
        };
        assert_eq!(bytes[0], WS_ZSTD_PREFIX_SINGLE);
        assert!(bytes.len() < raw_len);
        let decompressed = codec.decompress_bounded(&bytes[1..]).unwrap();
        let decoded: ClientWsFrame = serde_json::from_slice(&decompressed).unwrap();
        assert_eq!(decoded, telemetry);

        // Incompressible payload >= 64 bytes must fall back to WsMessage::Text.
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
        assert!(compressed.len() + 1 >= noisy.len());
        let encoded_noisy = codec.encode_single_json(noisy.clone()).unwrap();
        assert!(
            matches!(encoded_noisy, WsMessage::Text(ref t) if t.as_str() == noisy),
            "ZstdV2 must fall back to WsMessage::Text when compressed+1 >= raw"
        );

        // Typing is ~66 B: if emitted as Binary it must strictly shrink, otherwise Text.
        let typing = ClientWsFrame::Typing {
            chat_id: Uuid::new_v4(),
        };
        let typing_raw_len = serde_json::to_string(&typing).unwrap().len();
        match codec.encode_client_frame(&typing).unwrap() {
            WsMessage::Binary(bytes) => {
                assert_eq!(bytes[0], WS_ZSTD_PREFIX_SINGLE);
                assert!(bytes.len() < typing_raw_len);
                let dec = codec.decompress_bounded(&bytes[1..]).unwrap();
                assert_eq!(
                    serde_json::from_slice::<ClientWsFrame>(&dec).unwrap(),
                    typing
                );
            }
            WsMessage::Text(text) => {
                assert_eq!(
                    serde_json::from_str::<ClientWsFrame>(&text).unwrap(),
                    typing
                );
            }
            other => panic!("unexpected ws message: {other:?}"),
        }
    }

    #[test]
    fn ws_zstd_v2_compresses_typical_frames_better_than_v1_and_raw() {
        let samples = vec![
            sample_message_created_body("Привет, созвон через 5 минут?".to_string(), 1),
            sample_message_created_body("Sounds good, see you there!".to_string(), 2),
            ServerWsFrame::ReadReceipt {
                chat_id: Uuid::new_v4(),
                last_read_seq: 99,
                unread_count: 0,
            },
            ServerWsFrame::PresenceChanged {
                user_id: Uuid::new_v4(),
                online: true,
                last_seen_at: None,
            },
            ServerWsFrame::CallPeerTelemetry {
                call_id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                rtt_ms: 35,
                vad_threshold_db_tenths: Some(-400),
                mic_gain_permille: Some(1000),
            },
        ];

        let mut total_raw = 0usize;
        let mut total_v1 = 0usize;
        let mut total_v2 = 0usize;

        for frame in &samples {
            let raw = serde_json::to_vec(frame).unwrap();
            let v1 = compress_zstd(&raw).unwrap();
            let v2 = compress_zstd_v2(&raw).unwrap();
            total_raw += raw.len();
            total_v1 += v1.len();
            total_v2 += v2.len();

            assert_eq!(decompress_zstd_bounded(&v1).unwrap(), raw);
            assert_eq!(decompress_zstd_v2_bounded(&v2).unwrap(), raw);
        }

        assert!(
            total_v2 < total_v1,
            "expected ws_zstd_v2 ({total_v2} B) to beat ws_zstd_v1 ({total_v1} B)"
        );
        assert!(
            total_v2 < total_raw,
            "expected ws_zstd_v2 ({total_v2} B) to beat raw JSON ({total_raw} B)"
        );
    }
}
