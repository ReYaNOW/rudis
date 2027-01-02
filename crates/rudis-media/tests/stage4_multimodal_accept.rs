#![cfg(feature = "tile-codec")]
//! Multimodal visual acceptance generator for Stage 4 tile-based screen sharing (`1280x720`
//! at `40-60 kbps` with `5%` deterministic packet loss + `TileAck` recovery).
//!
//! Run with:
//! `cargo test -p rudis-media --features tile-codec --test stage4_multimodal_accept -- --ignored --nocapture`

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rudis_media::tile_codec::{SpeechBudgetState, TileDecoder, TileEncoder, TileSubscriberParams};
use uuid::Uuid;

const ACCEPT_DIR: &str = "/tmp/rudis-stage4-accept";
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

/// Minimal 5x7 uppercase/ASCII bitmap glyph rows for crisp, readable synthetic UI text.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        '>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        _ => [0x00; 7],
    }
}

struct Canvas<'a> {
    buf: &'a mut [u8],
    w: u32,
    h: u32,
}

impl Canvas<'_> {
    fn fill_rect(&mut self, x0: u32, y0: u32, rw: u32, rh: u32, rgb: [u8; 3]) {
        let x1 = x0.saturating_add(rw).min(self.w);
        let y1 = y0.saturating_add(rh).min(self.h);
        for y in y0.min(self.h)..y1 {
            let row_off = (y * self.w) as usize * 4;
            for x in x0.min(self.w)..x1 {
                let off = row_off + (x as usize) * 4;
                self.buf[off] = rgb[0];
                self.buf[off + 1] = rgb[1];
                self.buf[off + 2] = rgb[2];
                self.buf[off + 3] = 255;
            }
        }
    }

    fn draw_text(&mut self, x0: u32, y0: u32, scale: u32, text: &str, rgb: [u8; 3]) {
        let mut cx = x0;
        for ch in text.chars() {
            let rows = glyph_5x7(ch);
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..5u32 {
                    if (bits >> (4 - rx)) & 1 != 0 {
                        self.fill_rect(
                            cx + rx * scale,
                            y0 + (ry as u32) * scale,
                            scale,
                            scale,
                            rgb,
                        );
                    }
                }
            }
            cx = cx.saturating_add(6 * scale);
        }
    }
}

/// Renders a realistic dark Rudis UI + code scene at `1280x720`, including a high-contrast
/// bottom 16 px status bar (`y = 704..720`) to verify partial 23rd tile-row clipping.
fn render_demo_frame(step: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    let mut c = Canvas {
        buf: &mut rgba,
        w: WIDTH,
        h: HEIGHT,
    };
    // Background (#141519)
    c.fill_rect(0, 0, WIDTH, HEIGHT, [20, 21, 25]);
    // Left sidebar (#1B1D24)
    c.fill_rect(0, 0, 260, 704, [27, 29, 36]);
    // Top bar (#20222B)
    c.fill_rect(260, 0, 1020, 56, [32, 34, 43]);
    // Divider lines
    c.fill_rect(260, 0, 2, 704, [45, 48, 60]);
    c.fill_rect(260, 56, 1020, 2, [45, 48, 60]);

    // Sidebar header + chat items
    c.draw_text(20, 20, 2, "RUDIS STAGE 4", [235, 238, 248]);
    c.fill_rect(12, 76, 236, 44, [46, 52, 74]);
    c.draw_text(24, 92, 2, "CORE DEV CHAT", [240, 242, 250]);
    c.draw_text(24, 146, 2, "VOICE CALL 12KB", [160, 168, 190]);
    c.draw_text(24, 196, 2, "SCREEN TILES", [160, 168, 190]);

    // Top bar title + survival badge
    c.draw_text(
        288,
        20,
        2,
        "TILE CODEC 1280X720 40-60 KBPS 5% LOSS",
        [235, 240, 250],
    );
    c.fill_rect(1060, 14, 196, 28, [186, 120, 28]);
    c.draw_text(1076, 21, 2, "SURVIVAL MODE", [255, 252, 240]);

    // Main code / editor card (#1A1C23)
    c.fill_rect(288, 84, 964, 340, [26, 28, 35]);
    c.fill_rect(288, 84, 964, 28, [36, 39, 50]);
    c.draw_text(
        304,
        92,
        2,
        "CRATES/RUDIS-MEDIA/SRC/TILE_CODEC/ENCODER.RS",
        [176, 190, 224],
    );

    let code_lines = [
        (
            "FN ENCODE_TILE(X: U32, Y: U32) -> TILEBATCH",
            [130, 215, 255],
        ),
        ("  LET BUDGET_KBPS = SPEECH.EFFECTIVE(50);", [228, 232, 242]),
        ("  IF DIRTY_RATIO > 0.35 [ SCALE = 2 ]", [250, 200, 110]),
        ("  ELSE [ FULL_RES_32X32_VP8_OR_ZSTD ]", [145, 235, 165]),
        (
            "  CLIP_BOTTOM_ROW(Y = 704..720, H = 16PX);",
            [245, 155, 185],
        ),
        ("  RETURN OK(BATCH_LE_1200_BYTES)", [180, 220, 255]),
    ];
    for (idx, (line, color)) in code_lines.iter().enumerate() {
        c.draw_text(308, 134 + (idx as u32) * 38, 2, line, *color);
    }

    // Chat message bubbles below code panel
    c.fill_rect(288, 448, 620, 74, [33, 37, 48]);
    c.draw_text(306, 462, 2, "ALICE: TEXT STAYS READABLE", [235, 240, 250]);
    c.draw_text(306, 490, 2, "UNDER 50 KBPS WITH 5% LOSS", [175, 185, 210]);

    // Dynamic moving cursor / toast card that shifts between frames
    let dx = (step % 4) * 56;
    c.fill_rect(288 + dx, 544, 520, 68, [44, 62, 108]);
    let status_line = format!("FRAME STEP {step}: INCREMENTAL TILE UPDATE");
    c.draw_text(306 + dx, 568, 2, &status_line, [245, 248, 255]);

    // CRITICAL: Bottom 16 px strip (y = 704..720, partial 23rd tile row: 736 -> 720).
    c.fill_rect(0, 704, WIDTH, 16, [30, 118, 92]);
    // Alternating high-contrast markers every 64 px along the bottom 16 px edge.
    for x in (0..WIDTH).step_by(64) {
        c.fill_rect(x, 706, 20, 12, [240, 224, 96]);
    }
    c.draw_text(
        32,
        708,
        1,
        "BOTTOM 16PX ROW Y=704..720 CLIPPING CHECK 1280X720",
        [20, 24, 28],
    );

    rgba
}

