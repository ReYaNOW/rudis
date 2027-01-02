use std::time::{Duration, Instant};

use uuid::Uuid;

use super::TILE_SIZE;
use super::codecs::{
    decode_indexed_aa2bit_tile, decode_indexed_palette16_raw_tile, decode_indexed_zstd_tile,
    decode_solid_fill_tile, decode_vp8_tile_raw, encode_best_tile, encode_best_tile_legacy,
    encode_best_tile_with_compressor, try_encode_indexed_aa2, try_encode_indexed_aa2bit,
    try_encode_indexed_palette16, try_encode_indexed_palette16_raw, try_encode_solid_fill,
};
use super::decoder::TileDecoder;
use super::encoder::{TileEncoder, TileSubscriberParams};
use super::protocol::{
    BATCH_FLAG_ZSTD_BODY, BATCH_HEADER_LEN, INDEXED_AA2BIT_BYTES, INDEXED_PACKED_PIXELS_BYTES,
    INDEXED_SUBMODE_AA2, INDEXED_SUBMODE_PALETTE16, MAX_BATCH_DECOMPRESSED_BYTES,
    PACKET_TYPE_BATCH, PACKET_TYPE_SCROLL, SCROLL_PACKET_LEN, ScrollShift, TILE_MAGIC,
    TILE_RGB_BYTES, TileBatch, TileCodecError, TileCodecKind, TileEntry, decompress_zstd_tile,
};

fn make_solid_tile(rgb: [u8; 3]) -> Vec<u8> {
    let mut out = vec![0u8; TILE_RGB_BYTES];
    for px in out.as_chunks_mut::<3>().0 {
        *px = rgb;
    }
    out
}

fn make_aa_text_tile(bg: [u8; 3], fg: [u8; 3]) -> Vec<u8> {
    let mut out = make_solid_tile(bg);
    // Draw a crisp anti-aliased letter-like stroke pattern across 32x32.
    for y in 4..28usize {
        for x in 4..28usize {
            let alpha: u32 = if (x == 8 || x == 9 || y == 14 || y == 15)
                || ((14..=22).contains(&x) && (y == 6 || y == 24 || x == 18))
            {
                15
            } else if x == 7 || x == 10 || y == 13 || y == 16 || x == 17 || x == 19 {
                7
            } else if x == 6 || x == 11 {
                3
            } else {
                0
            };
            let inv = 15 - alpha;
            let off = (y * 32 + x) * 3;
            out[off] = ((u32::from(bg[0]) * inv + u32::from(fg[0]) * alpha + 7) / 15) as u8;
            out[off + 1] = ((u32::from(bg[1]) * inv + u32::from(fg[1]) * alpha + 7) / 15) as u8;
            out[off + 2] = ((u32::from(bg[2]) * inv + u32::from(fg[2]) * alpha + 7) / 15) as u8;
        }
    }
    out
}

fn make_palette16_ui_tile() -> Vec<u8> {
    let palette: [[u8; 3]; 6] = [
        [24, 26, 32],    // dark bg
        [40, 44, 56],    // card bg
        [230, 234, 240], // white text
        [100, 180, 255], // blue keyword
        [130, 220, 130], // green string
        [245, 160, 80],  // orange badge
    ];
    let mut out = vec![0u8; TILE_RGB_BYTES];
    for y in 0..32usize {
        for x in 0..32usize {
            let color = if !(2..30).contains(&y) || !(2..30).contains(&x) {
                palette[0]
            } else if y < 8 {
                palette[1]
            } else if y < 14 && x % 4 < 2 {
                palette[3]
            } else if y < 20 && (x + y) % 5 < 2 {
                palette[4]
            } else if y < 26 && (10..=22).contains(&x) {
                palette[5]
            } else if x % 3 == 0 {
                palette[2]
            } else {
                palette[1]
            };
            let off = (y * 32 + x) * 3;
            out[off..off + 3].copy_from_slice(&color);
        }
    }
    out
}

#[test]
fn solid_fill_roundtrip_and_tolerance() {
    let mut tile = make_solid_tile([30, 34, 42]);
    // Perturb within ±2 of mean.
    tile[0] = 32;
    tile[1] = 32;
    tile[2] = 44;
    tile[3] = 28;
    tile[4] = 36;
    tile[5] = 40;

    let payload = try_encode_solid_fill(&tile).expect("within ±2 tolerance");
    assert_eq!(payload.len(), 3);
    assert_eq!(payload, vec![30, 34, 42]);

    let decoded = decode_solid_fill_tile(&payload).expect("decode solid fill");
    assert_eq!(decoded.len(), TILE_RGB_BYTES);
    assert!(
        decoded
            .as_chunks::<3>()
            .0
            .iter()
            .all(|&px| px == [30, 34, 42])
    );

    // Perturb by 3 -> must NOT match SolidFill.
    tile[0] = 34;
    assert!(try_encode_solid_fill(&tile).is_none());

    // Wire roundtrip through TileBatch + TileDecoder (including edge clipping on 40x20).
    let batch = TileBatch {
        stream_epoch: 1,
        frame_w: 40,
        frame_h: 20,
        tile_size: TILE_SIZE as u8,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::SolidFill,
            scale: 1,
            payload,
        }],
    };
    let wire = batch.encode().expect("encode batch");
    let mut dec = TileDecoder::new();
    assert!(dec.on_packet(&wire, Instant::now()).expect("decode batch"));
    let (rgba, w, h) = dec.rgba_frame().expect("frame present");
    assert_eq!((w, h), (40, 20));
    assert_eq!(&rgba[0..4], &[30, 34, 42, 255]);
}

#[test]
fn indexed_zstd_aa2_roundtrip() {
    let tile = make_aa_text_tile([24, 26, 32], [235, 240, 245]);
    let payload = try_encode_indexed_aa2(&tile).expect("AA2 should encode crisp text");
    assert!(
        payload.len() < 180,
        "expected compact zstd AA2 payload, got {} B",
        payload.len()
    );

    let decoded = decode_indexed_zstd_tile(&payload).expect("decode AA2");
    assert_eq!(decoded.len(), TILE_RGB_BYTES);

    let mut max_err = 0u8;
    for (a, b) in tile.iter().zip(decoded.iter()) {
        max_err = max_err.max(a.abs_diff(*b));
    }
    assert!(
        max_err <= 2,
        "exact 4-bit AA tile should roundtrip within ±2, got {max_err}"
    );

    // Ensure encode_best_tile picks IndexedAa2Bit (or IndexedZstd/ZstdRgb), never VP8.
    let best = encode_best_tile(&tile, 45, 1).expect("encode_best_tile");
    assert!(
        matches!(
            best.codec,
            TileCodecKind::IndexedAa2Bit | TileCodecKind::IndexedZstd | TileCodecKind::ZstdRgb
        ),
        "unexpected codec {:?}",
        best.codec
    );
}

#[test]
fn indexed_aa2bit_roundtrip_and_negative_cases() {
    let tile = make_aa_text_tile([24, 26, 32], [235, 240, 245]);
    let payload = try_encode_indexed_aa2bit(&tile).expect("AA2Bit should encode crisp text");
    assert_eq!(payload.len(), INDEXED_AA2BIT_BYTES);

    let decoded = decode_indexed_aa2bit_tile(&payload).expect("decode AA2Bit");
    assert_eq!(decoded.len(), TILE_RGB_BYTES);

    let mut max_err = 0u8;
    for (a, b) in tile.iter().zip(decoded.iter()) {
        max_err = max_err.max(a.abs_diff(*b));
    }
    // 2-bit uniform LUT over contrast ~214 has theoretical max quantization error ceil(214/6)=36.
    assert!(
        max_err <= 45,
        "AA2Bit max channel error must be <= 45, got {max_err}"
    );

    // encode_best_tile must prefer IndexedAa2Bit for text tiles.
    let best = encode_best_tile(&tile, 45, 1).expect("encode_best_tile");
    assert_eq!(best.codec, TileCodecKind::IndexedAa2Bit);

    // Negative length checks.
    assert_eq!(
        decode_indexed_aa2bit_tile(&vec![0u8; INDEXED_AA2BIT_BYTES - 1]),
        Err(TileCodecError::InvalidPayload)
    );
    assert_eq!(
        decode_indexed_aa2bit_tile(&vec![0u8; INDEXED_AA2BIT_BYTES + 1]),
        Err(TileCodecError::InvalidPayload)
    );
}

#[test]
fn batch_zstd_roundtrip_and_zip_bomb_protection() {
    let text_tile = make_aa_text_tile([24, 26, 32], [235, 240, 245]);
    let aa2bit = try_encode_indexed_aa2bit(&text_tile).expect("aa2bit");

    // 12 AA2Bit entries (12 * 270 = 3240 B raw) exceed 1200 B uncompressed,
    // but compress into a single <= 1200 B batch with BATCH_FLAG_ZSTD_BODY.
    let entries: Vec<TileEntry> = (0..12u16)
        .map(|i| TileEntry {
            tile_idx: i,
            tile_ver: 1,
            codec: TileCodecKind::IndexedAa2Bit,
            scale: 1,
            payload: aa2bit.clone(),
        })
        .collect();

    let batch = TileBatch {
        stream_epoch: 3,
        frame_w: 1280,
        frame_h: 720,
        tile_size: TILE_SIZE as u8,
        flags: BATCH_FLAG_ZSTD_BODY,
        entries,
    };

    let wire = batch.encode().expect("zstd batch encode");
    assert!(wire.len() <= 1200, "wire len {} > 1200", wire.len());
    assert!(
        wire.len() < 400,
        "expected strong cross-tile zstd compression, got {} B",
        wire.len()
    );
    let decoded = TileBatch::decode(&wire).expect("zstd batch decode");
    assert_eq!(decoded, batch);

    // Corrupt zstd body must return InvalidPayload.
    let mut corrupt = wire[..BATCH_HEADER_LEN].to_vec();
    corrupt.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(
        TileBatch::decode(&corrupt),
        Err(TileCodecError::InvalidPayload)
    );

    // Zip-bomb (> MAX_BATCH_DECOMPRESSED_BYTES = 16_384) must return ZipBomb.
    let bomb_body =
        zstd::bulk::compress(&vec![0u8; MAX_BATCH_DECOMPRESSED_BYTES + 4096], 3).expect("bomb");
    let mut bomb_pkt = wire[..BATCH_HEADER_LEN].to_vec();
    bomb_pkt.extend_from_slice(&bomb_body);
    assert_eq!(TileBatch::decode(&bomb_pkt), Err(TileCodecError::ZipBomb));
}

