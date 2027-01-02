//! Pure RGB frame helpers for `TileEncoder`: downscaling, dirty-tile diffing with
//! LSB deadband, tile extraction, solid/edge-energy analysis, and vertical scroll detection.

use super::TILE_SIZE;

const MAX_SCROLL_TILES: i16 = 12; // ±384 px

/// Detects a vertical scroll shift `dy_tiles ∈ [-12..-1, 1..12]` (`±32..±384` px) by hashing
/// quantized central row strips (`x ∈ [w/4, 3w/4]`) with stride 2 in `y` and 4 in `x`.
///
/// Requires `>= 45%` of overlapping central rows (and `>= 45%` of textured rows, at least 8)
/// to match, and strictly more textured row matches than `dy = 0`.
pub(crate) fn detect_vertical_scroll(
    prev_rgb: &[u8],
    cur_rgb: &[u8],
    w: u32,
    h: u32,
) -> Option<i16> {
    if w < 64 || h < 96 {
        return None;
    }
    let stride = (w as usize).saturating_mul(3);
    let expected = (h as usize).saturating_mul(stride);
    if prev_rgb.len() < expected || cur_rgb.len() < expected {
        return None;
    }

    let x_start = (w / 4) as usize;
    let x_end = ((w * 3) / 4) as usize;
    if x_end <= x_start + 8 {
        return None;
    }

    let sampled_rows = (h as usize) / 2;
    let mut prev_hashes = Vec::with_capacity(sampled_rows);
    let mut cur_hashes = Vec::with_capacity(sampled_rows);
    let mut cur_textured = Vec::with_capacity(sampled_rows);

    for sy in 0..sampled_rows {
        let y = sy * 2;
        let row_off = y * stride;
        let (ph, _) = hash_row_strip(&prev_rgb[row_off..row_off + stride], x_start, x_end);
        let (ch, is_tex) = hash_row_strip(&cur_rgb[row_off..row_off + stride], x_start, x_end);
        prev_hashes.push(ph);
        cur_hashes.push(ch);
        cur_textured.push(is_tex);
    }

    // Baseline at dy = 0: if screen is mostly unchanged, do not emit a scroll.
    let mut zero_all = 0usize;
    let mut zero_tex = 0usize;
    let mut total_tex = 0usize;
    for sy in 0..sampled_rows {
        let matched = prev_hashes[sy] == cur_hashes[sy];
        if matched {
            zero_all += 1;
        }
        if cur_textured[sy] {
            total_tex += 1;
            if matched {
                zero_tex += 1;
            }
        }
    }
    if total_tex < 8 || zero_all.saturating_mul(100) >= sampled_rows.saturating_mul(85) {
        return None;
    }

    let max_tiles = MAX_SCROLL_TILES.min(((h / 2) / TILE_SIZE) as i16);
    if max_tiles < 1 {
        return None;
    }

    let mut best: Option<(i16, usize, usize)> = None;
    for abs_t in 1..=max_tiles {
        for sign in [-1i16, 1i16] {
            let dy_tiles = sign * abs_t;
            // Sample step is 2 px -> 32 px tile row == 16 sampled rows.
            let shift_samples = (abs_t as usize) * ((TILE_SIZE as usize) / 2);
            if shift_samples >= sampled_rows {
                continue;
            }
            let overlap = sampled_rows - shift_samples;
            let mut matched_all = 0usize;
            let mut matched_tex = 0usize;
            let mut overlap_tex = 0usize;

            if dy_tiles < 0 {
                // Content moved up: cur[sy] == prev[sy + shift_samples]
                for sy in 0..overlap {
                    let m = cur_hashes[sy] == prev_hashes[sy + shift_samples];
                    if m {
                        matched_all += 1;
                    }
                    if cur_textured[sy] {
                        overlap_tex += 1;
                        if m {
                            matched_tex += 1;
                        }
                    }
                }
            } else {
                // Content moved down: cur[sy + shift_samples] == prev[sy]
                for (sy, &prev_hash) in prev_hashes.iter().enumerate().take(overlap) {
                    let dst = sy + shift_samples;
                    let m = cur_hashes[dst] == prev_hash;
                    if m {
                        matched_all += 1;
                    }
                    if cur_textured[dst] {
                        overlap_tex += 1;
                        if m {
                            matched_tex += 1;
                        }
                    }
                }
            }

            if overlap_tex < 8 || matched_tex < 8 {
                continue;
            }
            // Require >= 45% match on both overall central rows and textured rows,
            // and strictly better textured matching than dy = 0.
            let ok_all = matched_all.saturating_mul(100) >= overlap.saturating_mul(45);
            let ok_tex = matched_tex.saturating_mul(100) >= overlap_tex.saturating_mul(45);
            let beats_zero = matched_tex > zero_tex.saturating_add(4);
            if ok_all && ok_tex && beats_zero {
                let better = best.is_none_or(|(_, bt, ba)| {
                    matched_tex > bt || (matched_tex == bt && matched_all > ba)
                });
                if better {
                    best = Some((dy_tiles, matched_tex, matched_all));
                }
            }
        }
    }

    best.map(|(dy_tiles, _, _)| dy_tiles)
}

