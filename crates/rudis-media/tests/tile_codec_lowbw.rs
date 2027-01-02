#![cfg(feature = "tile-codec")]

use std::time::{Duration, Instant};

use rudis_media::tile_codec::{
    MAX_SUBSCRIBERS, MAX_TILE_PACKET_RECV, MAX_TILE_PACKET_SEND, SpeechBudgetState, TILE_MAGIC,
    TILE_SIZE, TileAck, TileAckEntry, TileBatch, TileCodecError, TileCodecKind, TileDecoder,
    TileEncoder, TileEntry, TileSubscriberParams, seq_ge, seq_gt, seq_lt,
};
use uuid::Uuid;

fn make_gradient_rgba(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            out[idx] = ((x * 3 + seed as u32) % 256) as u8;
            out[idx + 1] = ((y * 5 + seed as u32 * 2) % 256) as u8;
            out[idx + 2] = (((x ^ y) + seed as u32 * 3) % 256) as u8;
            // Deliberately vary alpha in source to verify decoder outputs 0xFF everywhere.
            out[idx + 3] = ((x + y) % 200) as u8;
        }
    }
    out
}

fn make_solid_rgba(w: u32, h: u32, r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for px in out.as_chunks_mut::<4>().0 {
        px[0] = r;
        px[1] = g;
        px[2] = b;
        px[3] = a;
    }
    out
}

#[test]
fn tile_packet_roundtrip_and_mtu_1200_limit() {
    let batch = TileBatch {
        stream_epoch: 7,
        frame_w: 1280,
        frame_h: 720,
        tile_size: TILE_SIZE as u8,
        flags: 0x01,
        entries: vec![
            TileEntry {
                tile_idx: 0,
                tile_ver: 1,
                codec: TileCodecKind::ZstdRgb,
                scale: 1,
                payload: vec![0xAA; 100],
            },
            TileEntry {
                tile_idx: 919,
                tile_ver: 65535,
                codec: TileCodecKind::Vp8Tile,
                scale: 2,
                payload: vec![0xBB; 200],
            },
        ],
    };

    let bytes = batch.encode().expect("batch encode");
    assert!(bytes.len() <= MAX_TILE_PACKET_SEND);
    assert_eq!(&bytes[0..2], &TILE_MAGIC);
    assert_eq!(bytes[2], 0x01);

    let decoded = TileBatch::decode(&bytes).expect("batch decode");
    assert_eq!(decoded, batch);

    // Exceeding MAX_TILE_PACKET_SEND on encode must fail.
    let oversized = TileBatch {
        stream_epoch: 1,
        frame_w: 320,
        frame_h: 180,
        tile_size: TILE_SIZE as u8,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: vec![0x11; MAX_TILE_PACKET_SEND],
        }],
    };
    assert_eq!(oversized.encode(), Err(TileCodecError::PacketTooLarge));

    // TileAck roundtrip.
    let ack = TileAck {
        stream_epoch: 7,
        flags: 0,
        entries: vec![
            TileAckEntry {
                tile_idx: 0,
                tile_ver: 1,
                res_flag: 1,
            },
            TileAckEntry {
                tile_idx: 42,
                tile_ver: 100,
                res_flag: 0,
            },
        ],
    };
    let ack_bytes = ack.encode().expect("ack encode");
    assert!(ack_bytes.len() <= MAX_TILE_PACKET_SEND);
    assert_eq!(&ack_bytes[0..2], &TILE_MAGIC);
    assert_eq!(ack_bytes[2], 0x02);
    assert_eq!(TileAck::decode(&ack_bytes).expect("ack decode"), ack);

    // Keepalive TileAck with stream_epoch=0 and ack_count=0 is allowed.
    let keepalive = TileAck {
        stream_epoch: 0,
        flags: 0,
        entries: Vec::new(),
    };
    let ka_bytes = keepalive.encode().expect("keepalive encode");
    assert_eq!(
        TileAck::decode(&ka_bytes).expect("keepalive decode"),
        keepalive
    );

    // Non-empty TileAck with stream_epoch=0 is rejected.
    let bad_ack = TileAck {
        stream_epoch: 0,
        flags: 0,
        entries: vec![TileAckEntry {
            tile_idx: 0,
            tile_ver: 1,
            res_flag: 1,
        }],
    };
    assert_eq!(bad_ack.encode(), Err(TileCodecError::InvalidEpoch));
}

