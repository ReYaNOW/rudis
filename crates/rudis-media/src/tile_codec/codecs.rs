//! Per-tile encoders and decoders (`SolidFill`, `IndexedAa2Bit`, `IndexedPalette16Raw`,
//! `IndexedZstd`, `ZstdRgb`, and stripped-header `Vp8Tile`).

use std::io::Cursor;

use image_webp::vp8::Vp8Decoder;
use image_webp::{ColorType, EncoderParams, WebPEncoder};

use super::protocol::{
    BATCH_ENTRY_HEADER_LEN, BATCH_HEADER_LEN, INDEXED_AA2_RAW_BYTES, INDEXED_AA2BIT_BYTES,
    INDEXED_PACKED_PIXELS_BYTES, INDEXED_SUBMODE_AA2, INDEXED_SUBMODE_PALETTE16,
    MAX_INDEXED_PALETTE_LEN, SOLID_FILL_BYTES, TILE_RGB_BYTES, TileCodecError, TileCodecKind,
    compress_zstd_with, decompress_zstd_tile,
};
use super::{MAX_TILE_PACKET_SEND, TILE_SIZE};

const MAX_SINGLE_TILE_PAYLOAD: usize =
    MAX_TILE_PACKET_SEND - BATCH_HEADER_LEN - BATCH_ENTRY_HEADER_LEN;

#[derive(Debug, Clone)]
pub(crate) struct EncodedTile {
    pub(crate) codec: TileCodecKind,
    pub(crate) payload: Vec<u8>,
}

/// Encodes a `32x32` RGB8 tile using `SolidFill`, `IndexedAa2Bit` / `IndexedPalette16Raw`
/// (always preferred on `scale == 1`; selected on `scale == 2` when their zstd-compressed
/// wire estimate beats or ties `Vp8Tile`), `ZstdRgb`, and lossy `Vp8Tile`.
pub(crate) fn encode_best_tile_with_compressor(
    rgb: &[u8],
    quality: u8,
    scale: u8,
    mut compressor: Option<&mut zstd::bulk::Compressor<'static>>,
) -> Result<EncodedTile, TileCodecError> {
    if let Some(solid) = try_encode_solid_fill(rgb) {
        return Ok(EncodedTile {
            codec: TileCodecKind::SolidFill,
            payload: solid,
        });
    }

    if scale == 1 {
        if let Some(aa2bit) = try_encode_indexed_aa2bit(rgb) {
            return Ok(EncodedTile {
                codec: TileCodecKind::IndexedAa2Bit,
                payload: aa2bit,
            });
        }
        if let Some(pal16_raw) = try_encode_indexed_palette16_raw(rgb) {
            return Ok(EncodedTile {
                codec: TileCodecKind::IndexedPalette16Raw,
                payload: pal16_raw,
            });
        }
    } else if scale == 2 {
        let indexed = try_encode_indexed_aa2bit(rgb)
            .map(|p| (TileCodecKind::IndexedAa2Bit, p))
            .or_else(|| {
                try_encode_indexed_palette16_raw(rgb)
                    .map(|p| (TileCodecKind::IndexedPalette16Raw, p))
            });
        if let Some((codec, payload)) = indexed {
            let indexed_wire_est = compress_zstd_with(compressor.as_deref_mut(), &payload)
                .map_or(payload.len(), |c| c.len());
            let vp8_payload = encode_vp8_tile_raw(rgb, quality).ok();
            let vp8_beats_indexed = vp8_payload
                .as_ref()
                .is_some_and(|v| v.len() < indexed_wire_est);
            if !vp8_beats_indexed {
                return Ok(EncodedTile { codec, payload });
            }
            if let Some(v) = vp8_payload
                && v.len() <= MAX_SINGLE_TILE_PAYLOAD
            {
                return Ok(EncodedTile {
                    codec: TileCodecKind::Vp8Tile,
                    payload: v,
                });
            }
        }
    }

    let zstd_payload = compress_zstd_with(compressor, rgb);
    let vp8_payload = encode_vp8_tile_raw(rgb, quality).ok();
    select_legacy_tile(rgb, zstd_payload, vp8_payload)
}