#[test]
fn indexed_zstd_palette16_roundtrip() {
    let tile = make_palette16_ui_tile();
    // Multi-color syntax tile should fail AA2 and succeed in Palette16.
    assert!(try_encode_indexed_aa2(&tile).is_none());
    let payload = try_encode_indexed_palette16(&tile).expect("Palette16 should encode 6-color UI");
    assert!(
        payload.len() < 260,
        "expected compact Palette16 payload, got {} B",
        payload.len()
    );

    let decoded = decode_indexed_zstd_tile(&payload).expect("decode Palette16");
    assert_eq!(
        decoded, tile,
        "exact 6-color palette tile must roundtrip losslessly"
    );

    // 3-color anti-aliased link tile (dark bg + white text + blue link) must reject 2-color
    // AA2Bit and be encoded crisply via IndexedZstd (Palette16) or ZstdRgb, never blurry VP8.
    let bg = [24u8, 26, 32];
    let white = [235u8, 240, 245];
    let blue = [100u8, 180, 255];
    let mut link_tile = make_solid_tile(bg);
    for y in 4..28usize {
        for x in 2..30usize {
            let (fg, alpha) = if y < 14 {
                let a: u32 = if (x % 4 == 0) || y == 8 {
                    15
                } else if x % 4 == 1 || y == 7 || y == 9 {
                    8
                } else if x % 4 == 2 {
                    4
                } else {
                    0
                };
                (white, a)
            } else {
                let a: u32 = if (x % 3 == 0) || y == 20 {
                    15
                } else if x % 3 == 1 || y == 19 || y == 21 {
                    9
                } else if y == 22 {
                    5
                } else {
                    0
                };
                (blue, a)
            };
            let inv = 15 - alpha;
            let off = (y * 32 + x) * 3;
            link_tile[off] = ((u32::from(bg[0]) * inv + u32::from(fg[0]) * alpha + 7) / 15) as u8;
            link_tile[off + 1] =
                ((u32::from(bg[1]) * inv + u32::from(fg[1]) * alpha + 7) / 15) as u8;
            link_tile[off + 2] =
                ((u32::from(bg[2]) * inv + u32::from(fg[2]) * alpha + 7) / 15) as u8;
        }
    }
    assert!(
        try_encode_indexed_aa2bit(&link_tile).is_none(),
        "3-color AA link tile must not collapse to 2-color AA2Bit"
    );
    let best = encode_best_tile(&link_tile, 45, 1).expect("encode 3-color link tile");
    assert!(
        matches!(
            best.codec,
            TileCodecKind::IndexedPalette16Raw
                | TileCodecKind::IndexedZstd
                | TileCodecKind::ZstdRgb
        ),
        "3-color AA link tile should use IndexedPalette16Raw/IndexedZstd/ZstdRgb, got {:?}",
        best.codec
    );
}

#[test]
fn solid_fill_and_indexed_zstd_negative_cases() {
    // SolidFill invalid lengths.
    assert_eq!(
        decode_solid_fill_tile(&[]),
        Err(TileCodecError::InvalidPayload)
    );
    assert_eq!(
        decode_solid_fill_tile(&[1, 2]),
        Err(TileCodecError::InvalidPayload)
    );
    assert_eq!(
        decode_solid_fill_tile(&[1, 2, 3, 4]),
        Err(TileCodecError::InvalidPayload)
    );

    // IndexedZstd corrupt zstd bytes.
    assert_eq!(
        decode_indexed_zstd_tile(&[0xDE, 0xAD, 0xBE, 0xEF]),
        Err(TileCodecError::InvalidPayload)
    );

    // Empty decompressed payload.
    let empty_zstd = zstd::bulk::compress(&[], 3).expect("compress empty");
    assert_eq!(
        decode_indexed_zstd_tile(&empty_zstd),
        Err(TileCodecError::InvalidPayload)
    );

    // Invalid submode (0x02, 0xFF).
    for bad_sub in [0x02u8, 0xFF] {
        let mut raw = vec![bad_sub];
        raw.extend_from_slice(&[0u8; 518]);
        let comp = zstd::bulk::compress(&raw, 3).expect("compress");
        assert_eq!(
            decode_indexed_zstd_tile(&comp),
            Err(TileCodecError::InvalidPayload)
        );
    }

    // AA2 truncated / oversized.
    for bad_len in [518usize, 520usize] {
        let mut raw = vec![0u8; bad_len];
        raw[0] = INDEXED_SUBMODE_AA2;
        let comp = zstd::bulk::compress(&raw, 3).expect("compress");
        assert_eq!(
            decode_indexed_zstd_tile(&comp),
            Err(TileCodecError::InvalidPayload)
        );
    }

    // Palette16: palette_len == 0 and palette_len == 17.
    for bad_plen in [0u8, 17u8] {
        let mut raw = Vec::new();
        raw.push(INDEXED_SUBMODE_PALETTE16);
        raw.push(bad_plen);
        raw.resize(
            2 + usize::from(bad_plen) * 3 + INDEXED_PACKED_PIXELS_BYTES,
            0,
        );
        let comp = zstd::bulk::compress(&raw, 3).expect("compress");
        assert_eq!(
            decode_indexed_zstd_tile(&comp),
            Err(TileCodecError::InvalidPayload)
        );
    }

    // Palette16: out-of-range index in low nibble and high nibble.
    for bad_byte in [0x02u8, 0x20u8] {
        let mut raw = Vec::new();
        raw.push(INDEXED_SUBMODE_PALETTE16);
        raw.push(2); // valid indices: 0, 1
        raw.extend_from_slice(&[10, 20, 30, 200, 210, 220]);
        raw.resize(2 + 6 + INDEXED_PACKED_PIXELS_BYTES, 0);
        let last = raw.len() - 1;
        raw[last] = bad_byte;
        let comp = zstd::bulk::compress(&raw, 3).expect("compress");
        assert_eq!(
            decode_indexed_zstd_tile(&comp),
            Err(TileCodecError::InvalidPayload)
        );
    }

    // Zip-bomb: 64 KiB of zeros compresses tiny in zstd, must be rejected with ZipBomb.
    let bomb = zstd::bulk::compress(&vec![0u8; 64 * 1024], 3).expect("compress bomb");
    assert_eq!(
        decode_indexed_zstd_tile(&bomb),
        Err(TileCodecError::ZipBomb)
    );
}

#[test]
fn scroll_shift_1280x720_96px_pixel_correct_and_bandwidth_savings() {
    const W: u32 = 1280;
    const H: u32 = 720;
    const SCROLL_PX: u32 = 96; // 3 tile rows

    // Wire roundtrip & negative cases for ScrollShift (12 bytes).
    let scroll_pkt = ScrollShift {
        stream_epoch: 2,
        dy: -(SCROLL_PX as i16),
        flags: 0,
        reserved: 0,
    };
    let wire = scroll_pkt.encode().expect("encode scroll");
    assert_eq!(wire.len(), SCROLL_PACKET_LEN);
    assert_eq!(&wire[0..2], &TILE_MAGIC);
    assert_eq!(wire[2], PACKET_TYPE_SCROLL);
    assert_eq!(
        ScrollShift::decode(&wire).expect("decode scroll"),
        scroll_pkt
    );
    assert_eq!(
        ScrollShift {
            stream_epoch: 0,
            dy: -32,
            flags: 0,
            reserved: 0
        }
        .encode(),
        Err(TileCodecError::InvalidEpoch)
    );
    assert_eq!(
        ScrollShift {
            stream_epoch: 1,
            dy: 0,
            flags: 0,
            reserved: 0
        }
        .encode(),
        Err(TileCodecError::InvalidPayload)
    );
    assert_eq!(
        ScrollShift::decode(&wire[..11]),
        Err(TileCodecError::Truncated)
    );

    let frame0 = make_scrollable_document_1280x720(0);
    let frame1 = make_scrollable_document_1280x720(SCROLL_PX);

    let (bytes_with_scroll, saw_scroll_first, canvas_with_scroll) =
        simulate_scroll_update(&frame0, &frame1, W, H, true);
    let (bytes_without_scroll, _, _) = simulate_scroll_update(&frame0, &frame1, W, H, false);

    assert!(
        saw_scroll_first,
        "ScrollShift (0x03) packet must be emitted FIRST before new tiles"
    );

    let savings_pct =
        (1.0 - (bytes_with_scroll as f64) / (bytes_without_scroll.max(1) as f64)) * 100.0;
    // 4 newly exposed bottom rows (160 tiles) + 5 static sidebar cols (95 tiles) = 255/805 dirty
    // tiles (~68.3% tile reduction); with Opt-3B's indexed+zstd `scale == 2` non-scroll supertile
    // baseline shrinking ~2.4x (from ~9.3 KB to ~3.8 KB), full-res `scale == 1` scroll still
    // beats the coarse `scale == 2` baseline by >= 15% (~18.9%).
    assert!(
        bytes_without_scroll <= 4500,
        "expected Opt-3B scale=2 non-scroll baseline <= 4500 B, got {bytes_without_scroll} B"
    );
    assert!(
        bytes_with_scroll < bytes_without_scroll,
        "expected full-res scale=1 scroll ({bytes_with_scroll} B) < coarse scale=2 baseline ({bytes_without_scroll} B)"
    );
    assert!(
        savings_pct >= 15.0,
        "expected >= 15% scroll bandwidth savings, got {savings_pct:.1}% ({bytes_with_scroll} B vs {bytes_without_scroll} B)"
    );

    // Pixel correctness across the entire 1280x720 canvas (all channels within AA2Bit tolerance,
    // and exact alpha = 0xFF).
    let psnr = psnr_rgba(&frame1, &canvas_with_scroll, W, 0, 0, W, H);
    assert!(
        psnr >= 38.0,
        "expected crisp scrolled canvas PSNR >= 38 dB, got {psnr:.2} dB"
    );
    assert!(
        canvas_with_scroll
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0xFF),
        "all pixels must remain opaque alpha=0xFF after scroll"
    );

    // Negative decoder test: |dy| >= frame_h must be rejected without panic.
    let mut dec = TileDecoder::new();
    let init_batch = TileBatch {
        stream_epoch: 1,
        frame_w: 160,
        frame_h: 96,
        tile_size: TILE_SIZE as u8,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::SolidFill,
            scale: 1,
            payload: vec![10, 20, 30],
        }],
    }
    .encode()
    .expect("encode init");
    let now = Instant::now();
    dec.on_packet(&init_batch, now).expect("decode init");
    let bad_scroll = ScrollShift {
        stream_epoch: 1,
        dy: -96,
        flags: 0,
        reserved: 0,
    }
    .encode()
    .expect("encode bad scroll");
    assert_eq!(
        dec.on_packet(&bad_scroll, now),
        Err(TileCodecError::InvalidPayload)
    );
}