#[test]
fn tile_decoder_rejects_zip_bomb_oob_coords_and_stale_epoch() {
    let mut dec = TileDecoder::new();
    let now = Instant::now();

    // 1. Packet larger than MAX_TILE_PACKET_RECV (1400) is rejected.
    let huge = vec![0u8; MAX_TILE_PACKET_RECV + 1];
    assert_eq!(
        dec.on_packet(&huge, now),
        Err(TileCodecError::PacketTooLarge)
    );

    // 2. Bad magic is rejected.
    let mut bad_magic = vec![0u8; 20];
    bad_magic[0] = b'X';
    bad_magic[1] = b'Y';
    assert_eq!(
        dec.on_packet(&bad_magic, now),
        Err(TileCodecError::InvalidMagic)
    );

    // 3. Invalid tile_size != 32 is rejected.
    let mut bad_tile_size = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![],
    }
    .encode()
    .expect("encode empty batch");
    bad_tile_size[11] = 16;
    assert_eq!(
        dec.on_packet(&bad_tile_size, now),
        Err(TileCodecError::InvalidTileSize(16))
    );

    // 4. Out-of-bounds tile_idx is rejected.
    let oob_batch = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64, // 2x2 = 4 tiles (indices 0..4)
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 4, // OOB!
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: vec![1, 2, 3],
        }],
    };
    let oob_bytes = oob_batch.encode().expect("encode oob");
    assert_eq!(
        dec.on_packet(&oob_bytes, now),
        Err(TileCodecError::TileOutOfBounds)
    );

    // 5. Invalid scale (neither 1 nor 2) is rejected.
    let mut bad_scale_bytes = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: vec![1, 2, 3],
        }],
    }
    .encode()
    .expect("encode");
    // Entry starts at byte 14; scale is at 14 + 5 = 19.
    bad_scale_bytes[19] = 3;
    assert_eq!(
        dec.on_packet(&bad_scale_bytes, now),
        Err(TileCodecError::InvalidScale(3))
    );

    // 6. Truncated payload is rejected.
    let mut truncated = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: vec![0u8; 20],
        }],
    }
    .encode()
    .expect("encode");
    truncated.truncate(truncated.len() - 5);
    assert_eq!(
        dec.on_packet(&truncated, now),
        Err(TileCodecError::Truncated)
    );

    // 7. Zip-bomb (> 32*32*4 bytes decompressed) is rejected.
    let bomb_raw = vec![0x42u8; (TILE_SIZE as usize) * (TILE_SIZE as usize) * 8];
    let bomb_zstd = zstd::bulk::compress(&bomb_raw, 3).expect("compress bomb");
    assert!(bomb_zstd.len() < 200, "zstd bomb should be tiny on wire");
    let bomb_batch = TileBatch {
        stream_epoch: 2,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: bomb_zstd,
        }],
    }
    .encode()
    .expect("encode bomb");
    assert_eq!(
        dec.on_packet(&bomb_batch, now),
        Err(TileCodecError::ZipBomb)
    );

    // 8. Valid packet establishes epoch 5; stale epoch 4 is then rejected.
    let valid_rgb = vec![128u8; 32 * 32 * 3];
    let valid_zstd = zstd::bulk::compress(&valid_rgb, 3).expect("compress valid");
    let epoch5 = TileBatch {
        stream_epoch: 5,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: valid_zstd.clone(),
        }],
    }
    .encode()
    .expect("encode epoch5");
    assert_eq!(dec.on_packet(&epoch5, now), Ok(true));

    let epoch4 = TileBatch {
        stream_epoch: 4,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 2,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: valid_zstd,
        }],
    }
    .encode()
    .expect("encode epoch4");
    assert_eq!(dec.on_packet(&epoch4, now), Err(TileCodecError::StaleEpoch));
}