#[cfg(test)]
pub(crate) fn encode_best_tile(
    rgb: &[u8],
    quality: u8,
    scale: u8,
) -> Result<EncodedTile, TileCodecError> {
    encode_best_tile_with_compressor(rgb, quality, scale, None)
}

#[cfg(test)]
pub(crate) fn encode_best_tile_legacy(
    rgb: &[u8],
    quality: u8,
) -> Result<EncodedTile, TileCodecError> {
    let zstd_payload = zstd::bulk::compress(rgb, 3).ok();
    let vp8_payload = encode_vp8_tile_raw(rgb, quality).ok();
    select_legacy_tile(rgb, zstd_payload, vp8_payload)
}

fn select_legacy_tile(
    rgb: &[u8],
    zstd_payload: Option<Vec<u8>>,
    vp8_payload: Option<Vec<u8>>,
) -> Result<EncodedTile, TileCodecError> {
    let best = match (zstd_payload, vp8_payload) {
        (Some(z), Some(v)) => {
            if z.len() <= v.len() {
                EncodedTile {
                    codec: TileCodecKind::ZstdRgb,
                    payload: z,
                }
            } else {
                EncodedTile {
                    codec: TileCodecKind::Vp8Tile,
                    payload: v,
                }
            }
        }
        (Some(z), None) => EncodedTile {
            codec: TileCodecKind::ZstdRgb,
            payload: z,
        },
        (None, Some(v)) => EncodedTile {
            codec: TileCodecKind::Vp8Tile,
            payload: v,
        },
        (None, None) => return Err(TileCodecError::EncodeFailed),
    };

    if best.payload.len() <= MAX_SINGLE_TILE_PAYLOAD {
        return Ok(best);
    }

    // Defensive fallback for pathological noise tiles: lower VP8 quality until it fits MTU.
    for fallback_q in [25u8, 10, 1] {
        if let Ok(v) = encode_vp8_tile_raw(rgb, fallback_q)
            && v.len() <= MAX_SINGLE_TILE_PAYLOAD
        {
            return Ok(EncodedTile {
                codec: TileCodecKind::Vp8Tile,
                payload: v,
            });
        }
    }

    Err(TileCodecError::PacketTooLarge)
}

/// Returns a 3-byte `[r, g, b]` payload if every pixel in the `32x32` RGB8 tile is within
/// `±2` of the tile's channel mean.
pub(crate) fn try_encode_solid_fill(rgb: &[u8]) -> Option<Vec<u8>> {
    if rgb.len() != TILE_RGB_BYTES {
        return None;
    }
    let pixels = rgb.as_chunks::<3>().0;
    let count = pixels.len() as u32;
    let mut sum_r = 0u32;
    let mut sum_g = 0u32;
    let mut sum_b = 0u32;
    for px in pixels {
        sum_r += u32::from(px[0]);
        sum_g += u32::from(px[1]);
        sum_b += u32::from(px[2]);
    }
    let half = count / 2;
    let mr = ((sum_r + half) / count) as u8;
    let mg = ((sum_g + half) / count) as u8;
    let mb = ((sum_b + half) / count) as u8;

    for px in pixels {
        if px[0].abs_diff(mr) > 2 || px[1].abs_diff(mg) > 2 || px[2].abs_diff(mb) > 2 {
            return None;
        }
    }
    Some(vec![mr, mg, mb])
}