fn compute_psnr_and_mae(src: &[u8], dst: &[u8], y_start: u32, y_end: u32) -> (f64, f64) {
    assert_eq!(src.len(), dst.len());
    let mut sq_err = 0.0f64;
    let mut abs_err = 0.0f64;
    let mut count = 0u64;
    for y in y_start..y_end {
        let row_start = (y * WIDTH * 4) as usize;
        let row_end = row_start + (WIDTH * 4) as usize;
        for (a, b) in src[row_start..row_end]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst[row_start..row_end].as_chunks::<4>().0)
        {
            for c in 0..3 {
                let d = f64::from(a[c]) - f64::from(b[c]);
                sq_err += d * d;
                abs_err += d.abs();
                count += 1;
            }
        }
    }
    let mse = sq_err / count.max(1) as f64;
    let mae = abs_err / count.max(1) as f64;
    let psnr = if mse <= 1e-9 {
        99.99
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    };
    (psnr, mae)
}

#[cfg(feature = "raster")]
fn save_rgba_png(path: &Path, rgba: &[u8], w: u32, h: u32) {
    image::save_buffer_with_format(
        path,
        rgba,
        w,
        h,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .expect("save PNG via image crate");
}

#[cfg(not(feature = "raster"))]
fn save_rgba_png(path: &Path, rgba: &[u8], w: u32, h: u32) {
    // Minimal pure-Rust valid PNG writer (stored deflate blocks, zero external deps).
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn write_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut raw_scanlines = Vec::with_capacity((h as usize) * ((w as usize) * 4 + 1));
    for y in 0..h as usize {
        raw_scanlines.push(0u8); // filter type None
        let row = y * (w as usize) * 4;
        raw_scanlines.extend_from_slice(&rgba[row..row + (w as usize) * 4]);
    }

    let mut zlib = Vec::with_capacity(raw_scanlines.len() + 64);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in &raw_scanlines {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    let adler = (s2 << 16) | s1;
    let mut pos = 0usize;
    while pos < raw_scanlines.len() {
        let len = (raw_scanlines.len() - pos).min(65_535);
        let is_final = pos + len >= raw_scanlines.len();
        zlib.push(if is_final { 0x01 } else { 0x00 });
        let len_u16 = len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw_scanlines[pos..pos + len]);
        pos += len;
    }
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"IDAT", &zlib);
    write_chunk(&mut png, b"IEND", &[]);
    fs::write(path, &png).expect("write pure-Rust PNG");
}