#[test]
fn tile_codec_720p_edge_row_16px_clipping_and_opaque_alpha() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 1280,
            max_h: 720,
            budget_kbps: 120,
        },
        t0,
    );

    // 1280x720 -> 40 cols x 23 rows, where row 22 has height 16px (720 = 22*32 + 16).
    let mut frame = make_solid_rgba(1280, 720, 20, 40, 60, 0);
    // Paint a distinctive colour in the bottom 16px edge row (y = 704..720).
    for y in 704..720u32 {
        for x in 0..1280u32 {
            let idx = ((y * 1280 + x) * 4) as usize;
            frame[idx] = 220;
            frame[idx + 1] = 30;
            frame[idx + 2] = 180;
            frame[idx + 3] = 10; // non-opaque source alpha
        }
    }

    enc.push_frame_rgba(&frame, 1280, 720, t0);

    // Pump enough ticks for all 920 solid/flat tiles to arrive (very compact via zstd).
    let mut now = t0;
    for _ in 0..40 {
        now += Duration::from_millis(100);
        let pkts = enc.poll_outgoing_packets(false, now);
        for (dst, bytes) in pkts {
            assert_eq!(dst, sub_id);
            assert!(bytes.len() <= MAX_TILE_PACKET_SEND);
            let _ = dec.on_packet(&bytes, now).expect("decode 720p packet");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    let (rgba, w, h) = dec.rgba_frame().expect("decoded canvas present");
    assert_eq!((w, h), (1280, 720));
    assert_eq!(rgba.len(), 1280 * 720 * 4);

    // Every single pixel on the entire 1280x720 canvas must have alpha == 0xFF.
    assert!(
        rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
        "all pixels on decoded canvas must be opaque (0xFF)"
    );

    // Verify bottom 16px row (y = 719) received the distinctive colour accurately.
    let bottom_px = &rgba[((719 * 1280 + 640) * 4)..((719 * 1280 + 640) * 4 + 4)];
    assert!(
        (bottom_px[0] as i32 - 220).abs() <= 10
            && (bottom_px[1] as i32 - 30).abs() <= 10
            && (bottom_px[2] as i32 - 180).abs() <= 10,
        "bottom 16px row mismatch: {:?}",
        bottom_px
    );
}

#[test]
fn tile_codec_supertile_64x64_is_full_res_refined_on_still() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 256,
            max_h: 128,
            budget_kbps: 120,
        },
        t0,
    );

    // Frame 1: solid baseline.
    let f1 = make_solid_rgba(256, 128, 10, 10, 10, 255);
    enc.push_frame_rgba(&f1, 256, 128, t0);
    let mut now = t0;
    for _ in 0..10 {
        now += Duration::from_millis(100);
        for (_, pkt) in enc.poll_outgoing_packets(false, now) {
            dec.on_packet(&pkt, now).expect("decode f1");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    // Frame 2: 100% dirty (>35% threshold) -> triggers scale=2 supertiles.
    let f2 = make_gradient_rgba(256, 128, 77);
    now += Duration::from_millis(50);
    enc.push_frame_rgba(&f2, 256, 128, now);

    let mut saw_scale2 = false;
    let mut saw_ack_coarse = false;
    for _ in 0..6 {
        now += Duration::from_millis(100);
        for (_, pkt) in enc.poll_outgoing_packets(false, now) {
            let parsed = TileBatch::decode(&pkt).expect("parse f2");
            if parsed.entries.iter().any(|e| e.scale == 2) {
                saw_scale2 = true;
            }
            dec.on_packet(&pkt, now).expect("decode f2");
        }
        if let Some(ack_bytes) = dec.take_pending_ack(now) {
            let ack = TileAck::decode(&ack_bytes).expect("parse ack");
            if ack.entries.iter().any(|e| e.res_flag == 0) {
                saw_ack_coarse = true;
            }
            enc.on_tile_ack(sub_id, &ack_bytes, now);
        }
    }
    assert!(
        saw_scale2,
        "expected scale=2 supertiles on >35% dirty frame"
    );
    assert!(saw_ack_coarse, "expected res_flag=0 ACK for supertile");

    // Now screen becomes still (same frame f2 pushed again -> 0% dirty):
    // encoder must refine coarse tiles to scale=1 (is_full_res = true).
    now += Duration::from_millis(100);
    enc.push_frame_rgba(&f2, 256, 128, now);

    let mut saw_scale1_refine = false;
    let mut saw_ack_full_res = false;
    for _ in 0..40 {
        now += Duration::from_millis(100);
        for (_, pkt) in enc.poll_outgoing_packets(false, now) {
            let parsed = TileBatch::decode(&pkt).expect("parse refine");
            if parsed.entries.iter().any(|e| e.scale == 1) {
                saw_scale1_refine = true;
            }
            dec.on_packet(&pkt, now).expect("decode refine");
        }
        if let Some(ack_bytes) = dec.take_pending_ack(now) {
            let ack = TileAck::decode(&ack_bytes).expect("parse ack");
            if ack.entries.iter().any(|e| e.res_flag == 1) {
                saw_ack_full_res = true;
            }
            enc.on_tile_ack(sub_id, &ack_bytes, now);
        }
    }
    assert!(
        saw_scale1_refine,
        "expected scale=1 refinement on still screen"
    );
    assert!(saw_ack_full_res, "expected res_flag=1 ACK after refinement");
}

#[test]
fn tile_codec_rfc1982_wraparound_out_of_order_and_duplicate_reack() {
    // Direct RFC-1982 wraparound checks.
    assert!(seq_gt(1, 65535));
    assert!(seq_gt(0, 65535));
    assert!(seq_gt(1, 0));
    assert!(!seq_gt(65535, 1));
    assert!(seq_lt(65535, 1));
    assert!(seq_ge(42, 42));
    assert!(!seq_gt(32768, 0));

    let mut dec = TileDecoder::new();
    let t0 = Instant::now();

    let rgb_v_old = vec![10u8; 32 * 32 * 3];
    let rgb_v_new = vec![200u8; 32 * 32 * 3];
    let z_old = zstd::bulk::compress(&rgb_v_old, 3).expect("z_old");
    let z_new = zstd::bulk::compress(&rgb_v_new, 3).expect("z_new");

    // Apply version 65535.
    let p_65535 = TileBatch {
        stream_epoch: 1,
        frame_w: 32,
        frame_h: 32,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 65535,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: z_old.clone(),
        }],
    }
    .encode()
    .expect("p_65535");
    assert_eq!(dec.on_packet(&p_65535, t0), Ok(true));
    let _ = dec.take_pending_ack(t0);

    // Apply version 1 (newer across u16 wraparound!).
    let p_1 = TileBatch {
        stream_epoch: 1,
        frame_w: 32,
        frame_h: 32,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: z_new.clone(),
        }],
    }
    .encode()
    .expect("p_1");
    let t1 = t0 + Duration::from_millis(250);
    assert_eq!(dec.on_packet(&p_1, t1), Ok(true));
    let (rgba, _, _) = dec.rgba_frame().expect("canvas");
    assert_eq!(rgba[0], 200);
    let _ = dec.take_pending_ack(t1);

    // Out-of-order stale packet (version 65535) must be ignored (returns Ok(false), canvas stays 200).
    let t2 = t1 + Duration::from_millis(250);
    assert_eq!(dec.on_packet(&p_65535, t2), Ok(false));
    let (rgba, _, _) = dec.rgba_frame().expect("canvas");
    assert_eq!(rgba[0], 200);

    // Duplicate of current version 1 must NOT alter canvas (Ok(false)),
    // but MUST still queue a TileAck for (tile_idx=0, tile_ver=1, res_flag=1).
    let t3 = t2 + Duration::from_millis(250);
    assert_eq!(dec.on_packet(&p_1, t3), Ok(false));
    let ack_bytes = dec
        .take_pending_ack(t3)
        .expect("duplicate must trigger re-ack");
    let ack = TileAck::decode(&ack_bytes).expect("decode re-ack");
    assert_eq!(ack.entries.len(), 1);
    assert_eq!(
        ack.entries[0],
        TileAckEntry {
            tile_idx: 0,
            tile_ver: 1,
            res_flag: 1,
        }
    );
}

