//! Cross-OS integration tests for GIF subrect/disposal compositing, truncated GIF handling,
//! PNG `eXIf` / WebP `EXIF` orientation transforms, and extreme aspect ratios in `rudis-media`
//! using real synthetic payloads (no mocks, no external fixture files).

use std::io::Cursor;

use image::{DynamicImage, ImageBuffer, ImageFormat as ImgFmt, Rgba};
use image_webp::{ColorType as WebpColorType, WebPEncoder};
use rudis_media::{
    MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, MediaError, decode_image_first_frame_premul,
    decode_image_first_frame_premul_with_limits, decode_image_premul, decode_thumbhash_premul,
    transcode_to_webp, validate_gif_and_thumbhash,
};

struct GifFrameSpec<'a> {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    disposal: u8,
    transparent_index: Option<u8>,
    delay_cs: u16,
    pixels: &'a [u8],
}

/// Encodes palette indices (`0..=3`) as valid 2-bit-min-code-size GIF LZW by emitting a Clear
/// code before every literal so code width stays at 3 bits for arbitrary pixel sequences.
fn encode_gif_lzw_2bit_literals(indices: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(indices.len());
    let mut bit_buf: u32 = 0;
    let mut bit_count: u32 = 0;
    let mut push3 = |code: u16| {
        bit_buf |= u32::from(code) << bit_count;
        bit_count += 3;
        while bit_count >= 8 {
            out.push((bit_buf & 0xFF) as u8);
            bit_buf >>= 8;
            bit_count -= 8;
        }
    };
    for &idx in indices {
        assert!(idx < 4, "2-bit palette index must be < 4");
        push3(4); // Clear
        push3(u16::from(idx));
    }
    push3(5); // EOI
    if bit_count > 0 {
        out.push((bit_buf & 0xFF) as u8);
    }
    out
}