/// Finds the two extreme RGB endpoints of a `32x32` tile via 2-pass Euclidean diameter.
fn find_rgb_diameter(pixels: &[[u8; 3]]) -> Option<([u8; 3], [u8; 3], i32)> {
    let p0 = *pixels.first()?;
    let dist_sq = |a: [u8; 3], b: [u8; 3]| -> i32 {
        let dr = i32::from(a[0]) - i32::from(b[0]);
        let dg = i32::from(a[1]) - i32::from(b[1]);
        let db = i32::from(a[2]) - i32::from(b[2]);
        dr * dr + dg * dg + db * db
    };

    let mut bg = p0;
    let mut best_d = -1i32;
    for &px in pixels {
        let d = dist_sq(px, p0);
        if d > best_d {
            best_d = d;
            bg = px;
        }
    }

    let mut fg = bg;
    let mut max_d = 0i32;
    for &px in pixels {
        let d = dist_sq(px, bg);
        if d > max_d {
            max_d = d;
            fg = px;
        }
    }
    if max_d == 0 {
        return None;
    }
    Some((bg, fg, max_d))
}

/// Attempts [`TileCodecKind::IndexedAa2Bit`]: 2-color 2-bit AA-blend (262 bytes raw,
/// compressed at batch level via `BATCH_FLAG_ZSTD_BODY`).
///
/// Accepts iff every pixel lies within `<= 18` perpendicular channel distance of the `[bg, fg]`
/// segment (rejecting 3+ color tiles), max 2-bit quantized error is within the theoretical
/// `max_span / 6` bound (+ margin), and mean quantized error `<= 6.5`.
pub(crate) fn try_encode_indexed_aa2bit(rgb: &[u8]) -> Option<Vec<u8>> {
    if rgb.len() != TILE_RGB_BYTES {
        return None;
    }
    let pixels = rgb.as_chunks::<3>().0;
    let (bg, fg, denom) = find_rgb_diameter(pixels)?;

    let dr = i32::from(fg[0]) - i32::from(bg[0]);
    let dg = i32::from(fg[1]) - i32::from(bg[1]);
    let db = i32::from(fg[2]) - i32::from(bg[2]);
    let half_denom = denom / 2;
    let denom64 = i64::from(denom);
    let half64 = denom64 / 2;
    let max_span = dr
        .unsigned_abs()
        .max(dg.unsigned_abs())
        .max(db.unsigned_abs()) as u8;
    // Uniform 2-bit quantization over [bg, fg] has inherent max error ceil(max_span / 6) at t=0.5.
    let max_quant_err = 22u8.max((max_span / 6).saturating_add(10));

    let lut = build_aa2bit_lut(bg, fg);
    let mut alphas = [0u8; 1024];
    let mut err_sum = 0u32;

    for (i, &px) in pixels.iter().enumerate() {
        let dot = (i32::from(px[0]) - i32::from(bg[0])) * dr
            + (i32::from(px[1]) - i32::from(bg[1])) * dg
            + (i32::from(px[2]) - i32::from(bg[2])) * db;
        let t_num = i64::from(dot.clamp(0, denom));
        let inv_t = denom64 - t_num;
        let proj_r = (i64::from(bg[0]) * inv_t + i64::from(fg[0]) * t_num + half64) / denom64;
        let proj_g = (i64::from(bg[1]) * inv_t + i64::from(fg[1]) * t_num + half64) / denom64;
        let proj_b = (i64::from(bg[2]) * inv_t + i64::from(fg[2]) * t_num + half64) / denom64;
        let perp_err = (i64::from(px[0]) - proj_r)
            .abs()
            .max((i64::from(px[1]) - proj_g).abs())
            .max((i64::from(px[2]) - proj_b).abs());
        if perp_err > 18 {
            return None;
        }

        let alpha = if dot <= 0 {
            0usize
        } else {
            ((dot * 3 + half_denom) / denom).min(3) as usize
        };
        let recon = lut[alpha];
        let err = px[0]
            .abs_diff(recon[0])
            .max(px[1].abs_diff(recon[1]))
            .max(px[2].abs_diff(recon[2]));
        if err > max_quant_err {
            return None;
        }
        err_sum += u32::from(err);
        alphas[i] = alpha as u8;
    }

    // mean error <= 6.5 <=> err_sum * 2 <= 1024 * 13
    if err_sum * 2 > (pixels.len() as u32) * 13 {
        return None;
    }

    let mut out = Vec::with_capacity(INDEXED_AA2BIT_BYTES);
    out.extend_from_slice(&bg);
    out.extend_from_slice(&fg);
    for quad in alphas.as_chunks::<4>().0 {
        out.push(
            (quad[0] & 0x03)
                | ((quad[1] & 0x03) << 2)
                | ((quad[2] & 0x03) << 4)
                | ((quad[3] & 0x03) << 6),
        );
    }
    Some(out)
}