#[test]
fn deadband_ignores_2lsb_noise_and_priority_sends_solid_first() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    // 160x96 = 5x3 = 15 tiles: mostly solid background, plus one text tile at center (2, 1)
    // and one low-contrast tile at corner (0, 0).
    let w = 160u32;
    let h = 96u32;
    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: w as u16,
            max_h: h as u16,
            budget_kbps: 120,
        },
        t0,
    );

    let mut frame = vec![0u8; (w * h * 4) as usize];
    for px in frame.as_chunks_mut::<4>().0 {
        *px = [30, 34, 42, 255];
    }
    // Corner (0, 0): subtle gentle gradient (non-solid, low edge energy).
    for y in 0..32u32 {
        for x in 0..32u32 {
            let off = ((y * w + x) * 4) as usize;
            frame[off] = (30 + x) as u8;
            frame[off + 1] = (34 + y) as u8;
            frame[off + 2] = 42;
        }
    }
    // Center (2, 1): high-contrast text stripes (non-solid, high edge energy).
    for y in 32..64u32 {
        for x in 64..96u32 {
            let off = ((y * w + x) * 4) as usize;
            if (x + y) % 2 == 0 {
                frame[off] = 240;
                frame[off + 1] = 244;
                frame[off + 2] = 250;
            }
        }
    }

    enc.push_frame_rgba(&frame, w, h, t0);
    let t1 = t0 + Duration::from_millis(500);
    let pkts = enc.poll_outgoing_packets(false, t1);
    assert!(!pkts.is_empty());

    // Verify order inside first batch: SolidFill tiles come before textured tiles,
    // and high-energy center tile (idx = 1*5 + 2 = 7) comes before low-energy corner tile (idx = 0).
    let first_batch = TileBatch::decode(&pkts[0].1).expect("decode first batch");
    let mut saw_non_solid = false;
    let mut pos_center = None;
    let mut pos_corner = None;
    for (pos, entry) in first_batch.entries.iter().enumerate() {
        if entry.codec == TileCodecKind::SolidFill {
            assert!(
                !saw_non_solid,
                "SolidFill tile at pos {pos} appeared after non-solid tile"
            );
        } else {
            saw_non_solid = true;
        }
        if entry.tile_idx == 7 {
            pos_center = Some(pos);
        }
        if entry.tile_idx == 0 {
            pos_corner = Some(pos);
        }
    }
    assert!(
        pos_center < pos_corner,
        "high-energy center tile ({pos_center:?}) must precede low-energy corner tile ({pos_corner:?})"
    );

    // Deliver and ACK all initial tiles.
    for (_, pkt) in &pkts {
        dec.on_packet(pkt, t1).expect("decode");
    }
    let ack = dec.take_pending_ack(t1).expect("ack");
    enc.on_tile_ack(sub_id, &ack, t1);

    // Apply ±2 LSB noise across the entire frame -> deadband must suppress all sends.
    let mut noisy = frame.clone();
    for (i, px) in noisy.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let delta: i16 = if i % 2 == 0 { 2 } else { -2 };
        px[0] = (i16::from(px[0]) + delta).clamp(0, 255) as u8;
        px[1] = (i16::from(px[1]) - delta).clamp(0, 255) as u8;
        px[2] = (i16::from(px[2]) + delta).clamp(0, 255) as u8;
    }
    let t2 = t1 + Duration::from_millis(400);
    enc.push_frame_rgba(&noisy, w, h, t2);
    assert!(
        enc.poll_outgoing_packets(false, t2 + Duration::from_millis(100))
            .is_empty(),
        "±2 LSB noise must be ignored by dirty-tile deadband"
    );

    // Apply +3 LSB change to one pixel in tile (0, 0) -> must trigger a send.
    let mut changed = frame;
    changed[0] = changed[0].saturating_add(3);
    let t3 = t2 + Duration::from_millis(400);
    enc.push_frame_rgba(&changed, w, h, t3);
    let pkts3 = enc.poll_outgoing_packets(false, t3 + Duration::from_millis(100));
    assert!(
        !pkts3.is_empty(),
        "±3 LSB change must clear deadband and emit a tile"
    );
}

#[test]
fn o1_e2_benchmark_text_and_ui_vs_vp8_baseline() {
    const W: u32 = 1280;
    const H: u32 = 720;

    let src_rgba = load_or_synthesize_1280x720();
    assert_eq!(src_rgba.len(), (W as usize) * (H as usize) * 4);

    // 1. Per-tile codec breakdown and full-frame bytes (all 920 tiles at scale=1).
    let cols = W.div_ceil(TILE_SIZE);
    let rows = H.div_ceil(TILE_SIZE);
    let total_tiles = (cols * rows) as usize;

    let mut legacy_bytes = 0usize;
    let mut legacy_counts = [0usize; 7];
    let mut legacy_full_rgba = vec![255u8; (W * H * 4) as usize];

    let mut new_counts = [0usize; 7];
    let mut new_full_rgba = vec![255u8; (W * H * 4) as usize];

    let mut tile_rgb = vec![0u8; TILE_RGB_BYTES];
    for ty in 0..rows {
        for tx in 0..cols {
            extract_rgba_tile_32x32(
                &src_rgba,
                W,
                H,
                tx * TILE_SIZE,
                ty * TILE_SIZE,
                &mut tile_rgb,
            );

            let leg = encode_best_tile_legacy(&tile_rgb, 45).expect("legacy encode");
            legacy_bytes += leg.payload.len();
            legacy_counts[leg.codec as usize] += 1;
            let leg_dec = decode_single_tile_for_bench(leg.codec, &leg.payload);
            blit_rgb_to_rgba(
                &leg_dec,
                &mut legacy_full_rgba,
                W,
                H,
                tx * TILE_SIZE,
                ty * TILE_SIZE,
            );

            let cur = encode_best_tile(&tile_rgb, 45, 1).expect("new encode");
            new_counts[cur.codec as usize] += 1;
            let cur_dec = decode_single_tile_for_bench(cur.codec, &cur.payload);
            blit_rgb_to_rgba(
                &cur_dec,
                &mut new_full_rgba,
                W,
                H,
                tx * TILE_SIZE,
                ty * TILE_SIZE,
            );
        }
    }

    // 2. Paced 40 kbps (5000 B/s) simulation for 1.0s and 2.5s, plus full-frame wire bytes.
    let leg_sim = run_paced_40kbps(&src_rgba, W, H, true);
    let new_sim = run_paced_40kbps(&src_rgba, W, H, false);
    let leg_wire_full = measure_full_frame_wire_bytes(&src_rgba, W, H, true);
    let new_wire_full = measure_full_frame_wire_bytes(&src_rgba, W, H, false);

    // 3. 96px scroll bandwidth savings on 1280x720.
    let scroll_f0 = make_scrollable_document_1280x720(0);
    let scroll_f1 = make_scrollable_document_1280x720(96);
    let (scroll_bytes_on, _, _) = simulate_scroll_update(&scroll_f0, &scroll_f1, W, H, true);
    let (scroll_bytes_off, _, _) = simulate_scroll_update(&scroll_f0, &scroll_f1, W, H, false);
    let scroll_savings_pct =
        (1.0 - (scroll_bytes_on as f64) / (scroll_bytes_off.max(1) as f64)) * 100.0;

    // 4. Text-dense 480x260 crop region (center chat/code area).
    let crop_x = 340u32;
    let crop_y = 180u32;
    let crop_w = 480u32;
    let crop_h = 260u32;

    let leg_psnr_full = psnr_rgba(&src_rgba, &legacy_full_rgba, W, 0, 0, W, H);
    let new_psnr_full = psnr_rgba(&src_rgba, &new_full_rgba, W, 0, 0, W, H);
    let leg_psnr_text = psnr_rgba(
        &src_rgba,
        &legacy_full_rgba,
        W,
        crop_x,
        crop_y,
        crop_w,
        crop_h,
    );
    let new_psnr_text = psnr_rgba(&src_rgba, &new_full_rgba, W, crop_x, crop_y, crop_w, crop_h);

    println!(
        "\n=== O1 E2v2 + E3 + E5 Benchmark (1280x720, {total_tiles} tiles, 40 kbps = 5000 B/s) ==="
    );
    println!(
        "| Mode            | Full Wire | 1.0s Cov | 2.5s Cov | PSNR Full | PSNR Text | 96px Scroll |"
    );
    println!(
        "|-----------------|-----------|----------|----------|-----------|-----------|-------------|"
    );
    println!(
        "| Legacy (VP8+Z)  | {:>7} B | {:>6.1}%  | {:>6.1}%  | {:>6.2} dB | {:>6.2} dB | {:>9} B |",
        leg_wire_full,
        leg_sim.pct_1s,
        leg_sim.pct_25s,
        leg_psnr_full,
        leg_psnr_text,
        scroll_bytes_off,
    );
    println!(
        "| E2v2+E3+E5      | {:>7} B | {:>6.1}%  | {:>6.1}%  | {:>6.2} dB | {:>6.2} dB | {:>4} B (-{:.0}%) |",
        new_wire_full,
        new_sim.pct_1s,
        new_sim.pct_25s,
        new_psnr_full,
        new_psnr_text,
        scroll_bytes_on,
        scroll_savings_pct,
    );
    println!(
        "Codecs: Legacy[ZstdRgb={} Vp8={} raw={}B] | E2v2[Solid={} Aa2Bit={} Pal16Raw={} IdxZstd={} ZstdRgb={} Vp8={}]",
        legacy_counts[TileCodecKind::ZstdRgb as usize],
        legacy_counts[TileCodecKind::Vp8Tile as usize],
        legacy_bytes,
        new_counts[TileCodecKind::SolidFill as usize],
        new_counts[TileCodecKind::IndexedAa2Bit as usize],
        new_counts[TileCodecKind::IndexedPalette16Raw as usize],
        new_counts[TileCodecKind::IndexedZstd as usize],
        new_counts[TileCodecKind::ZstdRgb as usize],
        new_counts[TileCodecKind::Vp8Tile as usize],
    );

    #[cfg(feature = "raster")]
    {
        let out_dir = std::path::Path::new("/tmp/rudis-o1-tiles");
        std::fs::create_dir_all(out_dir).expect("create /tmp/rudis-o1-tiles");

        save_rgba_png(
            out_dir.join("e2-before-40kbps-1s.png"),
            &leg_sim.rgba_1s,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("e2v2-after-40kbps-1s.png"),
            &new_sim.rgba_1s,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("e2v2-after-40kbps-2.5s.png"),
            &new_sim.rgba_25s,
            W,
            H,
        );

        let leg_crop_2x =
            crop_and_upscale_2x_nearest(&legacy_full_rgba, W, crop_x, crop_y, crop_w, crop_h);
        let new_crop_2x =
            crop_and_upscale_2x_nearest(&new_full_rgba, W, crop_x, crop_y, crop_w, crop_h);
        save_rgba_png(
            out_dir.join("e2-crop-text-before.png"),
            &leg_crop_2x,
            crop_w * 2,
            crop_h * 2,
        );
        save_rgba_png(
            out_dir.join("e2v2-crop-text-after.png"),
            &new_crop_2x,
            crop_w * 2,
            crop_h * 2,
        );
    }

    assert!(
        new_wire_full < leg_wire_full,
        "expected E2v2 full-frame wire bytes ({new_wire_full} B) < legacy ({leg_wire_full} B)"
    );
    assert!(
        new_counts[TileCodecKind::SolidFill as usize] > 0
            || new_counts[TileCodecKind::IndexedAa2Bit as usize] > 0,
        "expected SolidFill or IndexedAa2Bit to be used"
    );
    assert!(
        new_sim.pct_1s > leg_sim.pct_1s,
        "expected E2v2+E5 1.0s coverage ({:.1}%) > legacy ({:.1}%)",
        new_sim.pct_1s,
        leg_sim.pct_1s
    );
}

struct PacedSimResult {
    rgba_1s: Vec<u8>,
    rgba_25s: Vec<u8>,
    pct_1s: f64,
    pct_25s: f64,
}