/// Builds a valid GIF89a with a 4-color Global Color Table:
/// 0 = Red (240, 20, 20), 1 = Green (20, 230, 30), 2 = Blue (20, 30, 240), 3 = Transparent/Black.
/// Returns `(gif_bytes, frame_end_offsets)` where each offset is the byte index right after the
/// corresponding frame's sub-block terminator (`0x00`).
fn build_gif89a_with_offsets(
    screen_w: u16,
    screen_h: u16,
    frames: &[GifFrameSpec<'_>],
) -> (Vec<u8>, Vec<usize>) {
    let mut out = Vec::new();
    let mut frame_ends = Vec::with_capacity(frames.len());
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&screen_w.to_le_bytes());
    out.extend_from_slice(&screen_h.to_le_bytes());
    // GCT flag = 1, color resolution = 0, sort = 0, GCT size = 1 (2^(1+1) = 4 colors).
    out.extend_from_slice(&[0x81, 0x00, 0x00]);
    out.extend_from_slice(&[
        240, 20, 20, // 0: Red
        20, 230, 30, // 1: Green
        20, 30, 240, // 2: Blue
        0, 0, 0, // 3: Transparent dummy / Black
    ]);

    for frame in frames {
        assert_eq!(
            frame.pixels.len(),
            usize::from(frame.width) * usize::from(frame.height),
            "frame pixel count mismatch"
        );
        let (trans_flag, trans_idx) = match frame.transparent_index {
            Some(idx) => (0x01u8, idx),
            None => (0x00u8, 0u8),
        };
        let packed = ((frame.disposal & 0x07) << 2) | trans_flag;
        // Graphic Control Extension
        out.extend_from_slice(&[0x21, 0xF9, 0x04, packed]);
        out.extend_from_slice(&frame.delay_cs.to_le_bytes());
        out.extend_from_slice(&[trans_idx, 0x00]);

        // Image Descriptor
        out.push(0x2C);
        out.extend_from_slice(&frame.left.to_le_bytes());
        out.extend_from_slice(&frame.top.to_le_bytes());
        out.extend_from_slice(&frame.width.to_le_bytes());
        out.extend_from_slice(&frame.height.to_le_bytes());
        out.push(0x00); // No local color table, not interlaced

        // Table-Based Image Data (LZW min code size = 2)
        let lzw = encode_gif_lzw_2bit_literals(frame.pixels);
        out.push(2);
        for chunk in lzw.chunks(255) {
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
        out.push(0x00); // Sub-block terminator
        frame_ends.push(out.len());
    }

    out.push(0x3B); // GIF Trailer
    (out, frame_ends)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(chunk_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32(&out[4..]);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// Builds a raw big-endian TIFF EXIF block containing a single Orientation tag (`0x0112`).
fn build_exif_tiff_orientation(orientation: u16) -> Vec<u8> {
    let mut tiff = Vec::with_capacity(26);
    tiff.extend_from_slice(b"MM"); // Big-endian TIFF byte order
    tiff.extend_from_slice(&42u16.to_be_bytes()); // TIFF magic
    tiff.extend_from_slice(&8u32.to_be_bytes()); // IFD0 offset
    tiff.extend_from_slice(&1u16.to_be_bytes()); // 1 IFD entry
    tiff.extend_from_slice(&0x0112u16.to_be_bytes()); // Orientation tag
    tiff.extend_from_slice(&3u16.to_be_bytes()); // SHORT
    tiff.extend_from_slice(&1u32.to_be_bytes()); // count = 1
    tiff.extend_from_slice(&orientation.to_be_bytes());
    tiff.extend_from_slice(&0u16.to_be_bytes()); // padding
    tiff.extend_from_slice(&0u32.to_be_bytes()); // next IFD = 0
    tiff
}

fn encode_png_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Vec<u8> {
    let img = ImageBuffer::<Rgba<u8>, _>::from_raw(w, h, rgba).expect("valid rgba buffer");
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .write_to(&mut out, ImgFmt::Png)
        .expect("encode png");
    out.into_inner()
}

/// Injects an `eXIf` chunk immediately after `IHDR` (before `IDAT`) in a standard PNG.
fn inject_png_exif_orientation(png: &[u8], orientation: u16) -> Vec<u8> {
    // 8-byte PNG signature + 25-byte IHDR chunk (4 len + 4 type + 13 payload + 4 CRC).
    const AFTER_IHDR: usize = 33;
    assert!(png.len() > AFTER_IHDR);
    assert_eq!(&png[12..16], b"IHDR");

    let exif_chunk = png_chunk(b"eXIf", &build_exif_tiff_orientation(orientation));
    let mut out = Vec::with_capacity(png.len() + exif_chunk.len());
    out.extend_from_slice(&png[..AFTER_IHDR]);
    out.extend_from_slice(&exif_chunk);
    out.extend_from_slice(&png[AFTER_IHDR..]);
    out
}

fn encode_webp_rgba_with_exif(w: u32, h: u32, rgba: &[u8], orientation: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = WebPEncoder::new(&mut out);
    encoder.set_exif_metadata(build_exif_tiff_orientation(orientation));
    encoder
        .encode(rgba, w, h, WebpColorType::Rgba8)
        .expect("encode lossless webp with exif");
    out
}

fn encode_webp_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    WebPEncoder::new(&mut out)
        .encode(rgba, w, h, WebpColorType::Rgba8)
        .expect("encode lossless webp");
    out
}

/// Builds a `6x2` opaque RGBA image with distinct corner markers:
/// `(0, 0)` = Red, `(5, 1)` = Blue, all other pixels = Neutral Gray.
fn make_6x2_corner_marked_rgba() -> Vec<u8> {
    let (w, h) = (6usize, 2usize);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let px = match (x, y) {
                (0, 0) => [240, 20, 20, 255],
                (5, 1) => [20, 30, 240, 255],
                _ => [120, 120, 120, 255],
            };
            rgba.extend_from_slice(&px);
        }
    }
    rgba
}