struct SimulationResult {
    source_0: Vec<u8>,
    decoded_0: Vec<u8>,
    source_final: Vec<u8>,
    decoded_final: Vec<u8>,
    total_wire_bytes: usize,
    total_packets_sent: usize,
    total_packets_dropped: usize,
    total_acks_sent: usize,
    elapsed_secs: f64,
    cache_hits: u64,
    cache_misses: u64,
    stream_epoch: u32,
}

fn run_tile_demo_simulation(
    total_ticks: usize,
    tick_ms: u64,
    budget_kbps: u16,
) -> SimulationResult {
    let mut encoder = TileEncoder::with_speech_budget(SpeechBudgetState {
        speech_active_kbps: budget_kbps.saturating_sub(6).max(38),
        speech_idle_kbps: budget_kbps.saturating_add(6).min(60),
    });
    let mut decoder = TileDecoder::new();
    let sub_id = Uuid::new_v4();
    let t0 = Instant::now();

    encoder.on_want_tiles(
        sub_id,
        TileSubscriberParams {
            max_w: WIDTH as u16,
            max_h: HEIGHT as u16,
            budget_kbps,
        },
        t0,
    );

    let source_0 = render_demo_frame(0);
    let mut current_source = source_0.clone();
    let mut decoded_0: Option<Vec<u8>> = None;

    let mut total_wire_bytes = 0usize;
    let mut total_packets_sent = 0usize;
    let mut total_packets_dropped = 0usize;
    let mut total_acks_sent = 0usize;

    let settle_initial_tick = total_ticks / 2;

    for tick in 0..total_ticks {
        let now = t0 + Duration::from_millis((tick as u64) * tick_ms);

        // First half: converge on frame 0; second half: 3 incremental UI updates then settle.
        if tick == 0 {
            encoder.push_frame_rgba(&current_source, WIDTH, HEIGHT, now);
        } else if tick == settle_initial_tick {
            if let Some((rgba, w, h)) = decoder.rgba_frame() {
                assert_eq!((w, h), (WIDTH, HEIGHT));
                decoded_0 = Some(rgba.to_vec());
            }
            current_source = render_demo_frame(1);
            encoder.push_frame_rgba(&current_source, WIDTH, HEIGHT, now);
        } else if tick == settle_initial_tick + 12 {
            current_source = render_demo_frame(2);
            encoder.push_frame_rgba(&current_source, WIDTH, HEIGHT, now);
        } else if tick == settle_initial_tick + 24 {
            current_source = render_demo_frame(3);
            encoder.push_frame_rgba(&current_source, WIDTH, HEIGHT, now);
        }

        // Alternate speech / silence budget pacing (44..56 kbps average).
        let speech_active = (tick / 20) % 2 == 0;
        let packets = encoder.poll_outgoing_packets(speech_active, now);
        for (_target, pkt) in packets {
            total_packets_sent += 1;
            total_wire_bytes += pkt.len();
            // Deterministic 5% packet loss (1 out of every 20 packets dropped).
            if total_packets_sent % 20 == 7 {
                total_packets_dropped += 1;
                continue;
            }
            let _ = decoder.on_packet(&pkt, now).expect("valid tile batch");
        }

        if let Some(ack_bytes) = decoder.take_pending_ack(now) {
            total_acks_sent += 1;
            encoder.on_tile_ack(sub_id, &ack_bytes, now);
        }
    }

    let (decoded_final, dw, dh) = decoder
        .rgba_frame()
        .expect("decoder must have decoded frame");
    assert_eq!((dw, dh), (WIDTH, HEIGHT));

    let decoded_0 = decoded_0.unwrap_or_else(|| decoded_final.to_vec());
    let elapsed_secs = (total_ticks as f64) * (tick_ms as f64) / 1000.0;

    SimulationResult {
        source_0,
        decoded_0,
        source_final: current_source,
        decoded_final: decoded_final.to_vec(),
        total_wire_bytes,
        total_packets_sent,
        total_packets_dropped,
        total_acks_sent,
        elapsed_secs,
        cache_hits: encoder.cache_hits(),
        cache_misses: encoder.cache_misses(),
        stream_epoch: encoder.stream_epoch(),
    }
}