#[inline]
fn build_aa2bit_lut(bg: [u8; 3], fg: [u8; 3]) -> [[u8; 3]; 4] {
    let bg_u32 = [u32::from(bg[0]), u32::from(bg[1]), u32::from(bg[2])];
    let fg_u32 = [u32::from(fg[0]), u32::from(fg[1]), u32::from(fg[2])];
    let blend = |a: u32| -> [u8; 3] {
        let inv = 3 - a;
        [
            ((bg_u32[0] * inv + fg_u32[0] * a + 1) / 3) as u8,
            ((bg_u32[1] * inv + fg_u32[1] * a + 1) / 3) as u8,
            ((bg_u32[2] * inv + fg_u32[2] * a + 1) / 3) as u8,
        ]
    };
    [bg, blend(1), blend(2), fg]
}

/// Attempts `IndexedZstd` submode `0x00` (2-color 4-bit AA-blend) for crisp anti-aliased text/UI.
///
/// Kept as per-tile zstd fallback/compatibility helper alongside [`try_encode_indexed_aa2bit`].
#[cfg(test)]
pub(crate) fn try_encode_indexed_aa2(rgb: &[u8]) -> Option<Vec<u8>> {
    if rgb.len() != TILE_RGB_BYTES {
        return None;
    }
    let pixels = rgb.as_chunks::<3>().0;
    let (bg, fg, denom) = find_rgb_diameter(pixels)?;

    let dr = i32::from(fg[0]) - i32::from(bg[0]);
    let dg = i32::from(fg[1]) - i32::from(bg[1]);
    let db = i32::from(fg[2]) - i32::from(bg[2]);
    let half_denom = denom / 2;

    let bg_u32 = [u32::from(bg[0]), u32::from(bg[1]), u32::from(bg[2])];
    let fg_u32 = [u32::from(fg[0]), u32::from(fg[1]), u32::from(fg[2])];

    let mut alphas = [0u8; 1024];
    let mut err_sum = 0u32;
    for (i, &px) in pixels.iter().enumerate() {
        let dot = (i32::from(px[0]) - i32::from(bg[0])) * dr
            + (i32::from(px[1]) - i32::from(bg[1])) * dg
            + (i32::from(px[2]) - i32::from(bg[2])) * db;
        let alpha = if dot <= 0 {
            0u32
        } else {
            ((dot * 15 + half_denom) / denom).min(15) as u32
        };
        let inv = 15 - alpha;
        let rr = ((bg_u32[0] * inv + fg_u32[0] * alpha + 7) / 15) as u8;
        let rg = ((bg_u32[1] * inv + fg_u32[1] * alpha + 7) / 15) as u8;
        let rb = ((bg_u32[2] * inv + fg_u32[2] * alpha + 7) / 15) as u8;

        let err = px[0]
            .abs_diff(rr)
            .max(px[1].abs_diff(rg))
            .max(px[2].abs_diff(rb));
        if err > 14 {
            return None;
        }
        err_sum += u32::from(err);
        alphas[i] = alpha as u8;
    }

    // mean error <= 3.5 <=> err_sum * 2 <= 1024 * 7
    if err_sum * 2 > (pixels.len() as u32) * 7 {
        return None;
    }

    let mut raw = Vec::with_capacity(INDEXED_AA2_RAW_BYTES);
    raw.push(INDEXED_SUBMODE_AA2);
    raw.extend_from_slice(&bg);
    raw.extend_from_slice(&fg);
    for pair in alphas.as_chunks::<2>().0 {
        raw.push((pair[0] & 0x0F) | ((pair[1] & 0x0F) << 4));
    }

    zstd::bulk::compress(&raw, 3).ok()
}