fn pixel_at(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let off = ((y * w + x) * 4) as usize;
    [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
}

#[test]
fn gif_subrect_disposal_keep_background_and_previous_pixel_exact() {
    let f0_full_red = [0u8; 64]; // 8x8 Red

    // 4x4 subrect at (2, 2): Green everywhere except top-right (3, 0) -> canvas (5, 2) is Transparent.
    let mut f1_subrect = [1u8; 16];
    f1_subrect[3] = 3;

    // 4x4 subrect at (2, 2): Blue everywhere except bottom-right (3, 3) -> canvas (5, 5) is Transparent.
    let mut f2_subrect = [2u8; 16];
    f2_subrect[15] = 3;

    // 4x4 subrect at (2, 2): all Transparent except (1, 1) -> canvas (3, 3) is Green.
    let mut f3_subrect = [3u8; 16];
    f3_subrect[5] = 1;

    let (gif, _) = build_gif89a_with_offsets(
        8,
        8,
        &[
            // Frame 0: disposal = 1 (Keep), full 8x8 Red canvas
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 8,
                height: 8,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &f0_full_red,
            },
            // Frame 1: disposal = 2 (Background), 4x4 subrect at (2, 2)
            GifFrameSpec {
                left: 2,
                top: 2,
                width: 4,
                height: 4,
                disposal: 2,
                transparent_index: Some(3),
                delay_cs: 10,
                pixels: &f1_subrect,
            },
            // Frame 2: disposal = 3 (Previous), 4x4 subrect at (2, 2)
            GifFrameSpec {
                left: 2,
                top: 2,
                width: 4,
                height: 4,
                disposal: 3,
                transparent_index: Some(3),
                delay_cs: 10,
                pixels: &f2_subrect,
            },
            // Frame 3: disposal = 1 (Keep), observes Previous disposal of Frame 2
            GifFrameSpec {
                left: 2,
                top: 2,
                width: 4,
                height: 4,
                disposal: 1,
                transparent_index: Some(3),
                delay_cs: 10,
                pixels: &f3_subrect,
            },
        ],
    );

    let decoded = decode_image_premul(&gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode 8x8 subrect multi-disposal gif");
    assert_eq!((decoded.w, decoded.h), (8, 8));
    assert!(decoded.is_animated());
    assert!(decoded.has_alpha);
    assert_eq!(decoded.frames.len(), 4);

    let red = [240, 20, 20, 255];
    let green = [20, 230, 30, 255];
    let blue = [20, 30, 240, 255];
    let clear = [0, 0, 0, 0];

    for frame in &decoded.frames {
        assert_eq!(frame.rgba.len(), 8 * 8 * 4);
        for px in frame.rgba.as_chunks::<4>().0 {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }
    }

    // Frame 0: solid Red across the full 8x8 canvas.
    assert_eq!(pixel_at(&decoded.frames[0].rgba, 8, 0, 0), red);
    assert_eq!(pixel_at(&decoded.frames[0].rgba, 8, 2, 2), red);
    assert_eq!(pixel_at(&decoded.frames[0].rgba, 8, 7, 7), red);

    // Frame 1: Keep from Frame 0 preserves Red outside subrect and under transparent (5, 2);
    // opaque Green covers the rest of [2..6, 2..6].
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 0, 0), red);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 1, 1), red);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 6, 6), red);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 2, 2), green);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 4, 4), green);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 8, 5, 2), red);

    // Frame 2: Frame 1's Background disposal cleared [2..6, 2..6] to transparent, while outside
    // remained Red. Transparent (5, 5) now reveals clear [0, 0, 0, 0]; (2, 2) is Blue.
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 8, 0, 0), red);
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 8, 7, 7), red);
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 8, 2, 2), blue);
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 8, 5, 5), clear);

    // Frame 3: Frame 2's Previous disposal discarded Frame 2's Blue, restoring the cleared
    // subrect state from after Frame 1. Only (3, 3) is Green; (2, 2) and (5, 5) are clear;
    // outside subrect remains Red.
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 8, 0, 0), red);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 8, 6, 6), red);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 8, 2, 2), clear);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 8, 3, 3), green);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 8, 5, 5), clear);
}