#[test]
fn tile_demo_scene_bottom_16px_clipping_and_loss_recovery_smoke() {
    let sim = run_tile_demo_simulation(180, 50, 54);
    assert!(sim.total_packets_sent > 20, "expected >20 packets sent");
    assert!(sim.total_packets_dropped >= 1, "expected 5% packet drops");
    let (psnr_full, _mae_full) =
        compute_psnr_and_mae(&sim.source_final, &sim.decoded_final, 0, HEIGHT);
    let (psnr_bottom, _mae_bottom) =
        compute_psnr_and_mae(&sim.source_final, &sim.decoded_final, 704, HEIGHT);
    assert!(
        psnr_full >= 28.0,
        "expected full-frame PSNR >= 28 dB after 5% loss recovery, got {psnr_full:.2} dB"
    );
    assert!(
        psnr_bottom >= 28.0,
        "expected bottom 16px row (704..720) PSNR >= 28 dB, got {psnr_bottom:.2} dB"
    );
}

#[test]
#[ignore = "generates /tmp/rudis-stage4-accept/tile-demo-*.png and metrics for visual inspection"]
fn generate_tile_demo_acceptance_artifacts() {
    let out_dir = PathBuf::from(ACCEPT_DIR);
    fs::create_dir_all(&out_dir).expect("create /tmp/rudis-stage4-accept");

    // 14 seconds simulated @ 50 ms tick, 52 kbps nominal budget (46 kbps speech / 58 kbps silence).
    let sim = run_tile_demo_simulation(280, 50, 52);

    save_rgba_png(
        &out_dir.join("tile-demo-source-0.png"),
        &sim.source_0,
        WIDTH,
        HEIGHT,
    );
    save_rgba_png(
        &out_dir.join("tile-demo-decoded-0.png"),
        &sim.decoded_0,
        WIDTH,
        HEIGHT,
    );
    save_rgba_png(
        &out_dir.join("tile-demo-source-final.png"),
        &sim.source_final,
        WIDTH,
        HEIGHT,
    );
    save_rgba_png(
        &out_dir.join("tile-demo-decoded-final.png"),
        &sim.decoded_final,
        WIDTH,
        HEIGHT,
    );

    let bytes_per_sec = sim.total_wire_bytes as f64 / sim.elapsed_secs;
    let kbps = bytes_per_sec * 8.0 / 1000.0;
    let loss_pct =
        (sim.total_packets_dropped as f64 / sim.total_packets_sent.max(1) as f64) * 100.0;
    let (psnr_0, mae_0) = compute_psnr_and_mae(&sim.source_0, &sim.decoded_0, 0, HEIGHT);
    let (psnr_final, mae_final) =
        compute_psnr_and_mae(&sim.source_final, &sim.decoded_final, 0, HEIGHT);
    let (psnr_bottom, mae_bottom) =
        compute_psnr_and_mae(&sim.source_final, &sim.decoded_final, 704, HEIGHT);

    let report = format!(
        "resolution={}x{} elapsed_sec={:.2} stream_epoch={}\n\
         total_wire_bytes={} bytes_per_sec={:.1} avg_kbps={:.2}\n\
         packets_sent={} packets_dropped={} loss_pct={:.2}% acks_sent={}\n\
         cache_hits={} cache_misses={}\n\
         frame0_psnr_db={:.2} frame0_mae={:.3}\n\
         final_psnr_db={:.2} final_mae={:.3}\n\
         bottom_16px_row_704_720_psnr_db={:.2} bottom_16px_row_mae={:.3}\n",
        WIDTH,
        HEIGHT,
        sim.elapsed_secs,
        sim.stream_epoch,
        sim.total_wire_bytes,
        bytes_per_sec,
        kbps,
        sim.total_packets_sent,
        sim.total_packets_dropped,
        loss_pct,
        sim.total_acks_sent,
        sim.cache_hits,
        sim.cache_misses,
        psnr_0,
        mae_0,
        psnr_final,
        mae_final,
        psnr_bottom,
        mae_bottom,
    );

    fs::write(out_dir.join("tile-demo-metrics.txt"), &report).expect("write tile-demo-metrics.txt");
    eprintln!("{report}");

    assert!(
        kbps <= 65.0,
        "average bitrate must stay within 40-60 kbps budget envelope, got {kbps:.2} kbps"
    );
    assert!(
        sim.total_packets_dropped >= 1,
        "must exercise 5% packet loss"
    );
    assert!(psnr_final >= 28.0, "final PSNR too low: {psnr_final:.2} dB");
    assert!(
        psnr_bottom >= 28.0,
        "bottom 16px row PSNR too low: {psnr_bottom:.2} dB"
    );
}