fn run_paced_40kbps(src_rgba: &[u8], w: u32, h: u32, legacy: bool) -> PacedSimResult {
    let mut enc = TileEncoder::new();
    enc.set_legacy_codecs_only(legacy);
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: w as u16,
            max_h: h as u16,
            budget_kbps: 40,
        },
        t0,
    );
    enc.push_frame_rgba(src_rgba, w, h, t0);

    let cols = w.div_ceil(TILE_SIZE);
    let rows = h.div_ceil(TILE_SIZE);
    let total_tiles = (cols * rows) as usize;
    let mut decoded_set = vec![false; total_tiles];
    let mut rgba_1s = vec![0u8; (w * h * 4) as usize];
    let mut rgba_25s = vec![0u8; (w * h * 4) as usize];
    let mut pct_1s = 0.0;

    // Step in 50ms increments from 50ms to 2500ms.
    for step in 1..=50u64 {
        let now = t0 + Duration::from_millis(step * 50);
        let pkts = enc.poll_outgoing_packets(true, now);
        for (_, pkt) in pkts {
            if pkt.get(2) == Some(&PACKET_TYPE_BATCH)
                && let Ok(batch) = TileBatch::decode(&pkt)
            {
                for entry in &batch.entries {
                    let tx = u32::from(entry.tile_idx) % cols;
                    let ty = u32::from(entry.tile_idx) / cols;
                    let span = if entry.scale == 2 { 2u32 } else { 1u32 };
                    for dy in 0..span {
                        let cy = ty + dy;
                        if cy >= rows {
                            continue;
                        }
                        for dx in 0..span {
                            let cx = tx + dx;
                            if cx >= cols {
                                continue;
                            }
                            let idx = (cy * cols + cx) as usize;
                            if idx < decoded_set.len() {
                                decoded_set[idx] = true;
                            }
                        }
                    }
                }
            }
            dec.on_packet(&pkt, now).expect("decode paced batch");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }

        if step == 20 {
            let count = decoded_set.iter().filter(|&&v| v).count();
            pct_1s = (count as f64) * 100.0 / (total_tiles as f64);
            if let Some((rgba, _, _)) = dec.rgba_frame() {
                rgba_1s.copy_from_slice(rgba);
            }
        }
    }

    let count_25s = decoded_set.iter().filter(|&&v| v).count();
    let pct_25s = (count_25s as f64) * 100.0 / (total_tiles as f64);
    if let Some((rgba, _, _)) = dec.rgba_frame() {
        rgba_25s.copy_from_slice(rgba);
    }
    PacedSimResult {
        rgba_1s,
        rgba_25s,
        pct_1s,
        pct_25s,
    }
}

fn measure_full_frame_wire_bytes(src_rgba: &[u8], w: u32, h: u32, legacy: bool) -> usize {
    let mut enc = TileEncoder::new();
    enc.set_legacy_codecs_only(legacy);
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: w as u16,
            max_h: h as u16,
            budget_kbps: 120,
        },
        t0,
    );
    enc.push_frame_rgba(src_rgba, w, h, t0);

    let mut total_wire = 0usize;
    let mut now = t0;
    for _ in 0..120 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            total_wire += pkt.len();
            dec.on_packet(&pkt, now).expect("decode full frame");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }
    total_wire
}

fn simulate_scroll_update(
    frame0: &[u8],
    frame1: &[u8],
    w: u32,
    h: u32,
    scroll_enabled: bool,
) -> (usize, bool, Vec<u8>) {
    let (bytes, first_dy, canvas) =
        simulate_scroll_update_with_dy(frame0, frame1, w, h, scroll_enabled);
    (bytes, first_dy.is_some(), canvas)
}

fn simulate_scroll_update_with_dy(
    frame0: &[u8],
    frame1: &[u8],
    w: u32,
    h: u32,
    scroll_enabled: bool,
) -> (usize, Option<i16>, Vec<u8>) {
    let mut enc = TileEncoder::new();
    enc.set_scroll_enabled(scroll_enabled);
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: w as u16,
            max_h: h as u16,
            budget_kbps: 120,
        },
        t0,
    );
    enc.push_frame_rgba(frame0, w, h, t0);

    // Deliver and ACK frame0 completely.
    let mut now = t0;
    for _ in 0..120 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            dec.on_packet(&pkt, now).expect("decode f0");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }
    // Flush any remaining ACKs so encoder knows frame0 is 100% acked.
    now += Duration::from_millis(250);
    if let Some(ack) = dec.take_pending_ack(now) {
        enc.on_tile_ack(sub_id, &ack, now);
    }

    // Push scrolled frame1 and measure wire bytes until convergence.
    enc.push_frame_rgba(frame1, w, h, now);
    let mut scroll_wire_bytes = 0usize;
    let mut first_scroll_dy: Option<i16> = None;
    let mut first_pkt_checked = false;

    for _ in 0..120 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            if !first_pkt_checked {
                first_pkt_checked = true;
                if pkt.get(2) == Some(&PACKET_TYPE_SCROLL) {
                    first_scroll_dy = ScrollShift::decode(&pkt).ok().map(|s| s.dy);
                }
            }
            scroll_wire_bytes += pkt.len();
            dec.on_packet(&pkt, now).expect("decode f1");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    let canvas = dec
        .rgba_frame()
        .map_or_else(Vec::new, |(rgba, _, _)| rgba.to_vec());
    (scroll_wire_bytes, first_scroll_dy, canvas)
}

fn make_scrollable_document_1280x720(scroll_offset_y: u32) -> Vec<u8> {
    let w = 1280u32;
    let h = 720u32;
    let mut rgba = vec![255u8; (w * h * 4) as usize];
    for y in 0..h {
        let doc_y = y + scroll_offset_y;
        let line_idx = doc_y / 24;
        let in_line_y = doc_y % 24;
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            let rgb = if x < 160 {
                // Fixed dark sidebar with static channel list (restored after full-canvas scroll).
                if (8..=14).contains(&(y % 36)) && (16..=136).contains(&x) && (x + y) % 3 != 0 {
                    [200, 206, 218]
                } else {
                    [22, 24, 30]
                }
            } else if (6..=15).contains(&in_line_y) && (192..=1248).contains(&x) {
                // Distinct per-line pseudo-text glyphs across the document viewport.
                let hash =
                    (line_idx.wrapping_mul(2654435761) ^ (x / 6).wrapping_mul(2246822519)) >> 16;
                let line_len = 760 + (line_idx.wrapping_mul(97) % 280);
                if x < 192 + line_len && (hash & 0x03) != 0 && ((x + in_line_y) % 2 == 0) {
                    if x < 320 {
                        [115, 190, 255]
                    } else {
                        [232, 236, 244]
                    }
                } else {
                    [30, 33, 42]
                }
            } else {
                [30, 33, 42]
            };
            rgba[off] = rgb[0];
            rgba[off + 1] = rgb[1];
            rgba[off + 2] = rgb[2];
            rgba[off + 3] = 255;
        }
    }
    rgba
}

fn decode_single_tile_for_bench(codec: TileCodecKind, payload: &[u8]) -> Vec<u8> {
    match codec {
        TileCodecKind::ZstdRgb => decompress_zstd_tile(payload).expect("zstd"),
        TileCodecKind::Vp8Tile => decode_vp8_tile_raw(payload).expect("vp8"),
        TileCodecKind::SolidFill => decode_solid_fill_tile(payload).expect("solid"),
        TileCodecKind::IndexedZstd => decode_indexed_zstd_tile(payload).expect("indexed"),
        TileCodecKind::IndexedAa2Bit => decode_indexed_aa2bit_tile(payload).expect("aa2bit"),
        TileCodecKind::IndexedPalette16Raw => {
            decode_indexed_palette16_raw_tile(payload).expect("pal16raw")
        }
    }
}

fn extract_rgba_tile_32x32(
    src_rgba: &[u8],
    frame_w: u32,
    frame_h: u32,
    origin_x: u32,
    origin_y: u32,
    dst_rgb: &mut [u8],
) {
    for ly in 0..TILE_SIZE {
        let sy = (origin_y + ly).min(frame_h - 1);
        for lx in 0..TILE_SIZE {
            let sx = (origin_x + lx).min(frame_w - 1);
            let s_off = ((sy * frame_w + sx) * 4) as usize;
            let d_off = ((ly * TILE_SIZE + lx) * 3) as usize;
            dst_rgb[d_off] = src_rgba[s_off];
            dst_rgb[d_off + 1] = src_rgba[s_off + 1];
            dst_rgb[d_off + 2] = src_rgba[s_off + 2];
        }
    }
}

fn blit_rgb_to_rgba(
    src_rgb: &[u8],
    dst_rgba: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    origin_x: u32,
    origin_y: u32,
) {
    let copy_w = TILE_SIZE.min(frame_w.saturating_sub(origin_x));
    let copy_h = TILE_SIZE.min(frame_h.saturating_sub(origin_y));
    for ly in 0..copy_h {
        for lx in 0..copy_w {
            let s_off = ((ly * TILE_SIZE + lx) * 3) as usize;
            let d_off = (((origin_y + ly) * frame_w + (origin_x + lx)) * 4) as usize;
            dst_rgba[d_off] = src_rgb[s_off];
            dst_rgba[d_off + 1] = src_rgb[s_off + 1];
            dst_rgba[d_off + 2] = src_rgb[s_off + 2];
            dst_rgba[d_off + 3] = 255;
        }
    }
}

fn psnr_rgba(
    ref_rgba: &[u8],
    cmp_rgba: &[u8],
    stride_w: u32,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
) -> f64 {
    let mut sse = 0.0f64;
    let mut samples = 0u64;
    for y in y0..(y0 + h) {
        for x in x0..(x0 + w) {
            let off = ((y * stride_w + x) * 4) as usize;
            for c in 0..3 {
                let d = f64::from(ref_rgba[off + c]) - f64::from(cmp_rgba[off + c]);
                sse += d * d;
                samples += 1;
            }
        }
    }
    if sse == 0.0 {
        return 99.99;
    }
    let mse = sse / (samples as f64);
    10.0 * (255.0 * 255.0 / mse).log10()
}

#[cfg(feature = "raster")]
fn crop_and_upscale_2x_nearest(
    src_rgba: &[u8],
    stride_w: u32,
    x0: u32,
    y0: u32,
    cw: u32,
    ch: u32,
) -> Vec<u8> {
    let dw = cw * 2;
    let dh = ch * 2;
    let mut out = vec![255u8; (dw * dh * 4) as usize];
    for y in 0..ch {
        for x in 0..cw {
            let s_off = (((y0 + y) * stride_w + (x0 + x)) * 4) as usize;
            let px = &src_rgba[s_off..s_off + 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let d_off = (((y * 2 + dy) * dw + (x * 2 + dx)) * 4) as usize;
                    out[d_off..d_off + 4].copy_from_slice(px);
                }
            }
        }
    }
    out
}

#[cfg(feature = "raster")]
fn save_rgba_png(path: std::path::PathBuf, rgba: &[u8], w: u32, h: u32) {
    let img = image::RgbaImage::from_raw(w, h, rgba.to_vec()).expect("valid rgba buffer");
    img.save(path).expect("save png");
}