/// Attempts [`TileCodecKind::IndexedPalette16Raw`] (`<=16`-color palette without per-tile zstd).
///
/// Payload layout: `[palette_len(1), palette_rgb(len*3), packed_4bit(512)]`.
/// First tries tight `±6` per-channel clustering (keeps sharp UI lossless/exact); if AA blends
/// of 3+ colors (e.g. dark bg + white text + blue link) exceed 16 clusters, retries with `±12`
/// and then `±16` so colored text stays crisp without falling back to chroma-subsampled VP8.
pub(crate) fn try_encode_indexed_palette16_raw(rgb: &[u8]) -> Option<Vec<u8>> {
    try_encode_indexed_palette16_raw_with_tol(rgb, 6)
        .or_else(|| try_encode_indexed_palette16_raw_with_tol(rgb, 12))
        .or_else(|| try_encode_indexed_palette16_raw_with_tol(rgb, 16))
}

/// Attempts legacy `IndexedZstd` submode `0x01` (per-tile zstd-compressed `<=16`-color palette).
#[cfg(test)]
pub(crate) fn try_encode_indexed_palette16(rgb: &[u8]) -> Option<Vec<u8>> {
    let body = try_encode_indexed_palette16_raw(rgb)?;
    let mut raw = Vec::with_capacity(1 + body.len());
    raw.push(INDEXED_SUBMODE_PALETTE16);
    raw.extend_from_slice(&body);
    zstd::bulk::compress(&raw, 3).ok()
}

fn try_encode_indexed_palette16_raw_with_tol(rgb: &[u8], tol: u8) -> Option<Vec<u8>> {
    if rgb.len() != TILE_RGB_BYTES {
        return None;
    }
    let pixels = rgb.as_chunks::<3>().0;
    let mut seeds = [[0u8; 3]; MAX_INDEXED_PALETTE_LEN];
    let mut sums = [[0u32; 4]; MAX_INDEXED_PALETTE_LEN];
    let mut palette_len = 0usize;
    let mut indices = [0u8; 1024];

    for (i, &px) in pixels.iter().enumerate() {
        let mut best_idx: Option<usize> = None;
        let mut best_dist = u32::MAX;
        for (p_idx, seed) in seeds.iter().enumerate().take(palette_len) {
            let dr = px[0].abs_diff(seed[0]);
            let dg = px[1].abs_diff(seed[1]);
            let db = px[2].abs_diff(seed[2]);
            if dr <= tol && dg <= tol && db <= tol {
                let d = u32::from(dr) * u32::from(dr)
                    + u32::from(dg) * u32::from(dg)
                    + u32::from(db) * u32::from(db);
                if d < best_dist {
                    best_dist = d;
                    best_idx = Some(p_idx);
                    if d == 0 {
                        break;
                    }
                }
            }
        }

        let assigned = if let Some(idx) = best_idx {
            idx
        } else {
            if palette_len >= MAX_INDEXED_PALETTE_LEN {
                return None;
            }
            let idx = palette_len;
            seeds[idx] = px;
            palette_len += 1;
            idx
        };

        sums[assigned][0] += u32::from(px[0]);
        sums[assigned][1] += u32::from(px[1]);
        sums[assigned][2] += u32::from(px[2]);
        sums[assigned][3] += 1;
        indices[i] = assigned as u8;
    }

    if palette_len == 0 {
        return None;
    }

    let mut raw = Vec::with_capacity(1 + palette_len * 3 + INDEXED_PACKED_PIXELS_BYTES);
    raw.push(palette_len as u8);
    for sum in sums.iter().take(palette_len) {
        let cnt = sum[3].max(1);
        let half = cnt / 2;
        raw.push(((sum[0] + half) / cnt) as u8);
        raw.push(((sum[1] + half) / cnt) as u8);
        raw.push(((sum[2] + half) / cnt) as u8);
    }
    for pair in indices.as_chunks::<2>().0 {
        raw.push((pair[0] & 0x0F) | ((pair[1] & 0x0F) << 4));
    }

    Some(raw)
}