#[test]
fn tile_codec_keepalive_3s_prevents_10s_subscriber_expiry_on_still_screen() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 160,
            max_h: 90,
            budget_kbps: 60,
        },
        t0,
    );
    let frame = make_solid_rgba(160, 90, 50, 100, 150, 255);
    enc.push_frame_rgba(&frame, 160, 90, t0);

    // Deliver initial frame and ACK it.
    let mut now = t0;
    for _ in 0..5 {
        now += Duration::from_millis(200);
        for (_, pkt) in enc.poll_outgoing_packets(false, now) {
            dec.on_packet(&pkt, now).expect("decode");
        }
        if let Some(ack) = dec.take_pending_ack(now) {
            enc.on_tile_ack(sub_id, &ack, now);
        }
    }

    // Simulate 25 seconds of completely still screen with keepalive ACKs every 3s.
    let mut keepalives_sent = 0usize;
    for _ in 0..25 {
        now += Duration::from_secs(1);
        let pkts = enc.poll_outgoing_packets(false, now);
        for (_, pkt) in pkts {
            dec.on_packet(&pkt, now).expect("decode");
        }
        if let Some(ack_bytes) = dec.take_pending_ack(now) {
            let ack = TileAck::decode(&ack_bytes).expect("parse keepalive");
            if ack.entries.is_empty() {
                keepalives_sent += 1;
            }
            enc.on_tile_ack(sub_id, &ack_bytes, now);
        }
    }
    assert!(
        keepalives_sent >= 7,
        "expected >= 7 keepalives in 25s, got {keepalives_sent}"
    );
    assert!(
        enc.has_subscribers(),
        "subscriber must stay alive via 3s keepalive"
    );

    // Now stop sending keepalives for 11 seconds -> subscriber must expire (10s timeout).
    now += Duration::from_secs(11);
    let _ = enc.poll_outgoing_packets(false, now);
    assert!(
        !enc.has_subscribers(),
        "subscriber must expire after 10s without ACK"
    );
}