fn load_or_synthesize_1280x720() -> Vec<u8> {
    #[cfg(feature = "raster")]
    {
        let path = std::path::Path::new("/tmp/rudis-evo-w2-ui/desktop-outbox.png");
        if path.exists()
            && let Ok(img) = image::open(path)
        {
            let resized = img.resize_exact(1280, 720, image::imageops::FilterType::Triangle);
            return resized.to_rgba8().into_raw();
        }
    }

    // Synthetic fallback: dark IDE/messenger UI with solid panels, crisp AA text stripes,
    // syntax badges, and a small gradient widget.
    let w = 1280u32;
    let h = 720u32;
    let mut rgba = vec![255u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            let rgb = if x < 260 {
                // Sidebar
                if (14..=22).contains(&(y % 44)) && (24..=210).contains(&x) && (x + y) % 3 != 0 {
                    [220, 224, 232]
                } else {
                    [24, 26, 32]
                }
            } else if x >= 980 && y >= 480 {
                // Gradient widget
                [
                    ((x - 980) * 255 / 300) as u8,
                    ((y - 480) * 255 / 240) as u8,
                    140,
                ]
            } else if (160..=460).contains(&y) && (320..=860).contains(&x) {
                // Code/text block
                if (6..=12).contains(&(y % 20)) && (x / 2 + y) % 5 < 3 {
                    if x < 440 {
                        [110, 185, 255]
                    } else {
                        [232, 236, 244]
                    }
                } else {
                    [30, 33, 42]
                }
            } else {
                [30, 33, 42]
            };
            rgba[off] = rgb[0];
            rgba[off + 1] = rgb[1];
            rgba[off + 2] = rgb[2];
            rgba[off + 3] = 255;
        }
    }
    rgba
}

#[test]
fn scroll_overflow_advances_epoch_and_converges() {
    const W: u32 = 1280;
    const H: u32 = 720;

    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: W as u16,
            max_h: H as u16,
            budget_kbps: 120,
        },
        t0,
    );

    let frame0 = make_scrollable_document_1280x720(0);
    enc.push_frame_rgba(&frame0, W, H, t0);

    // Converge frame0 so the subscriber has_sent_in_epoch == true.
    let mut now = t0;
    for _ in 0..160 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            dec.on_packet(&pkt, now).expect("decode f0");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }
    now += Duration::from_millis(250);
    if let Some(ack) = dec.take_pending_ack(now) {
        enc.on_tile_ack(sub_id, &ack, now);
    }

    let epoch_before = enc.stream_epoch();
    assert!(epoch_before >= 1);

    // Push 9 consecutive scrolls without draining pending_scrolls (> MAX_PENDING_SCROLLS = 8).
    let mut last_frame = Vec::new();
    for step in 1..=9u32 {
        now += Duration::from_millis(16);
        last_frame = make_scrollable_document_1280x720(step * TILE_SIZE);
        enc.push_frame_rgba(&last_frame, W, H, now);
    }

    assert!(
        enc.stream_epoch() > epoch_before,
        "overflowing >8 pending scrolls must advance stream_epoch instead of dropping scrolls"
    );

    // Drain the new epoch and verify decoder converges cleanly to the 9th scrolled frame.
    for _ in 0..240 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            assert_ne!(
                pkt.get(2),
                Some(&PACKET_TYPE_SCROLL),
                "stale ScrollShift packets must be cleared after epoch rollover"
            );
            dec.on_packet(&pkt, now).expect("decode post-overflow");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    let view = dec.canvas_view().expect("decoded canvas");
    assert_eq!(view.stream_epoch, enc.stream_epoch());
    let psnr = psnr_rgba(&last_frame, view.rgba, W, 0, 0, W, H);
    assert!(
        psnr >= 38.0,
        "expected converged canvas after scroll overflow epoch rollover (PSNR >= 38 dB), got {psnr:.2} dB"
    );
}

#[test]
fn scroll_shift_packet_loss_and_reordering_converges() {
    const W: u32 = 1280;
    const H: u32 = 720;

    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: W as u16,
            max_h: H as u16,
            budget_kbps: 120,
        },
        t0,
    );

    let frame0 = make_scrollable_document_1280x720(0);
    enc.push_frame_rgba(&frame0, W, H, t0);

    // Converge frame0 and save a pre-scroll TileBatch to simulate late reordering.
    let mut now = t0;
    let mut saved_pre_scroll_batch: Option<Vec<u8>> = None;
    for _ in 0..160 {
        now += Duration::from_millis(200);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            if saved_pre_scroll_batch.is_none() && pkt.get(2) == Some(&PACKET_TYPE_BATCH) {
                saved_pre_scroll_batch = Some(pkt.clone());
            }
            dec.on_packet(&pkt, now).expect("decode f0");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }
    now += Duration::from_millis(250);
    if let Some(ack) = dec.take_pending_ack(now) {
        enc.on_tile_ack(sub_id, &ack, now);
    }

    // Push scrolled frame1 and DROP the very first ScrollShift packet in transit.
    let frame1 = make_scrollable_document_1280x720(96);
    enc.push_frame_rgba(&frame1, W, H, now);

    let mut dropped_first_scroll = false;
    let mut saved_scroll_pkt: Option<Vec<u8>> = None;
    let mut idle_ticks = 0u32;

    for _ in 0..240 {
        now += Duration::from_millis(150);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            idle_ticks += 1;
            if idle_ticks >= 5 {
                break;
            }
        } else {
            idle_ticks = 0;
        }
        for (_, pkt) in pkts {
            if pkt.get(2) == Some(&PACKET_TYPE_SCROLL) && !dropped_first_scroll {
                dropped_first_scroll = true;
                saved_scroll_pkt = Some(pkt);
                continue;
            }
            dec.on_packet(&pkt, now).expect("decode f1");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    assert!(
        dropped_first_scroll,
        "expected a ScrollShift packet to drop"
    );

    // Re-delivering the dropped/duplicate ScrollShift or a stale pre-scroll TileBatch
    // must be ignored without corrupting the converged canvas.
    if let Some(dup_scroll) = saved_scroll_pkt {
        assert!(
            !dec.on_packet(&dup_scroll, now).expect("duplicate scroll"),
            "duplicate ScrollShift must not shift the canvas twice"
        );
    }
    if let Some(stale_batch) = saved_pre_scroll_batch {
        assert!(
            !dec.on_packet(&stale_batch, now)
                .expect("stale pre-scroll batch"),
            "delayed pre-scroll TileBatch must be ignored after ScrollShift"
        );
    }

    let (canvas1, _, _) = dec.rgba_frame().expect("frame1 present");
    let psnr1 = psnr_rgba(&frame1, canvas1, W, 0, 0, W, H);
    assert!(
        psnr1 >= 38.0,
        "canvas must converge after dropped ScrollShift retransmit (PSNR >= 38 dB), got {psnr1:.2} dB"
    );

    // Persistent ScrollShift loss: drop EVERY ScrollShift packet for frame2 and verify
    // encoder falls back to advance_epoch() so the canvas still converges cleanly.
    let epoch_before_loss = enc.stream_epoch();
    let frame2 = make_scrollable_document_1280x720(192);
    enc.push_frame_rgba(&frame2, W, H, now);

    let mut idle_ticks = 0u32;
    for _ in 0..320 {
        now += Duration::from_millis(150);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            idle_ticks += 1;
            if enc.stream_epoch() > epoch_before_loss && idle_ticks >= 4 {
                break;
            }
        } else {
            idle_ticks = 0;
        }
        for (_, pkt) in pkts {
            if pkt.get(2) == Some(&PACKET_TYPE_SCROLL) {
                continue;
            }
            dec.on_packet(&pkt, now).expect("decode f2");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    assert!(
        enc.stream_epoch() > epoch_before_loss,
        "persistent ScrollShift loss must trigger epoch rollover"
    );
    let (canvas2, _, _) = dec.rgba_frame().expect("frame2 present");
    let psnr2 = psnr_rgba(&frame2, canvas2, W, 0, 0, W, H);
    assert!(
        psnr2 >= 38.0,
        "canvas must converge after persistent ScrollShift loss fallback (PSNR >= 38 dB), got {psnr2:.2} dB"
    );
}

#[test]
fn prioritized_zstd_batch_has_no_duplicate_tile_entries_after_supertile() {
    use std::collections::HashSet;

    const W: u32 = 160;
    const H: u32 = 96;

    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: W as u16,
            max_h: H as u16,
            budget_kbps: 120,
        },
        t0,
    );

    // Frame 0: solid dark background, deliver and ACK completely.
    let mut frame0 = vec![0u8; (W * H * 4) as usize];
    for px in frame0.as_chunks_mut::<4>().0 {
        *px = [20, 20, 20, 255];
    }
    enc.push_frame_rgba(&frame0, W, H, t0);

    let mut now = t0;
    for _ in 0..20 {
        now += Duration::from_millis(250);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            dec.on_packet(&pkt, now).expect("decode f0");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    // Frame 1: change all 15 tiles (> 35%) to activate supertile (scale = 2) mode.
    let mut frame1 = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let off = ((y * W + x) * 4) as usize;
            frame1[off] = ((x / TILE_SIZE) * 40 + 40) as u8;
            frame1[off + 1] = ((y / TILE_SIZE) * 60 + 50) as u8;
            frame1[off + 2] = 140;
            frame1[off + 3] = 255;
        }
    }
    enc.push_frame_rgba(&frame1, W, H, now);

    // Deliver and ACK supertile batches so tiles have has_acked == true, acked_full_res == false.
    let mut saw_supertile = false;
    for _ in 0..10 {
        now += Duration::from_millis(300);
        let pkts = enc.poll_outgoing_packets(false, now);
        if pkts.is_empty() {
            break;
        }
        for (_, pkt) in pkts {
            if let Ok(batch) = TileBatch::decode(&pkt)
                && batch.entries.iter().any(|e| e.scale == 2)
            {
                saw_supertile = true;
            }
            dec.on_packet(&pkt, now).expect("decode f1 supertile");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }
    assert!(saw_supertile, "expected scale=2 supertile batch for frame1");

    // Frame 2: modify only tile (0, 0) (< 35%) so supertile_active becomes false while
    // tile 0 is both outdated (ver > acked_ver) AND coarse (!acked_full_res).
    let mut frame2 = frame1.clone();
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let off = ((y * W + x) * 4) as usize;
            frame2[off] = 230;
            frame2[off + 1] = 40;
            frame2[off + 2] = 40;
            frame2[off + 3] = 255;
        }
    }
    enc.push_frame_rgba(&frame2, W, H, now);

    now += Duration::from_millis(300);
    let pkts = enc.poll_outgoing_packets(false, now);
    assert!(
        !pkts.is_empty(),
        "expected prioritized zstd TileBatch after leaving supertile_active"
    );

    for (_, pkt) in pkts {
        if pkt.get(2) != Some(&PACKET_TYPE_BATCH) {
            continue;
        }
        let batch = TileBatch::decode(&pkt).expect("decode batch");
        let mut seen = HashSet::new();
        for entry in &batch.entries {
            assert!(
                seen.insert(entry.tile_idx),
                "duplicate TileEntry for tile_idx={} in single TileBatch",
                entry.tile_idx
            );
        }
    }
}