#[test]
fn gif_truncated_after_first_frame_is_safe_and_predictable() {
    let (full_gif, frame_ends) = build_gif89a_with_offsets(
        8,
        8,
        &[
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 8,
                height: 8,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &[0u8; 64],
            },
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 8,
                height: 8,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &[1u8; 64],
            },
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 8,
                height: 8,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &[2u8; 64],
            },
        ],
    );

    let cut_right_after_f0 = &full_gif[..frame_ends[0]];
    let cut_mid_f1 = &full_gif[..(frame_ends[0] + (frame_ends[1] - frame_ends[0]) / 2)];
    let red = [240, 20, 20, 255];

    for truncated in [cut_right_after_f0, cut_mid_f1] {
        assert_eq!(
            decode_image_premul(truncated, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::DecodeFailed)
        );
        assert_eq!(
            validate_gif_and_thumbhash(truncated, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::DecodeFailed)
        );

        let first = decode_image_first_frame_premul(truncated)
            .expect("first-frame decoder must recover frame 0 from truncated animated gif");
        assert!(!first.is_animated);
        assert_eq!((first.first_frame.w, first.first_frame.h), (8, 8));
        assert!(first.first_frame.frames.is_empty());
        assert_eq!(pixel_at(&first.first_frame.rgba, 8, 0, 0), red);
        assert_eq!(pixel_at(&first.first_frame.rgba, 8, 7, 7), red);

        let first_limited =
            decode_image_first_frame_premul_with_limits(truncated, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
                .expect("limited first-frame decoder must match");
        assert_eq!(first_limited, first);
    }
}