#[test]
fn tile_codec_speech_adaptive_budget_40k_vs_60k_under_5_and_10_pct_loss() {
    for (speech_active, loss_mod, max_expected_kbps, min_expected_kbps) in [
        (true, 20u32, 46.0f64, 30.0f64),  // 5% loss, speech active (~40 kbps)
        (false, 10u32, 66.0f64, 48.0f64), // 10% loss, speech idle (~60 kbps)
    ] {
        let mut enc = TileEncoder::with_speech_budget(SpeechBudgetState {
            speech_active_kbps: 40,
            speech_idle_kbps: 60,
        });
        let mut dec = TileDecoder::new();
        let sub_id = Uuid::new_v4();
        let t0 = Instant::now();

        enc.on_want_tiles(
            sub_id,
            TileSubscriberParams {
                max_w: 640,
                max_h: 360,
                budget_kbps: 120,
            },
            t0,
        );

        let mut now = t0;
        let mut total_bytes = 0usize;
        let mut pkt_seq = 0u32;
        let duration_secs = 4u32;

        // 4 seconds at 50ms ticks (80 ticks), pushing changing frames every 200ms.
        for tick in 0..(duration_secs * 20) {
            now += Duration::from_millis(50);
            if tick.is_multiple_of(4) {
                let frame = make_gradient_rgba(640, 360, (tick % 251) as u8);
                enc.push_frame_rgba(&frame, 640, 360, now);
            }
            for (_, pkt) in enc.poll_outgoing_packets(speech_active, now) {
                assert!(pkt.len() <= MAX_TILE_PACKET_SEND);
                total_bytes += pkt.len();
                pkt_seq += 1;
                // Deterministic packet loss (1/loss_mod = 5% or 10%).
                if !pkt_seq.is_multiple_of(loss_mod) {
                    dec.on_packet(&pkt, now).expect("decode under loss");
                }
            }
            if let Some(ack) = dec.take_pending_ack(now) {
                enc.on_tile_ack(sub_id, &ack, now);
            }
        }

        let measured_kbps = (total_bytes as f64 * 8.0) / (duration_secs as f64 * 1000.0);
        assert!(
            measured_kbps <= max_expected_kbps && measured_kbps >= min_expected_kbps,
            "speech_active={speech_active} loss=1/{loss_mod}: measured {measured_kbps:.1} kbps not in [{min_expected_kbps}, {max_expected_kbps}]"
        );
        assert!(
            dec.rgba_frame().is_some(),
            "decoder should have rendered frames under loss"
        );
    }
}

#[test]
fn tile_encoder_zero_overhead_when_no_subscribers_and_shared_cache_for_8_max() {
    let mut enc = TileEncoder::new();
    let t0 = Instant::now();
    assert!(!enc.has_subscribers());
    assert_eq!(enc.stream_epoch(), 0);

    // Zero Degradation on Normal: pushing frames with 0 subscribers is a complete no-op.
    let frame = make_gradient_rgba(1280, 720, 1);
    enc.push_frame_rgba(&frame, 1280, 720, t0);
    assert_eq!(
        enc.stream_epoch(),
        0,
        "no epoch/buffers allocated with 0 subscribers"
    );
    assert!(
        enc.poll_outgoing_packets(false, t0 + Duration::from_millis(100))
            .is_empty()
    );

    // Subscribe MAX_SUBSCRIBERS + 2 (10) -> only 8 accepted.
    let mut subs = Vec::new();
    for _ in 0..(MAX_SUBSCRIBERS + 2) {
        let id = Uuid::new_v4();
        enc.on_want_tiles(
            id,
            TileSubscriberParams {
                max_w: 320,
                max_h: 180,
                budget_kbps: 60,
            },
            t0,
        );
        subs.push(id);
    }
    assert_eq!(enc.subscriber_count(), MAX_SUBSCRIBERS);

    let f_small = make_gradient_rgba(320, 180, 5);
    enc.push_frame_rgba(&f_small, 320, 180, t0);
    assert_eq!(enc.stream_epoch(), 1);

    let pkts = enc.poll_outgoing_packets(false, t0 + Duration::from_millis(200));
    assert!(!pkts.is_empty());
    // All 8 subscribers share the encoded tile cache -> cache hits must be significantly > 0.
    assert!(
        enc.cache_hits() > 0,
        "expected shared tile cache hits across 8 subscribers, misses={}, hits={}",
        enc.cache_misses(),
        enc.cache_hits()
    );

    // Removing all subscribers preserves monotonic stream_epoch (never resets to 0).
    for id in &subs {
        enc.on_stop_tiles(*id);
    }
    assert!(!enc.has_subscribers());
    assert_eq!(enc.stream_epoch(), 1);

    // Re-subscribing advances stream_epoch to 2 (strictly monotonic).
    enc.on_want_tiles(
        subs[0],
        TileSubscriberParams::default(),
        t0 + Duration::from_secs(1),
    );
    enc.push_frame_rgba(&f_small, 320, 180, t0 + Duration::from_secs(1));
    assert_eq!(enc.stream_epoch(), 2);
}