#[test]
fn non_multiple_32_scroll_shift_detects_and_saves_bandwidth() {
    const W: u32 = 1280;
    const H: u32 = 720;

    // Case 1: scroll down (content moves up by 48 px -> dy = -48, non-multiple of 32).
    let f0_down = make_scrollable_document_1280x720(0);
    let f1_down = make_scrollable_document_1280x720(48);
    let (bytes_on_down, dy_down, canvas_down) =
        simulate_scroll_update_with_dy(&f0_down, &f1_down, W, H, true);
    let (bytes_off_down, _, _) = simulate_scroll_update_with_dy(&f0_down, &f1_down, W, H, false);

    assert_eq!(
        dy_down,
        Some(-48),
        "expected ScrollShift with dy=-48 on 48 px downward scroll"
    );
    // With Opt-3B's compact indexed+zstd `scale == 2` non-scroll baseline (~3.8 KB), full-res
    // `scale == 1` scroll still saves >= 38% (~42.5%) for dy=-48.
    assert!(
        bytes_off_down <= 4500,
        "expected Opt-3B scale=2 non-scroll baseline <= 4500 B for dy=-48, got {bytes_off_down} B"
    );
    assert!(
        bytes_on_down < bytes_off_down,
        "expected full-res scale=1 scroll ({bytes_on_down} B) < coarse scale=2 baseline ({bytes_off_down} B) for dy=-48"
    );
    let savings_down = (1.0 - (bytes_on_down as f64) / (bytes_off_down.max(1) as f64)) * 100.0;
    assert!(
        savings_down >= 38.0,
        "expected >= 38% bandwidth savings for dy=-48, got {savings_down:.1}% ({bytes_on_down} B vs {bytes_off_down} B)"
    );
    let psnr_down = psnr_rgba(&f1_down, &canvas_down, W, 0, 0, W, H);
    assert!(
        psnr_down >= 38.0,
        "expected accurate canvas after dy=-48 scroll (PSNR >= 38 dB), got {psnr_down:.2} dB"
    );
    assert!(
        canvas_down
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0xFF),
        "all pixels must remain opaque alpha=0xFF after dy=-48 scroll"
    );

    // Case 2: scroll up (content moves down by 74 px -> dy = +74, non-multiple of 32).
    let f0_up = make_scrollable_document_1280x720(74);
    let f1_up = make_scrollable_document_1280x720(0);
    let (bytes_on_up, dy_up, canvas_up) =
        simulate_scroll_update_with_dy(&f0_up, &f1_up, W, H, true);
    let (bytes_off_up, _, _) = simulate_scroll_update_with_dy(&f0_up, &f1_up, W, H, false);

    assert_eq!(
        dy_up,
        Some(74),
        "expected ScrollShift with dy=+74 on 74 px upward scroll"
    );
    // With Opt-3B's compact indexed+zstd `scale == 2` non-scroll baseline (~3.8 KB), full-res
    // `scale == 1` scroll still saves >= 20% for dy=+74 (between 48 px and 96 px scroll).
    assert!(
        bytes_off_up <= 4500,
        "expected Opt-3B scale=2 non-scroll baseline <= 4500 B for dy=+74, got {bytes_off_up} B"
    );
    assert!(
        bytes_on_up < bytes_off_up,
        "expected full-res scale=1 scroll ({bytes_on_up} B) < coarse scale=2 baseline ({bytes_off_up} B) for dy=+74"
    );
    let savings_up = (1.0 - (bytes_on_up as f64) / (bytes_off_up.max(1) as f64)) * 100.0;
    assert!(
        savings_up >= 20.0,
        "expected >= 20% bandwidth savings for dy=+74, got {savings_up:.1}% ({bytes_on_up} B vs {bytes_off_up} B)"
    );
    let psnr_up = psnr_rgba(&f1_up, &canvas_up, W, 0, 0, W, H);
    assert!(
        psnr_up >= 38.0,
        "expected accurate canvas after dy=+74 scroll (PSNR >= 38 dB), got {psnr_up:.2} dB"
    );
    assert!(
        canvas_up.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
        "all pixels must remain opaque alpha=0xFF after dy=+74 scroll"
    );
}

#[test]
fn indexed_palette16_raw_roundtrip_and_batch_beats_double_zstd() {
    let tile = make_palette16_ui_tile();
    let raw_payload =
        try_encode_indexed_palette16_raw(&tile).expect("Palette16Raw should encode 6-color UI");
    let decoded = decode_indexed_palette16_raw_tile(&raw_payload).expect("decode Palette16Raw");
    assert_eq!(
        decoded, tile,
        "6-color Palette16Raw tile must roundtrip losslessly"
    );

    let best = encode_best_tile(&tile, 42, 1).expect("encode_best_tile");
    assert_eq!(
        best.codec,
        TileCodecKind::IndexedPalette16Raw,
        "6-color UI tile must select IndexedPalette16Raw"
    );

    // Negative validation cases.
    assert_eq!(
        decode_indexed_palette16_raw_tile(&[]),
        Err(TileCodecError::InvalidPayload)
    );
    for bad_plen in [0u8, 17u8] {
        let mut bad = vec![bad_plen];
        bad.resize(
            1 + usize::from(bad_plen) * 3 + INDEXED_PACKED_PIXELS_BYTES,
            0,
        );
        assert_eq!(
            decode_indexed_palette16_raw_tile(&bad),
            Err(TileCodecError::InvalidPayload)
        );
    }
    let mut bad_idx = vec![2u8, 10, 20, 30, 200, 210, 220];
    bad_idx.resize(1 + 6 + INDEXED_PACKED_PIXELS_BYTES, 0);
    let last = bad_idx.len() - 1;
    bad_idx[last] = 0x20;
    assert_eq!(
        decode_indexed_palette16_raw_tile(&bad_idx),
        Err(TileCodecError::InvalidPayload)
    );

    // Pack 8 distinct 6-color UI tiles into a zstd-compressed TileBatch and compare
    // IndexedPalette16Raw (single batch zstd) vs legacy IndexedZstd (double zstd).
    // 8 tiles keep both variants comfortably within MAX_TILE_PACKET_BYTES (1200 B).
    const TILE_COUNT: usize = 8;
    let mut raw_entries = Vec::with_capacity(TILE_COUNT);
    let mut zstd_entries = Vec::with_capacity(TILE_COUNT);
    for i in 0..TILE_COUNT {
        let mut ui_tile = make_palette16_ui_tile();
        // Vary a horizontal badge stripe per tile so all 8 tiles are distinct.
        let badge_y = 10 + (i % 8);
        let badge_x0 = 4 + (i % 5);
        for x in badge_x0..(badge_x0 + 12) {
            let off = (badge_y * 32 + x) * 3;
            ui_tile[off..off + 3].copy_from_slice(&[245, 160, 80]);
        }
        let p_raw = try_encode_indexed_palette16_raw(&ui_tile).expect("encode raw");
        let p_zstd = try_encode_indexed_palette16(&ui_tile).expect("encode legacy zstd");
        raw_entries.push(TileEntry {
            tile_idx: i as u16,
            tile_ver: 1,
            codec: TileCodecKind::IndexedPalette16Raw,
            scale: 1,
            payload: p_raw,
        });
        zstd_entries.push(TileEntry {
            tile_idx: i as u16,
            tile_ver: 1,
            codec: TileCodecKind::IndexedZstd,
            scale: 1,
            payload: p_zstd,
        });
    }

    let raw_batch = TileBatch {
        stream_epoch: 1,
        frame_w: 256,
        frame_h: 32,
        tile_size: TILE_SIZE as u8,
        flags: BATCH_FLAG_ZSTD_BODY,
        entries: raw_entries,
    };
    let zstd_batch = TileBatch {
        stream_epoch: 1,
        frame_w: 256,
        frame_h: 32,
        tile_size: TILE_SIZE as u8,
        flags: BATCH_FLAG_ZSTD_BODY,
        entries: zstd_entries,
    };

    let wire_raw = raw_batch.encode().expect("encode raw palette16 batch");
    let wire_double_zstd = zstd_batch
        .encode()
        .expect("encode legacy double-zstd batch");

    assert!(
        wire_raw.len() < wire_double_zstd.len(),
        "expected IndexedPalette16Raw batch ({} B) < double-zstd IndexedZstd batch ({} B)",
        wire_raw.len(),
        wire_double_zstd.len()
    );

    // Verify full wire decode + canvas blit for IndexedPalette16Raw.
    let mut dec = TileDecoder::new();
    assert!(
        dec.on_packet(&wire_raw, Instant::now())
            .expect("decode raw palette16 batch")
    );
    let (rgba, w, h) = dec.rgba_frame().expect("decoded canvas");
    assert_eq!((w, h), (256, 32));
    assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF));
}

#[test]
#[ignore = "exports PNG frames to /tmp/rudis-opt-tiles/ for visual inspection"]
fn export_opt1_visual_comparison() {
    const W: u32 = 1280;
    const H: u32 = 720;

    let scroll_f0 = make_scrollable_document_1280x720(0);
    let scroll_f1_48 = make_scrollable_document_1280x720(48);
    let scroll_f0_74 = make_scrollable_document_1280x720(74);

    let (bytes_48_on, dy_48, canvas_48) =
        simulate_scroll_update_with_dy(&scroll_f0, &scroll_f1_48, W, H, true);
    let (bytes_48_off, _, _) =
        simulate_scroll_update_with_dy(&scroll_f0, &scroll_f1_48, W, H, false);
    let psnr_48 = psnr_rgba(&scroll_f1_48, &canvas_48, W, 0, 0, W, H);
    let sav_48 = (1.0 - (bytes_48_on as f64) / (bytes_48_off.max(1) as f64)) * 100.0;

    let (bytes_74_on, dy_74, canvas_74) =
        simulate_scroll_update_with_dy(&scroll_f0_74, &scroll_f0, W, H, true);
    let (bytes_74_off, _, _) =
        simulate_scroll_update_with_dy(&scroll_f0_74, &scroll_f0, W, H, false);
    let psnr_74 = psnr_rgba(&scroll_f0, &canvas_74, W, 0, 0, W, H);
    let sav_74 = (1.0 - (bytes_74_on as f64) / (bytes_74_off.max(1) as f64)) * 100.0;

    let ui_frame = load_or_synthesize_1280x720();
    let paced_40k = run_paced_40kbps(&ui_frame, W, H, false);
    let wire_full = measure_full_frame_wire_bytes(&ui_frame, W, H, false);
    let psnr_40k_25s = psnr_rgba(&ui_frame, &paced_40k.rgba_25s, W, 0, 0, W, H);

    println!("\n=== Opt-1 Visual Comparison (1280x720) ===");
    println!(
        "Scroll dy={dy_48:?}: {bytes_48_on} B vs {bytes_48_off} B (-{sav_48:.1}%), PSNR={psnr_48:.2} dB"
    );
    println!(
        "Scroll dy={dy_74:?}: {bytes_74_on} B vs {bytes_74_off} B (-{sav_74:.1}%), PSNR={psnr_74:.2} dB"
    );
    println!(
        "Paced 40 kbps UI: full_wire={wire_full} B, 1.0s={:.1}%, 2.5s={:.1}%, PSNR@2.5s={psnr_40k_25s:.2} dB",
        paced_40k.pct_1s, paced_40k.pct_25s
    );

    #[cfg(feature = "raster")]
    {
        let out_dir = std::path::Path::new("/tmp/rudis-opt-tiles");
        std::fs::create_dir_all(out_dir).expect("create /tmp/rudis-opt-tiles");
        save_rgba_png(out_dir.join("scroll-before-0px.png"), &scroll_f0, W, H);
        save_rgba_png(
            out_dir.join("scroll-after-48px-ref.png"),
            &scroll_f1_48,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("scroll-after-48px-decoded.png"),
            &canvas_48,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("scroll-after-74px-decoded.png"),
            &canvas_74,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("paced-40kbps-1s.png"),
            &paced_40k.rgba_1s,
            W,
            H,
        );
        save_rgba_png(
            out_dir.join("paced-40kbps-2.5s.png"),
            &paced_40k.rgba_25s,
            W,
            H,
        );
        println!("Exported PNGs to {}", out_dir.display());
    }
}