/// Encodes a `32x32` RGB8 block via `image_webp::WebPEncoder` (`ColorType::Rgb8`, `use_lossy: true`)
/// and strips the 20-byte RIFF/WebP header + optional trailing RIFF padding byte.
pub(crate) fn encode_vp8_tile_raw(rgb: &[u8], quality: u8) -> Result<Vec<u8>, TileCodecError> {
    if rgb.len() != TILE_RGB_BYTES {
        return Err(TileCodecError::InvalidPayload);
    }
    let mut buf = Vec::with_capacity(512);
    let mut enc = WebPEncoder::new(&mut buf);
    let mut params = EncoderParams::default();
    params.use_lossy = true;
    // Clamp <= 100 because image-webp 0.2.5 panics on lossy_quality > 100.
    params.lossy_quality = quality.min(100);
    enc.set_params(params);
    enc.encode(rgb, TILE_SIZE, TILE_SIZE, ColorType::Rgb8)
        .map_err(|_| TileCodecError::EncodeFailed)?;

    if buf.len() <= 20 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" || &buf[12..16] != b"VP8 "
    {
        return Err(TileCodecError::EncodeFailed);
    }
    let vp8_len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
    let vp8_end = 20usize
        .checked_add(vp8_len)
        .ok_or(TileCodecError::EncodeFailed)?;
    if vp8_len == 0 || vp8_end > buf.len() {
        return Err(TileCodecError::EncodeFailed);
    }
    Ok(buf[20..vp8_end].to_vec())
}

/// Decodes a 3-byte `SolidFill` tile payload (`[r, g, b]`) into `32x32` RGB8.
pub(crate) fn decode_solid_fill_tile(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    if payload.len() != SOLID_FILL_BYTES {
        return Err(TileCodecError::InvalidPayload);
    }
    let [r, g, b] = [payload[0], payload[1], payload[2]];
    let mut rgb = vec![0u8; TILE_RGB_BYTES];
    for px in rgb.as_chunks_mut::<3>().0 {
        px[0] = r;
        px[1] = g;
        px[2] = b;
    }
    Ok(rgb)
}

/// Decodes a 262-byte `IndexedAa2Bit` tile payload (`[bg_rgb(3), fg_rgb(3), 256B packed 2-bit]`)
/// into `32x32` RGB8.
pub(crate) fn decode_indexed_aa2bit_tile(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    if payload.len() != INDEXED_AA2BIT_BYTES {
        return Err(TileCodecError::InvalidPayload);
    }
    let bg = [payload[0], payload[1], payload[2]];
    let fg = [payload[3], payload[4], payload[5]];
    let lut = build_aa2bit_lut(bg, fg);
    let packed = &payload[6..];

    let mut rgb = vec![0u8; TILE_RGB_BYTES];
    let mut out_off = 0usize;
    for &byte in packed {
        let p0 = lut[usize::from(byte & 0x03)];
        let p1 = lut[usize::from((byte >> 2) & 0x03)];
        let p2 = lut[usize::from((byte >> 4) & 0x03)];
        let p3 = lut[usize::from((byte >> 6) & 0x03)];
        rgb[out_off..out_off + 3].copy_from_slice(&p0);
        rgb[out_off + 3..out_off + 6].copy_from_slice(&p1);
        rgb[out_off + 6..out_off + 9].copy_from_slice(&p2);
        rgb[out_off + 9..out_off + 12].copy_from_slice(&p3);
        out_off += 12;
    }
    Ok(rgb)
}