#[test]
fn tile_codec_vp8_strips_riff_header_rejects_forged_vp8_dims_and_reset() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        },
        t0,
    );

    // High-entropy textured frame where lossy VP8 beats lossless zstd.
    let mut textured = vec![0u8; 160 * 90 * 4];
    let mut state = 0x1234_5678u32;
    for px in textured.as_chunks_mut::<4>().0 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        px[0] = (state >> 24) as u8;
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        px[1] = (state >> 24) as u8;
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        px[2] = (state >> 24) as u8;
        px[3] = 0;
    }

    enc.push_frame_rgba(&textured, 160, 90, t0);
    let pkts = enc.poll_outgoing_packets(false, t0 + Duration::from_millis(500));
    assert!(!pkts.is_empty());

    let mut saw_vp8 = false;
    for (_, pkt) in &pkts {
        let parsed = TileBatch::decode(pkt).expect("decode batch");
        for entry in &parsed.entries {
            if entry.codec == TileCodecKind::Vp8Tile {
                saw_vp8 = true;
                assert!(
                    !entry.payload.starts_with(b"RIFF"),
                    "RIFF header must be stripped"
                );
                assert_eq!(
                    &entry.payload[3..6],
                    &[0x9d, 0x01, 0x2a],
                    "raw VP8 start code"
                );
            }
        }
        dec.on_packet(pkt, t0 + Duration::from_millis(500))
            .expect("decode vp8 batch");
    }
    assert!(
        saw_vp8,
        "expected Vp8Tile to win over ZstdRgb on high-entropy tile"
    );

    let (rgba, w, h) = dec.rgba_frame().expect("canvas present");
    assert_eq!((w, h), (160, 90));
    assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF));

    // Forged VP8 header claiming 16384x16384 must be rejected before Vp8Decoder allocation.
    let mut forged_vp8 = vec![0u8; 16];
    forged_vp8[0] = 0x00; // keyframe bit = 0
    forged_vp8[3] = 0x9d;
    forged_vp8[4] = 0x01;
    forged_vp8[5] = 0x2a;
    forged_vp8[6..8].copy_from_slice(&16383u16.to_le_bytes());
    forged_vp8[8..10].copy_from_slice(&16383u16.to_le_bytes());
    let forged_pkt = TileBatch {
        stream_epoch: 1,
        frame_w: 160,
        frame_h: 90,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 99,
            codec: TileCodecKind::Vp8Tile,
            scale: 1,
            payload: forged_vp8,
        }],
    }
    .encode()
    .expect("encode forged vp8");
    assert_eq!(
        dec.on_packet(&forged_pkt, t0 + Duration::from_secs(1)),
        Err(TileCodecError::InvalidGeometry)
    );

    // reset() clears canvas and epoch.
    dec.reset();
    assert!(dec.rgba_frame().is_none());
}