#[test]
fn opt2a_coarse_to_fine_720p_40kbps_rtt200ms() {
    use std::collections::VecDeque;

    const W: u32 = 1280;
    const H: u32 = 720;
    const STEP_MS: u64 = 25;
    const ONE_WAY_DELAY: Duration = Duration::from_millis(100); // RTT = 200ms

    let src_rgba = load_or_synthesize_1280x720();
    let cols = W.div_ceil(TILE_SIZE);
    let rows = H.div_ceil(TILE_SIZE);
    let total_tiles = (cols * rows) as usize;

    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: W as u16,
            max_h: H as u16,
            budget_kbps: 40,
        },
        t0,
    );
    enc.push_frame_rgba(&src_rgba, W, H, t0);

    let mut covered = vec![false; total_tiles];
    let mut full_res = vec![false; total_tiles];
    let mut in_flight_data: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut in_flight_acks: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut total_bytes_sent = 0usize;

    struct Snapshot {
        label: &'static str,
        rgba: Vec<u8>,
        coverage_pct: f64,
        full_res_pct: f64,
        psnr_full: f64,
        psnr_text: f64,
        bytes_sent: usize,
    }

    let mut snapshots: Vec<Snapshot> = Vec::new();
    // Text/code UI region matching load_or_synthesize_1280x720().
    let text_x = 320u32;
    let text_y = 160u32;
    let text_w = 540u32;
    let text_h = 300u32;

    // Simulate 4.0s in 25ms ticks (160 steps) with 200ms RTT and 200ms ACK cadence.
    for step in 1..=160u64 {
        let now = t0 + Duration::from_millis(step * STEP_MS);

        while in_flight_acks
            .front()
            .is_some_and(|(deliver_at, _)| *deliver_at <= now)
        {
            if let Some((_, ack)) = in_flight_acks.pop_front() {
                enc.on_tile_ack(sub_id, &ack, now);
            }
        }

        while in_flight_data
            .front()
            .is_some_and(|(deliver_at, _)| *deliver_at <= now)
        {
            if let Some((_, pkt)) = in_flight_data.pop_front() {
                if pkt.get(2) == Some(&PACKET_TYPE_BATCH)
                    && let Ok(batch) = TileBatch::decode(&pkt)
                {
                    for entry in &batch.entries {
                        let tx = u32::from(entry.tile_idx) % cols;
                        let ty = u32::from(entry.tile_idx) / cols;
                        let span = if entry.scale == 2 { 2u32 } else { 1u32 };
                        for dy in 0..span {
                            let cy = ty + dy;
                            if cy >= rows {
                                continue;
                            }
                            for dx in 0..span {
                                let cx = tx + dx;
                                if cx >= cols {
                                    continue;
                                }
                                let idx = (cy * cols + cx) as usize;
                                if idx < total_tiles {
                                    covered[idx] = true;
                                    if entry.scale == 1 {
                                        full_res[idx] = true;
                                    }
                                }
                            }
                        }
                    }
                }
                dec.on_packet(&pkt, now).expect("decode opt2a packet");
            }
        }

        if step % 8 == 0
            && let Some(ack) = dec.take_pending_ack(now)
        {
            in_flight_acks.push_back((now + ONE_WAY_DELAY, ack));
        }

        let pkts = enc.poll_outgoing_packets(true, now);
        for (_, pkt) in pkts {
            total_bytes_sent += pkt.len();
            in_flight_data.push_back((now + ONE_WAY_DELAY, pkt));
        }

        let label = match step {
            40 => Some("t1.0s"),
            60 => Some("t1.5s"),
            100 => Some("t2.5s"),
            160 => Some("t4.0s"),
            _ => None,
        };
        if let Some(label) = label {
            let rgba = dec
                .rgba_frame()
                .map_or_else(|| vec![0u8; (W * H * 4) as usize], |(r, _, _)| r.to_vec());
            let cov_count = covered.iter().filter(|&&v| v).count();
            let full_count = full_res.iter().filter(|&&v| v).count();
            let coverage_pct = (cov_count as f64) * 100.0 / (total_tiles as f64);
            let full_res_pct = (full_count as f64) * 100.0 / (total_tiles as f64);
            let psnr_full = psnr_rgba(&src_rgba, &rgba, W, 0, 0, W, H);
            let psnr_text = psnr_rgba(&src_rgba, &rgba, W, text_x, text_y, text_w, text_h);
            snapshots.push(Snapshot {
                label,
                rgba,
                coverage_pct,
                full_res_pct,
                psnr_full,
                psnr_text,
                bytes_sent: total_bytes_sent,
            });
        }
    }

    let dump = std::env::var("RUDIS_DUMP_OPT2_TILES").ok().as_deref() == Some("1");
    if dump {
        println!("\n=== Opt-2A Coarse-to-Fine (1280x720, 40 kbps, RTT=200ms, ACK=200ms) ===");
        for s in &snapshots {
            println!(
                "{}: cov={:.1}% (black={:.1}%), full_res={:.1}%, PSNR_full={:.2} dB, PSNR_text={:.2} dB, bytes={} B",
                s.label,
                s.coverage_pct,
                100.0 - s.coverage_pct,
                s.full_res_pct,
                s.psnr_full,
                s.psnr_text,
                s.bytes_sent,
            );
        }
        #[cfg(feature = "raster")]
        {
            let out_dir = std::path::Path::new("/tmp/rudis-opt2-tiles");
            std::fs::create_dir_all(out_dir).expect("create /tmp/rudis-opt2-tiles");
            save_rgba_png(out_dir.join("reference.png"), &src_rgba, W, H);
            for s in &snapshots {
                save_rgba_png(out_dir.join(format!("{}.png", s.label)), &s.rgba, W, H);
            }
            println!("Exported Opt-2A PNGs to {}", out_dir.display());
        }
    }

    let snap_15s = &snapshots[1];
    let snap_25s = &snapshots[2];
    let snap_40s = &snapshots[3];
    let uncovered_25s = 100.0 - snap_25s.coverage_pct;

    assert!(
        snap_15s.coverage_pct >= 70.0,
        "expected >= 70% coverage by t=1.5s even on synthetic fallback frame, got cov={:.1}%",
        snap_15s.coverage_pct
    );
    assert!(
        uncovered_25s <= 5.0,
        "expected <= 5% uncovered (black) tiles by t=2.5s, got {uncovered_25s:.1}% (cov={:.1}%)",
        snap_25s.coverage_pct
    );
    assert!(
        snap_40s.full_res_pct > 0.0,
        "expected scale=1 Pass 1 refinement by t=4.0s, got full_res={:.1}%",
        snap_40s.full_res_pct
    );
    if snap_15s.psnr_text < 45.0 {
        assert!(
            snap_40s.psnr_text > snap_15s.psnr_text + 1.0,
            "expected scale=1 refinement to improve text/UI PSNR by >1 dB by t=4.0s: t1.5s={:.2} dB, t4.0s={:.2} dB",
            snap_15s.psnr_text,
            snap_40s.psnr_text
        );
    }
}

#[test]
fn opt3b_scale2_ui_tiles_prefer_indexed_and_roundtrip() {
    let mut comp = zstd::bulk::Compressor::new(3).expect("init zstd compressor");

    // 1. 2-color AA text supertile at scale=2 selects IndexedAa2Bit and beats VP8 in bytes.
    let aa_tile = make_aa_text_tile([24, 26, 30], [235, 238, 244]);
    let aa_enc =
        encode_best_tile_with_compressor(&aa_tile, 20, 2, Some(&mut comp)).expect("encode aa2");
    assert_eq!(
        aa_enc.codec,
        TileCodecKind::IndexedAa2Bit,
        "expected IndexedAa2Bit for 2-color AA text supertile at scale=2"
    );
    let aa_legacy = encode_best_tile_legacy(&aa_tile, 20).expect("legacy encode aa2");
    let aa_zstd = comp.compress(&aa_enc.payload).expect("zstd aa2");
    assert!(
        aa_zstd.len() <= aa_legacy.payload.len(),
        "expected zstd(IndexedAa2Bit) ({} B) <= legacy ({} B)",
        aa_zstd.len(),
        aa_legacy.payload.len()
    );
    let aa_dec = decode_indexed_aa2bit_tile(&aa_enc.payload).expect("decode IndexedAa2Bit");
    assert_eq!(aa_dec.len(), TILE_RGB_BYTES);

    // 2. 3-color UI supertile at scale=2 selects IndexedPalette16Raw.
    let mut ui3_tile = make_solid_tile([24, 26, 30]);
    for y in 4..14usize {
        for x in 4..28usize {
            if (x + y) % 3 == 0 {
                let off = (y * 32 + x) * 3;
                ui3_tile[off..off + 3].copy_from_slice(&[235, 238, 244]);
            }
        }
    }
    for y in 18..28usize {
        for x in 4..28usize {
            if (x + y) % 3 == 0 {
                let off = (y * 32 + x) * 3;
                ui3_tile[off..off + 3].copy_from_slice(&[70, 145, 255]);
            }
        }
    }
    let ui3_enc =
        encode_best_tile_with_compressor(&ui3_tile, 20, 2, Some(&mut comp)).expect("encode pal16");
    assert_eq!(
        ui3_enc.codec,
        TileCodecKind::IndexedPalette16Raw,
        "expected IndexedPalette16Raw for 3-color UI supertile at scale=2"
    );
    let ui3_dec =
        decode_indexed_palette16_raw_tile(&ui3_enc.payload).expect("decode IndexedPalette16Raw");
    assert_eq!(ui3_dec, ui3_tile, "3-color UI tile must round-trip exact");

    // 3. Multi-color photo/gradient tile at scale=2 still falls back to VP8.
    let mut photo_tile = vec![0u8; TILE_RGB_BYTES];
    for y in 0..32usize {
        for x in 0..32usize {
            let off = (y * 32 + x) * 3;
            photo_tile[off] = ((x * 8 + y * 3) & 0xFF) as u8;
            photo_tile[off + 1] = ((y * 7 + (x * x) / 4) & 0xFF) as u8;
            photo_tile[off + 2] = ((255 - x * 6 + y * 4) & 0xFF) as u8;
        }
    }
    let photo_enc =
        encode_best_tile_with_compressor(&photo_tile, 20, 2, Some(&mut comp)).expect("photo");
    assert_eq!(
        photo_enc.codec,
        TileCodecKind::Vp8Tile,
        "expected Vp8Tile for multi-color photo supertile at scale=2"
    );

    // 4. Full batch-zstd + TileDecoder round-trip for scale=2 IndexedAa2Bit & IndexedPalette16Raw.
    let batch = TileBatch {
        stream_epoch: 1,
        frame_w: 128,
        frame_h: 64,
        tile_size: TILE_SIZE as u8,
        flags: BATCH_FLAG_ZSTD_BODY,
        entries: vec![
            TileEntry {
                tile_idx: 0,
                tile_ver: 1,
                codec: aa_enc.codec,
                scale: 2,
                payload: aa_enc.payload,
            },
            TileEntry {
                tile_idx: 2,
                tile_ver: 1,
                codec: ui3_enc.codec,
                scale: 2,
                payload: ui3_enc.payload,
            },
        ],
    };
    let wire = batch
        .encode_with_compressor(Some(&mut comp))
        .expect("encode zstd scale=2 batch");
    let mut dec = TileDecoder::new();
    let updated = dec
        .on_packet(&wire, Instant::now())
        .expect("decode zstd scale=2 batch");
    assert!(updated);
    let (rgba, w, h) = dec.rgba_frame().expect("decoded canvas");
    assert_eq!((w, h), (128, 64));
    assert_eq!(rgba.len(), 128 * 64 * 4);
    assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF));
}