/// Decodes a `zstd`-compressed `IndexedZstd` tile payload into `32x32` RGB8.
///
/// Supports:
/// - Submode `0x00`: 2-color 4-bit AA-blend (`[0x00, bg_rgb(3), fg_rgb(3), packed_4bit(512)]`).
/// - Submode `0x01`: `1..=16`-color palette (`[0x01, palette_len, palette_rgb(len*3), packed_4bit(512)]`).
pub(crate) fn decode_indexed_zstd_tile(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    let raw = decompress_zstd_tile(payload)?;
    let Some(&submode) = raw.first() else {
        return Err(TileCodecError::InvalidPayload);
    };

    match submode {
        INDEXED_SUBMODE_AA2 => {
            if raw.len() != INDEXED_AA2_RAW_BYTES {
                return Err(TileCodecError::InvalidPayload);
            }
            let bg = [u32::from(raw[1]), u32::from(raw[2]), u32::from(raw[3])];
            let fg = [u32::from(raw[4]), u32::from(raw[5]), u32::from(raw[6])];
            let packed = &raw[7..];

            let mut rgb = vec![0u8; TILE_RGB_BYTES];
            let mut out_off = 0usize;
            for &byte in packed {
                let a0 = u32::from(byte & 0x0F);
                let a1 = u32::from(byte >> 4);
                let inv0 = 15 - a0;
                let inv1 = 15 - a1;
                rgb[out_off] = ((bg[0] * inv0 + fg[0] * a0 + 7) / 15) as u8;
                rgb[out_off + 1] = ((bg[1] * inv0 + fg[1] * a0 + 7) / 15) as u8;
                rgb[out_off + 2] = ((bg[2] * inv0 + fg[2] * a0 + 7) / 15) as u8;
                rgb[out_off + 3] = ((bg[0] * inv1 + fg[0] * a1 + 7) / 15) as u8;
                rgb[out_off + 4] = ((bg[1] * inv1 + fg[1] * a1 + 7) / 15) as u8;
                rgb[out_off + 5] = ((bg[2] * inv1 + fg[2] * a1 + 7) / 15) as u8;
                out_off += 6;
            }
            Ok(rgb)
        }
        INDEXED_SUBMODE_PALETTE16 => decode_indexed_palette16_raw_tile(&raw[1..]),
        _ => Err(TileCodecError::InvalidPayload),
    }
}

/// Decodes an uncompressed `IndexedPalette16Raw` tile payload
/// (`[palette_len(1), palette_rgb(len*3), packed_4bit(512)]`) into `32x32` RGB8.
pub(crate) fn decode_indexed_palette16_raw_tile(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    let Some(&plen_u8) = payload.first() else {
        return Err(TileCodecError::InvalidPayload);
    };
    let palette_len = usize::from(plen_u8);
    if palette_len == 0 || palette_len > MAX_INDEXED_PALETTE_LEN {
        return Err(TileCodecError::InvalidPayload);
    }
    let pal_bytes_len = palette_len * 3;
    let expected_len = 1 + pal_bytes_len + INDEXED_PACKED_PIXELS_BYTES;
    if payload.len() != expected_len {
        return Err(TileCodecError::InvalidPayload);
    }
    let pal = &payload[1..1 + pal_bytes_len];
    let packed = &payload[1 + pal_bytes_len..];

    let mut rgb = vec![0u8; TILE_RGB_BYTES];
    let mut out_off = 0usize;
    for &byte in packed {
        let idx0 = usize::from(byte & 0x0F);
        let idx1 = usize::from(byte >> 4);
        if idx0 >= palette_len || idx1 >= palette_len {
            return Err(TileCodecError::InvalidPayload);
        }
        let p0 = idx0 * 3;
        let p1 = idx1 * 3;
        rgb[out_off] = pal[p0];
        rgb[out_off + 1] = pal[p0 + 1];
        rgb[out_off + 2] = pal[p0 + 2];
        rgb[out_off + 3] = pal[p1];
        rgb[out_off + 4] = pal[p1 + 1];
        rgb[out_off + 5] = pal[p1 + 2];
        out_off += 6;
    }
    Ok(rgb)
}