#[test]
fn tile_codec_zstd_rejects_window_log_above_12() {
    use std::io::Write;
    // Build a tiny valid zstd frame (3072 B uncompressed = 32x32 RGB8) whose
    // header declares window_log = 15 (32 KiB > 2^12 = 4096 B).
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).expect("zstd encoder");
    encoder.window_log(15).expect("set window_log=15");
    encoder
        .write_all(&vec![0x5Au8; 32 * 32 * 3])
        .expect("write payload");
    let frame = encoder.finish().expect("finish zstd frame");

    assert_eq!(
        rudis_media::tile_codec::protocol::decompress_zstd_tile(&frame),
        Err(TileCodecError::ZipBomb),
        "zstd frame with window_log > 12 must be rejected before window allocation"
    );

    // Also verify TileDecoder::on_packet rejects the frame cleanly.
    let pkt = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::ZstdRgb,
            scale: 1,
            payload: frame,
        }],
    }
    .encode()
    .expect("encode batch");
    let mut dec = TileDecoder::new();
    assert_eq!(
        dec.on_packet(&pkt, Instant::now()),
        Err(TileCodecError::ZipBomb)
    );
}

#[test]
fn tile_codec_vp8_rejects_forged_first_partition_size() {
    let mut dec = TileDecoder::new();
    let t0 = Instant::now();

    // Forged 10-byte VP8 keyframe header with valid 32x32 dimensions but
    // first_partition_size = 0x7_ffff (~512 KiB) exceeding payload.len().
    let mut oversized_part = [0u8; 10];
    let frame_tag: u32 = 0x7_ffff << 5; // keyframe (bit 0 = 0), max 19-bit first_part_size
    oversized_part[0] = (frame_tag & 0xff) as u8;
    oversized_part[1] = ((frame_tag >> 8) & 0xff) as u8;
    oversized_part[2] = ((frame_tag >> 16) & 0xff) as u8;
    oversized_part[3] = 0x9d;
    oversized_part[4] = 0x01;
    oversized_part[5] = 0x2a;
    oversized_part[6..8].copy_from_slice(&32u16.to_le_bytes());
    oversized_part[8..10].copy_from_slice(&32u16.to_le_bytes());

    let pkt_oversized = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::Vp8Tile,
            scale: 1,
            payload: oversized_part.to_vec(),
        }],
    }
    .encode()
    .expect("encode forged oversized first_part_size");
    assert_eq!(
        dec.on_packet(&pkt_oversized, t0),
        Err(TileCodecError::InvalidPayload)
    );

    // Forged 10-byte VP8 keyframe header with first_partition_size == 0.
    let mut zero_part = oversized_part;
    zero_part[0] = 0;
    zero_part[1] = 0;
    zero_part[2] = 0;
    let pkt_zero = TileBatch {
        stream_epoch: 1,
        frame_w: 64,
        frame_h: 64,
        tile_size: 32,
        flags: 0,
        entries: vec![TileEntry {
            tile_idx: 0,
            tile_ver: 1,
            codec: TileCodecKind::Vp8Tile,
            scale: 1,
            payload: zero_part.to_vec(),
        }],
    }
    .encode()
    .expect("encode forged zero first_part_size");
    assert_eq!(
        dec.on_packet(&pkt_zero, t0),
        Err(TileCodecError::InvalidPayload)
    );
}