#[test]
fn coarse_pass_for_new_subscriber_does_not_invalidate_synced_subscriber() {
    const W: u32 = 256;
    const H: u32 = 256; // 8x8 = 64 tiles (>= COARSE_PASS_MIN_TILES)

    let paint_tile = |buf: &mut [u8], tx: u32, ty: u32, rgba: [u8; 4]| {
        for y in (ty * TILE_SIZE)..((ty + 1) * TILE_SIZE) {
            for x in (tx * TILE_SIZE)..((tx + 1) * TILE_SIZE) {
                let off = ((y * W + x) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&rgba);
            }
        }
    };

    let sample_tile_center = |buf: &[u8], tx: u32, ty: u32| -> [u8; 4] {
        let x = tx * TILE_SIZE + TILE_SIZE / 2;
        let y = ty * TILE_SIZE + TILE_SIZE / 2;
        let off = ((y * W + x) * 4) as usize;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    };

    // Frame 0: uniform background + distinct colors on tiles (0, 0) and (1, 0).
    let mut frame = vec![0u8; (W * H * 4) as usize];
    for px in frame.as_chunks_mut::<4>().0 {
        *px = [30, 40, 50, 255];
    }
    paint_tile(&mut frame, 0, 0, [80, 120, 160, 255]);
    paint_tile(&mut frame, 1, 0, [40, 160, 80, 255]);

    let mut enc = TileEncoder::new();
    let mut dec_a = TileDecoder::new();
    let mut dec_b = TileDecoder::new();
    let sub_a = Uuid::new_v4();
    let sub_b = Uuid::new_v4();
    let params = TileSubscriberParams {
        max_w: W as u16,
        max_h: H as u16,
        budget_kbps: 120,
    };

    let mut now = Instant::now();
    enc.on_want_tiles(sub_a, params, now);
    enc.push_frame_rgba(&frame, W, H, now);

    // Sync subscriber A completely on Frame 0 (all tiles at ver = 1, full-res).
    for _ in 0..30 {
        now += Duration::from_millis(250);
        for (sid, pkt) in enc.poll_outgoing_packets(false, now) {
            assert_eq!(sid, sub_a);
            dec_a.on_packet(&pkt, now).expect("decode A frame0");
        }
        if let Some(ack) = dec_a.take_pending_ack(now) {
            enc.on_tile_ack(sub_a, &ack, now);
        }
    }

    // Frame 1: change ONLY tile (0, 0) so block (0, 0) has heterogeneous versions:
    // (0, 0) at ver = 2, while static siblings (1, 0), (0, 1), (1, 1) stay at ver = 1.
    paint_tile(&mut frame, 0, 0, [200, 180, 40, 255]);
    now += Duration::from_millis(250);
    enc.push_frame_rgba(&frame, W, H, now);

    for _ in 0..10 {
        now += Duration::from_millis(250);
        for (sid, pkt) in enc.poll_outgoing_packets(false, now) {
            assert_eq!(sid, sub_a);
            dec_a.on_packet(&pkt, now).expect("decode A frame1");
        }
        if let Some(ack) = dec_a.take_pending_ack(now) {
            enc.on_tile_ack(sub_a, &ack, now);
        }
    }
    now += Duration::from_millis(250);
    assert!(
        enc.poll_outgoing_packets(false, now).is_empty(),
        "subscriber A must be fully synced before subscriber B joins"
    );

    // Connect subscriber B on the static frame -> triggers coarse-pass for B.
    enc.on_want_tiles(sub_b, params, now);

    let mut a_extra_packets = 0usize;
    let mut b_saw_coarse_block0 = false;
    let mut b_fine_sibling10_accepted = false;
    let sibling_idx = 1u16; // tile (1, 0), row 0 col 1

    for _ in 0..40 {
        now += Duration::from_millis(250);
        for (sid, pkt) in enc.poll_outgoing_packets(false, now) {
            if sid == sub_a {
                a_extra_packets += 1;
            } else if sid == sub_b {
                let mut pkt_has_fine_sibling10 = false;
                if pkt.get(2) == Some(&PACKET_TYPE_BATCH)
                    && let Ok(batch) = TileBatch::decode(&pkt)
                {
                    for entry in &batch.entries {
                        if entry.scale == 2 && entry.tile_idx == 0 {
                            b_saw_coarse_block0 = true;
                        }
                        if entry.scale == 1 && entry.tile_idx == sibling_idx {
                            pkt_has_fine_sibling10 = true;
                        }
                    }
                }
                let updated = dec_b.on_packet(&pkt, now).expect("decode B frame1");
                if pkt_has_fine_sibling10 && updated {
                    b_fine_sibling10_accepted = true;
                }
            }
        }
        if let Some(ack) = dec_a.take_pending_ack(now) {
            enc.on_tile_ack(sub_a, &ack, now);
        }
        if let Some(ack) = dec_b.take_pending_ack(now) {
            enc.on_tile_ack(sub_b, &ack, now);
        }
    }

    assert_eq!(
        a_extra_packets, 0,
        "coarse-pass for new subscriber B must not invalidate synced static tiles on subscriber A"
    );
    assert!(
        b_saw_coarse_block0,
        "expected new subscriber B to receive coarse scale=2 supertile for block (0, 0)"
    );
    assert!(
        b_fine_sibling10_accepted,
        "expected B decoder to accept fine scale=1 refinement for static sibling (1, 0)"
    );
    let (rgba_b, bw, bh) = dec_b.rgba_frame().expect("B canvas after frame1");
    assert_eq!((bw, bh), (W, H));
    assert_eq!(
        sample_tile_center(rgba_b, 1, 0),
        [40, 160, 80, 255],
        "B must hold crisp fine pixels for static sibling tile (1, 0)"
    );

    // Frame 2: now mutate static sibling tile (1, 0) and verify BOTH A and B receive it
    // (confirming B's earlier coarse ver=2 does not shadow future updates to (1, 0)).
    let updated_color = [230, 50, 200, 255];
    paint_tile(&mut frame, 1, 0, updated_color);
    now += Duration::from_millis(250);
    enc.push_frame_rgba(&frame, W, H, now);

    let mut a_got_frame2 = false;
    let mut b_got_frame2 = false;
    for _ in 0..10 {
        now += Duration::from_millis(250);
        for (sid, pkt) in enc.poll_outgoing_packets(false, now) {
            if sid == sub_a {
                if dec_a.on_packet(&pkt, now).expect("decode A frame2") {
                    a_got_frame2 = true;
                }
            } else if sid == sub_b && dec_b.on_packet(&pkt, now).expect("decode B frame2") {
                b_got_frame2 = true;
            }
        }
        if let Some(ack) = dec_a.take_pending_ack(now) {
            enc.on_tile_ack(sub_a, &ack, now);
        }
        if let Some(ack) = dec_b.take_pending_ack(now) {
            enc.on_tile_ack(sub_b, &ack, now);
        }
    }

    assert!(a_got_frame2, "subscriber A must receive Frame 2 update");
    assert!(b_got_frame2, "subscriber B must receive Frame 2 update");
    let (rgba_a2, _, _) = dec_a.rgba_frame().expect("A canvas after frame2");
    let (rgba_b2, _, _) = dec_b.rgba_frame().expect("B canvas after frame2");
    assert_eq!(sample_tile_center(rgba_a2, 1, 0), updated_color);
    assert_eq!(sample_tile_center(rgba_b2, 1, 0), updated_color);
}

#[test]
fn forged_tile_ack_does_not_force_epoch_rollover() {
    use super::protocol::{TileAck, TileAckEntry};

    const W: u32 = 64;
    const H: u32 = 64;
    let mut enc = TileEncoder::new();
    let mut dec_a = TileDecoder::new();
    let sub_a = Uuid::from_u128(0xAA01);
    let sub_b = Uuid::from_u128(0xBB02);
    let mut now = Instant::now();

    enc.on_want_tiles(sub_a, TileSubscriberParams::default(), now);
    enc.on_want_tiles(sub_b, TileSubscriberParams::default(), now);

    let mut frame = vec![0u8; (W * H * 4) as usize];
    for px in frame.as_chunks_mut::<4>().0 {
        *px = [20, 30, 40, 255];
    }
    enc.push_frame_rgba(&frame, W, H, now);

    let epoch_before = enc.stream_epoch();
    assert!(epoch_before > 0);

    // Let A decode at least one packet to observe the active epoch.
    for _ in 0..4 {
        now += Duration::from_millis(250);
        for (sid, pkt) in enc.poll_outgoing_packets(false, now) {
            if sid == sub_a {
                dec_a.on_packet(&pkt, now).expect("decode A");
            }
        }
        if let Some(ack) = dec_a.take_pending_ack(now) {
            enc.on_tile_ack(sub_a, &ack, now);
        }
    }

    // Forged ACKs from B with unsent tile_ver (0x4000, upper-half wraparound 0x8001,
    // and zero) must be ignored and must NOT trigger an epoch rollover across
    // subsequent tile mutations.
    for forged_ver in [0x4000u16, 0x8001u16, 0u16] {
        let forged = TileAck {
            stream_epoch: epoch_before,
            flags: 0,
            entries: vec![TileAckEntry {
                tile_idx: 0,
                tile_ver: forged_ver,
                res_flag: 1,
            }],
        }
        .encode()
        .expect("encode forged ack");
        enc.on_tile_ack(sub_b, &forged, now);
    }

    // Mutate tile 0 twice on subsequent frames (catches wraparound 0x8001 vs ver=2).
    for color in [[200u8, 100, 50, 255], [50u8, 200, 100, 255]] {
        for y in 0..32usize {
            for x in 0..32usize {
                let off = (y * W as usize + x) * 4;
                frame[off..off + 4].copy_from_slice(&color);
            }
        }
        now += Duration::from_millis(250);
        enc.push_frame_rgba(&frame, W, H, now);
    }

    assert_eq!(
        enc.stream_epoch(),
        epoch_before,
        "forged TileAck from one subscriber must not trigger global advance_epoch()"
    );
}