/// Decodes a raw VP8 keyframe bitstream (without RIFF/WebP header) into `32x32` RGB8.
///
/// Validates the 10-byte RFC-6386 keyframe header BEFORE calling `Vp8Decoder` so
/// forged oversized dimensions cannot trigger large allocations.
pub(crate) fn decode_vp8_tile_raw(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    if payload.len() < 10 {
        return Err(TileCodecError::InvalidPayload);
    }
    // Bit 0 == 0 indicates a VP8 keyframe.
    if (payload[0] & 0x01) != 0 {
        return Err(TileCodecError::InvalidPayload);
    }
    // RFC-6386 keyframe start code.
    if payload[3] != 0x9d || payload[4] != 0x01 || payload[5] != 0x2a {
        return Err(TileCodecError::InvalidPayload);
    }
    let header_w = u16::from_le_bytes([payload[6], payload[7]]) & 0x3fff;
    let header_h = u16::from_le_bytes([payload[8], payload[9]]) & 0x3fff;
    if header_w != TILE_SIZE as u16 || header_h != TILE_SIZE as u16 {
        return Err(TileCodecError::InvalidGeometry);
    }
    let frame_tag =
        u32::from(payload[0]) | (u32::from(payload[1]) << 8) | (u32::from(payload[2]) << 16);
    let first_part_size = (frame_tag >> 5) as usize;
    if first_part_size == 0 || 10usize.saturating_add(first_part_size) > payload.len() {
        return Err(TileCodecError::InvalidPayload);
    }

    let frame = Vp8Decoder::decode_frame(Cursor::new(payload))
        .map_err(|_| TileCodecError::InvalidPayload)?;
    if frame.width != TILE_SIZE as u16 || frame.height != TILE_SIZE as u16 {
        return Err(TileCodecError::InvalidGeometry);
    }

    let w = TILE_SIZE as usize;
    let h = TILE_SIZE as usize;
    let chroma_w = w / 2;
    let chroma_h = h / 2;
    if frame.ybuf.len() < w * h
        || frame.ubuf.len() < chroma_w * chroma_h
        || frame.vbuf.len() < chroma_w * chroma_h
    {
        return Err(TileCodecError::InvalidPayload);
    }

    let mut rgb = vec![0u8; TILE_RGB_BYTES];
    for y in 0..h {
        let cy = y / 2;
        for x in 0..w {
            let cx = x / 2;
            let yv = frame.ybuf[y * w + x];
            let uv = frame.ubuf[cy * chroma_w + cx];
            let vv = frame.vbuf[cy * chroma_w + cx];
            let off = (y * w + x) * 3;
            rgb[off] = yuv_to_r(yv, vv);
            rgb[off + 1] = yuv_to_g(yv, uv, vv);
            rgb[off + 2] = yuv_to_b(yv, uv);
        }
    }
    Ok(rgb)
}

#[inline]
fn mulhi(v: u8, coeff: u16) -> i32 {
    ((u32::from(v) * u32::from(coeff)) >> 8) as i32
}

#[inline]
fn clip_yuv(v: i32) -> u8 {
    (v >> 6).clamp(0, 255) as u8
}

#[inline]
fn yuv_to_r(y: u8, v: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) + mulhi(v, 26149) - 14234)
}

#[inline]
fn yuv_to_g(y: u8, u: u8, v: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) - mulhi(u, 6419) - mulhi(v, 13320) + 8708)
}

#[inline]
fn yuv_to_b(y: u8, u: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) + mulhi(u, 33050) - 17685)
}