#[test]
fn tile_codec_supertile_budget_miss_does_not_mutate_tile_versions() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    // 64x64 = 2x2 tiles (single 64x64 supertile).
    // Minimum budget: 20 kbps = 2500 B/s.
    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 160,
            max_h: 90,
            budget_kbps: 20,
        },
        t0,
    );

    // Frame 0: solid black, deliver and ACK all 4 tiles at tile_ver = 1.
    // 28 ms at 2500 B/s = 70 B: enough for one 58 B batch of 4 solid-black SolidFill tiles,
    // leaving ~12 B in the token bucket.
    let frame0 = make_solid_rgba(64, 64, 0, 0, 0, 255);
    enc.push_frame_rgba(&frame0, 64, 64, t0);
    let mut t = t0 + Duration::from_millis(28);
    let init_pkts = enc.poll_outgoing_packets(false, t);
    assert!(!init_pkts.is_empty(), "initial solid frame should be sent");
    for (_, pkt) in &init_pkts {
        dec.on_packet(pkt, t).expect("decode initial");
    }
    let ack = dec.take_pending_ack(t).expect("initial ack");
    enc.on_tile_ack(sub_id, &ack, t);

    // Push frame 1 where 3 of 4 tiles (0, 1, 2) become high-entropy noise
    // (dirty_count = 3 -> 75% > 35% -> supertile_active = true), while tile 3
    // (bottom-right) remains untouched solid black (version stays 1).
    let mut frame1 = frame0.clone();
    let mut state = 0xCAFE_BABEu32;
    for y in 0..64u32 {
        for x in 0..64u32 {
            if x >= 32 && y >= 32 {
                continue; // keep tile 3 identical to frame0
            }
            let off = ((y * 64 + x) * 4) as usize;
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            frame1[off] = (state >> 24) as u8;
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            frame1[off + 1] = (state >> 24) as u8;
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            frame1[off + 2] = (state >> 24) as u8;
            frame1[off + 3] = 255;
        }
    }
    enc.push_frame_rgba(&frame1, 64, 64, t);

    // Poll with just 8 ms refill (+20 B -> ~35-40 B total): enough to enter
    // build_batch_for_subscriber (>= 29 B threshold), but smaller than the encoded
    // noisy supertile entry even at VP8 Q=26.
    t += Duration::from_millis(8);
    let pkts = enc.poll_outgoing_packets(false, t);
    assert!(
        pkts.is_empty(),
        "supertile must not fit in ~35-40 B budget window"
    );

    // Push frame 2 identical to frame 1 -> dirty_count == 0 -> supertile_active = false.
    enc.push_frame_rgba(&frame1, 64, 64, t);

    // Now give generous budget and inspect all scale=1 tiles emitted.
    t += Duration::from_secs(1);
    let mut sent_tile_indices = Vec::new();
    for _ in 0..4 {
        for (_, pkt) in enc.poll_outgoing_packets(false, t) {
            let batch = TileBatch::decode(&pkt).expect("decode batch");
            for entry in batch.entries {
                assert_eq!(entry.scale, 1);
                sent_tile_indices.push(entry.tile_idx);
            }
        }
        t += Duration::from_millis(500);
    }

    assert!(
        !sent_tile_indices.contains(&3),
        "unchanged tile 3 must not have its version mutated by a budget-rejected supertile; sent: {sent_tile_indices:?}"
    );
}

#[test]
fn tile_codec_large_version_divergence_rolls_epoch_without_rollback() {
    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    enc.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        },
        t0,
    );

    // Frame 0: solid black 64x64 (2x2 tiles), deliver and ACK all tiles.
    let mut frame = make_solid_rgba(64, 64, 0, 0, 0, 255);
    enc.push_frame_rgba(&frame, 64, 64, t0);
    let mut t = t0 + Duration::from_millis(500);
    for (_, pkt) in enc.poll_outgoing_packets(false, t) {
        dec.on_packet(&pkt, t).expect("decode frame 0");
    }
    if let Some(ack) = dec.take_pending_ack(t) {
        enc.on_tile_ack(sub_id, &ack, t);
    }
    let initial_epoch = enc.stream_epoch();
    assert_eq!(initial_epoch, 1);

    // Toggle only tile (0, 0) for 0x8004 frames (stepping by 4 LSB to clear the ±2 LSB deadband)
    // while tiles (1, 0), (0, 1), (1, 1) stay static.
    // Periodically send keepalive ACKs so the subscriber does not expire.
    for step in 0..0x8004u32 {
        frame[0] = ((step.wrapping_mul(4)) & 0xFF) as u8;
        frame[1] = (((step.wrapping_mul(4)) >> 8) & 0xFF) as u8;
        enc.push_frame_rgba(&frame, 64, 64, t);
        if step % 0x2000 == 0x1FFF {
            t += Duration::from_millis(100);
            for (_, pkt) in enc.poll_outgoing_packets(false, t) {
                dec.on_packet(&pkt, t).expect("decode mid-stream");
            }
            if let Some(ack) = dec.take_pending_ack(t) {
                enc.on_tile_ack(sub_id, &ack, t);
            }
        }
    }

    assert!(
        enc.stream_epoch() > initial_epoch,
        "encoder must advance stream_epoch before tile_versions diverge by >= 0x4000"
    );

    // Now trigger a supertile update (change 3 of 4 tiles) and verify decoder converges cleanly.
    for y in 0..64u32 {
        for x in 0..64u32 {
            if x >= 32 && y >= 32 {
                continue;
            }
            let off = ((y * 64 + x) * 4) as usize;
            frame[off] = 200;
            frame[off + 1] = 100;
            frame[off + 2] = 50;
            frame[off + 3] = 255;
        }
    }
    enc.push_frame_rgba(&frame, 64, 64, t);
    t += Duration::from_millis(500);
    let mut updated = false;
    for (_, pkt) in enc.poll_outgoing_packets(false, t) {
        if dec.on_packet(&pkt, t).expect("decode after divergence") {
            updated = true;
        }
    }
    assert!(
        updated,
        "decoder must accept tiles after large version divergence without RFC-1982 rollback"
    );
}