fn hash_row_strip(row_rgb: &[u8], x_start: usize, x_end: usize) -> (u64, bool) {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut first_q: Option<(u8, u8, u8)> = None;
    let mut has_variation = false;

    let mut x = x_start;
    while x < x_end {
        let off = x * 3;
        if off + 2 < row_rgb.len() {
            let qr = row_rgb[off] >> 3;
            let qg = row_rgb[off + 1] >> 3;
            let qb = row_rgb[off + 2] >> 3;
            if let Some(fq) = first_q {
                if fq != (qr, qg, qb) {
                    has_variation = true;
                }
            } else {
                first_q = Some((qr, qg, qb));
            }
            let packed = u64::from(qr) | (u64::from(qg) << 5) | (u64::from(qb) << 10);
            h ^= packed;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        x += 4;
    }
    (h, has_variation)
}

pub(crate) fn scroll_source_tile_row(
    dst_ty: usize,
    rows: usize,
    frame_h: u32,
    dy_px: i16,
    shift_tiles: usize,
    valid_y_end: u32,
) -> Option<usize> {
    if dy_px < 0 {
        let dst_y_end = ((dst_ty as u32).saturating_add(1).saturating_mul(TILE_SIZE)).min(frame_h);
        let src_ty = dst_ty.saturating_add(shift_tiles);
        if dst_y_end <= valid_y_end && src_ty < rows {
            Some(src_ty)
        } else {
            None
        }
    } else if dst_ty >= shift_tiles {
        Some(dst_ty - shift_tiles)
    } else {
        None
    }
}

pub(crate) fn is_row_invalidated_by_scroll(
    ty: u32,
    frame_h: u32,
    scroll_dy_tiles: Option<i16>,
) -> bool {
    let Some(dy_tiles) = scroll_dy_tiles else {
        return false;
    };
    let dy_px = dy_tiles.saturating_mul(TILE_SIZE as i16);
    let abs_dy = u32::from(dy_px.unsigned_abs());
    let shift_tiles = abs_dy / TILE_SIZE;
    if dy_px < 0 {
        let valid_y_end = frame_h.saturating_sub(abs_dy);
        let dst_y_end = ty.saturating_add(1).saturating_mul(TILE_SIZE).min(frame_h);
        dst_y_end > valid_y_end
    } else {
        ty < shift_tiles
    }
}

/// Center weight in `[1.0, 1.8]` (highest at screen center, lowest at corners).
pub(crate) fn center_weight(tx: u32, ty: u32, cols: u32, rows: u32) -> f32 {
    let nx = ((tx as f32 + 0.5) / cols.max(1) as f32 - 0.5) * 2.0;
    let ny = ((ty as f32 + 0.5) / rows.max(1) as f32 - 0.5) * 2.0;
    let dist = (nx * nx + ny * ny).sqrt().min(std::f32::consts::SQRT_2) / std::f32::consts::SQRT_2;
    1.0 + 0.8 * (1.0 - dist)
}

/// Computes `(is_solid, edge_energy)` for a tile directly from the RGB frame.
/// `is_solid` matches `try_encode_solid_fill` (`±2` of mean); `edge_energy` is normalized
/// gradient energy (high on crisp text/UI edges, low on flat/smooth gradients).
pub(crate) fn analyze_tile_rgb(
    frame_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    tx: u32,
    ty: u32,
) -> (bool, f32) {
    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let cw = frame_w.saturating_sub(x0).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(y0).min(TILE_SIZE) as usize;
    if cw == 0 || ch == 0 {
        return (true, 0.0);
    }

    let stride = (frame_w as usize) * 3;
    let mut min_r = 255u8;
    let mut max_r = 0u8;
    let mut min_g = 255u8;
    let mut max_g = 0u8;
    let mut min_b = 255u8;
    let mut max_b = 0u8;
    let mut grad_sum = 0u32;

    for row in 0..ch {
        let row_off = (y0 as usize + row) * stride + (x0 as usize) * 3;
        let next_row_off = if row + 1 < ch {
            row_off + stride
        } else {
            row_off
        };
        for col in 0..cw {
            let off = row_off + col * 3;
            if off + 2 >= frame_rgb.len() {
                continue;
            }
            let r = frame_rgb[off];
            let g = frame_rgb[off + 1];
            let b = frame_rgb[off + 2];
            min_r = min_r.min(r);
            max_r = max_r.max(r);
            min_g = min_g.min(g);
            max_g = max_g.max(g);
            min_b = min_b.min(b);
            max_b = max_b.max(b);

            if col + 1 < cw && off + 5 < frame_rgb.len() {
                let hr = r.abs_diff(frame_rgb[off + 3]);
                let hg = g.abs_diff(frame_rgb[off + 4]);
                let hb = b.abs_diff(frame_rgb[off + 5]);
                let hdiff = u32::from(hr.max(hg).max(hb));
                if hdiff > 16 {
                    grad_sum += hdiff;
                }
            }
            if row + 1 < ch {
                let boff = next_row_off + col * 3;
                if boff + 2 < frame_rgb.len() {
                    let vr = r.abs_diff(frame_rgb[boff]);
                    let vg = g.abs_diff(frame_rgb[boff + 1]);
                    let vb = b.abs_diff(frame_rgb[boff + 2]);
                    let vdiff = u32::from(vr.max(vg).max(vb));
                    if vdiff > 16 {
                        grad_sum += vdiff;
                    }
                }
            }
        }
    }

    let is_solid = (max_r - min_r) <= 4 && (max_g - min_g) <= 4 && (max_b - min_b) <= 4;
    let pixels = (cw * ch).max(1) as f32;
    let edge_energy = (grad_sum as f32) / pixels;
    (is_solid, edge_energy)
}

pub(crate) fn downscale_rgba_to_rgb(
    src_rgba: &[u8],
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    dst_rgb: &mut Vec<u8>,
) {
    let needed = (dw as usize).saturating_mul(dh as usize).saturating_mul(3);
    dst_rgb.resize(needed, 0);

    if sw == dw && sh == dh {
        for (dst_px, src_px) in dst_rgb
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(src_rgba.as_chunks::<4>().0.iter())
        {
            dst_px[0] = src_px[0];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[2];
        }
        return;
    }

    let sw_usize = sw as usize;
    let dw_usize = dw as usize;
    for dy in 0..dh {
        let sy0 = ((u64::from(dy) * u64::from(sh)) / u64::from(dh)) as u32;
        let sy1 = (((u64::from(dy + 1) * u64::from(sh)) / u64::from(dh)) as u32)
            .max(sy0 + 1)
            .min(sh);
        for dx in 0..dw {
            let sx0 = ((u64::from(dx) * u64::from(sw)) / u64::from(dw)) as u32;
            let sx1 = (((u64::from(dx + 1) * u64::from(sw)) / u64::from(dw)) as u32)
                .max(sx0 + 1)
                .min(sw);
            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            let mut count = 0u64;
            for sy in sy0..sy1 {
                let row_off = (sy as usize) * sw_usize;
                for sx in sx0..sx1 {
                    let base = (row_off + sx as usize) * 4;
                    if base + 2 < src_rgba.len() {
                        r_sum += u64::from(src_rgba[base]);
                        g_sum += u64::from(src_rgba[base + 1]);
                        b_sum += u64::from(src_rgba[base + 2]);
                        count += 1;
                    }
                }
            }
            let out_base = ((dy as usize) * dw_usize + dx as usize) * 3;
            if count > 0 && out_base + 2 < dst_rgb.len() {
                dst_rgb[out_base] = (r_sum / count) as u8;
                dst_rgb[out_base + 1] = (g_sum / count) as u8;
                dst_rgb[out_base + 2] = (b_sum / count) as u8;
            }
        }
    }
}

pub(crate) fn tile_differs_rgb(
    cur_rgb: &[u8],
    prev_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    tx: u32,
    ty: u32,
    deadband: u8,
) -> bool {
    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let cw = frame_w.saturating_sub(x0).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(y0).min(TILE_SIZE) as usize;
    let stride = (frame_w as usize) * 3;
    let row_bytes = cw * 3;

    for row in 0..ch {
        let start = (y0 as usize + row) * stride + (x0 as usize) * 3;
        let end = start + row_bytes;
        if end <= cur_rgb.len() && end <= prev_rgb.len() {
            if deadband == 0 {
                if cur_rgb[start..end] != prev_rgb[start..end] {
                    return true;
                }
            } else {
                for (&a, &b) in cur_rgb[start..end].iter().zip(&prev_rgb[start..end]) {
                    if a.abs_diff(b) > deadband {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub(crate) fn copy_tile_rgb(
    src_rgb: &[u8],
    dst_rgb: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    tx: u32,
    ty: u32,
) {
    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let cw = frame_w.saturating_sub(x0).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(y0).min(TILE_SIZE) as usize;
    let stride = (frame_w as usize) * 3;
    let row_bytes = cw * 3;

    for row in 0..ch {
        let start = (y0 as usize + row) * stride + (x0 as usize) * 3;
        let end = start + row_bytes;
        if end <= src_rgb.len() && end <= dst_rgb.len() {
            dst_rgb[start..end].copy_from_slice(&src_rgb[start..end]);
        }
    }
}

/// Extracts a `32x32` RGB8 tile, clamping edge coordinates to the last valid frame pixel.
pub(crate) fn extract_tile_rgb_32x32(
    frame_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    x0: u32,
    y0: u32,
    out: &mut [u8],
) {
    let max_x = frame_w.saturating_sub(1);
    let max_y = frame_h.saturating_sub(1);
    let stride = (frame_w as usize) * 3;

    for dy in 0..TILE_SIZE {
        let sy = (y0 + dy).min(max_y) as usize;
        let src_row = sy * stride;
        let dst_row = (dy as usize) * (TILE_SIZE as usize) * 3;
        for dx in 0..TILE_SIZE {
            let sx = (x0 + dx).min(max_x) as usize;
            let s_off = src_row + sx * 3;
            let d_off = dst_row + (dx as usize) * 3;
            if s_off + 2 < frame_rgb.len() && d_off + 2 < out.len() {
                out[d_off] = frame_rgb[s_off];
                out[d_off + 1] = frame_rgb[s_off + 1];
                out[d_off + 2] = frame_rgb[s_off + 2];
            }
        }
    }
}

/// Extracts a `64x64` region downscaled 2x2 into a `32x32` RGB8 block.
pub(crate) fn extract_supertile_rgb_64x64_to_32x32(
    frame_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    x0: u32,
    y0: u32,
    out: &mut [u8],
) {
    let max_x = frame_w.saturating_sub(1);
    let max_y = frame_h.saturating_sub(1);
    let stride = (frame_w as usize) * 3;

    for dy in 0..TILE_SIZE {
        let sy0 = (y0 + dy * 2).min(max_y) as usize;
        let sy1 = (y0 + dy * 2 + 1).min(max_y) as usize;
        let dst_row = (dy as usize) * (TILE_SIZE as usize) * 3;
        for dx in 0..TILE_SIZE {
            let sx0 = (x0 + dx * 2).min(max_x) as usize;
            let sx1 = (x0 + dx * 2 + 1).min(max_x) as usize;
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            for (sy, sx) in [(sy0, sx0), (sy0, sx1), (sy1, sx0), (sy1, sx1)] {
                let off = sy * stride + sx * 3;
                if off + 2 < frame_rgb.len() {
                    r += u32::from(frame_rgb[off]);
                    g += u32::from(frame_rgb[off + 1]);
                    b += u32::from(frame_rgb[off + 2]);
                }
            }
            let d_off = dst_row + (dx as usize) * 3;
            if d_off + 2 < out.len() {
                out[d_off] = ((r + 2) / 4) as u8;
                out[d_off + 1] = ((g + 2) / 4) as u8;
                out[d_off + 2] = ((b + 2) / 4) as u8;
            }
        }
    }
}