#[test]
fn png_exif_orientation_6_and_8_rotate_dimensions_and_corner_pixels() {
    let base_png = encode_png_rgba(6, 2, make_6x2_corner_marked_rgba());
    let red = [240, 20, 20, 255];
    let blue = [20, 30, 240, 255];
    let gray = [120, 120, 120, 255];

    // Orientation 6 (Rotate 90 CW): 6x2 -> 2x6; (0,0) -> (1,0), (5,1) -> (0,5).
    let png_rot6 = inject_png_exif_orientation(&base_png, 6);
    let dec6 = decode_image_premul(&png_rot6, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode png with eXIf orientation 6");
    assert_eq!((dec6.w, dec6.h), (2, 6));
    assert_eq!(pixel_at(&dec6.rgba, 2, 1, 0), red);
    assert_eq!(pixel_at(&dec6.rgba, 2, 0, 5), blue);
    assert_eq!(pixel_at(&dec6.rgba, 2, 0, 0), gray);
    assert_eq!(pixel_at(&dec6.rgba, 2, 1, 5), gray);

    // Orientation 8 (Rotate 270 CW / 90 CCW): 6x2 -> 2x6; (0,0) -> (0,5), (5,1) -> (1,0).
    let png_rot8 = inject_png_exif_orientation(&base_png, 8);
    let dec8 = decode_image_premul(&png_rot8, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode png with eXIf orientation 8");
    assert_eq!((dec8.w, dec8.h), (2, 6));
    assert_eq!(pixel_at(&dec8.rgba, 2, 0, 5), red);
    assert_eq!(pixel_at(&dec8.rgba, 2, 1, 0), blue);
    assert_eq!(pixel_at(&dec8.rgba, 2, 0, 0), gray);
    assert_eq!(pixel_at(&dec8.rgba, 2, 1, 5), gray);
}

#[test]
fn webp_exif_orientation_6_and_8_rotate_dimensions_and_corner_pixels() {
    let rgba = make_6x2_corner_marked_rgba();
    let red = [240, 20, 20, 255];
    let blue = [20, 30, 240, 255];
    let gray = [120, 120, 120, 255];

    // Orientation 6 (Rotate 90 CW): 6x2 -> 2x6; (0,0) -> (1,0), (5,1) -> (0,5).
    let webp_rot6 = encode_webp_rgba_with_exif(6, 2, &rgba, 6);
    assert!(webp_rot6.windows(4).any(|w| w == b"VP8X"));
    assert!(webp_rot6.windows(4).any(|w| w == b"VP8L"));
    assert!(webp_rot6.windows(4).any(|w| w == b"EXIF"));
    let dec6 = decode_image_premul(&webp_rot6, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode webp with EXIF orientation 6");
    assert_eq!((dec6.w, dec6.h), (2, 6));
    assert_eq!(pixel_at(&dec6.rgba, 2, 1, 0), red);
    assert_eq!(pixel_at(&dec6.rgba, 2, 0, 5), blue);
    assert_eq!(pixel_at(&dec6.rgba, 2, 0, 0), gray);
    assert_eq!(pixel_at(&dec6.rgba, 2, 1, 5), gray);

    // Orientation 8 (Rotate 270 CW / 90 CCW): 6x2 -> 2x6; (0,0) -> (0,5), (5,1) -> (1,0).
    let webp_rot8 = encode_webp_rgba_with_exif(6, 2, &rgba, 8);
    assert!(webp_rot8.windows(4).any(|w| w == b"VP8X"));
    assert!(webp_rot8.windows(4).any(|w| w == b"VP8L"));
    assert!(webp_rot8.windows(4).any(|w| w == b"EXIF"));
    let dec8 = decode_image_premul(&webp_rot8, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode webp with EXIF orientation 8");
    assert_eq!((dec8.w, dec8.h), (2, 6));
    assert_eq!(pixel_at(&dec8.rgba, 2, 0, 5), red);
    assert_eq!(pixel_at(&dec8.rgba, 2, 1, 0), blue);
    assert_eq!(pixel_at(&dec8.rgba, 2, 0, 0), gray);
    assert_eq!(pixel_at(&dec8.rgba, 2, 1, 5), gray);
}

#[test]
fn extreme_aspect_ratios_1x4000_4000x1_and_zero_delay_gif() {
    let mut strip_rgba = Vec::with_capacity(4000 * 4);
    for _ in 0..4000 {
        strip_rgba.extend_from_slice(&[80, 140, 210, 255]);
    }

    // 1x4000 and 4000x1 PNG decode and transcode without panic, OOM, or divide-by-zero.
    for (w, h, exp_tw, exp_th) in [(1u32, 4000u32, 1u32, 1600u32), (4000, 1, 1600, 1)] {
        let png = encode_png_rgba(w, h, strip_rgba.clone());
        let dec_png = decode_image_premul(&png, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
            .expect("decode extreme aspect png");
        assert_eq!((dec_png.w, dec_png.h), (w, h));
        assert_eq!(dec_png.rgba.len(), (w * h * 4) as usize);

        let transcoded = transcode_to_webp(&png, 12_000, 50_000_000, 1600)
            .expect("transcode extreme aspect png");
        assert_eq!((transcoded.width, transcoded.height), (exp_tw, exp_th));
        assert!(!transcoded.thumbhash.is_empty());
        let th = decode_thumbhash_premul(&transcoded.thumbhash)
            .expect("decode extreme aspect thumbhash");
        assert!(th.w > 0 && th.h > 0);

        // Lossless WebP at 1x4000 and 4000x1.
        let webp = encode_webp_rgba(w, h, &strip_rgba);
        let dec_webp = decode_image_premul(&webp, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
            .expect("decode extreme aspect webp");
        assert_eq!((dec_webp.w, dec_webp.h), (w, h));
        assert_eq!(dec_webp.rgba.len(), (w * h * 4) as usize);
    }

    // 1x4000 and 4000x1 animated GIFs with delay = 0 normalize to 100ms without panic/div0.
    let f0_strip = vec![0u8; 4000];
    let f1_strip = vec![1u8; 4000];
    for (w, h) in [(1u16, 4000u16), (4000u16, 1u16)] {
        let (gif, _) = build_gif89a_with_offsets(
            w,
            h,
            &[
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: w,
                    height: h,
                    disposal: 1,
                    transparent_index: None,
                    delay_cs: 0,
                    pixels: &f0_strip,
                },
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: w,
                    height: h,
                    disposal: 1,
                    transparent_index: None,
                    delay_cs: 0,
                    pixels: &f1_strip,
                },
            ],
        );

        let dec = decode_image_premul(&gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
            .expect("decode extreme aspect zero-delay gif");
        assert_eq!((dec.w, dec.h), (u32::from(w), u32::from(h)));
        assert!(dec.is_animated());
        assert_eq!(dec.frames.len(), 2);
        assert_eq!(dec.frames[0].delay_ms, 100);
        assert_eq!(dec.frames[1].delay_ms, 100);

        let validated = validate_gif_and_thumbhash(&gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
            .expect("validate extreme aspect zero-delay gif");
        assert_eq!(
            (validated.width, validated.height),
            (u32::from(w), u32::from(h))
        );
        assert_eq!(validated.frame_count, 2);
        assert!(!validated.thumbhash.is_empty());
    }
}
