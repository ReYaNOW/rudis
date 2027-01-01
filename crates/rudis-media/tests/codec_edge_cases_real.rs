//! Cross-OS integration tests covering edge and hostile codec inputs in `rudis-media`
//! using real synthetic payloads (no mocks, no external fixture files).

use std::io::Cursor;

use image::{DynamicImage, ImageBuffer, ImageFormat as ImgFmt, Rgb, Rgba};
use image_webp::{ColorType as WebpColorType, WebPEncoder};
use rudis_media::{
    AVATAR_MAX_DIM, ImageFormat, MAX_GIF_DECODED_BYTES, MAX_GIF_FRAMES, MAX_IMAGE_DIM,
    MAX_IMAGE_PIXELS, MediaError, decode_image_first_frame_premul,
    decode_image_first_frame_premul_with_limits, decode_image_premul, decode_jxl_premul,
    decode_jxl_straight, decode_jxl_straight_with_limits, decode_thumbhash_premul,
    detect_image_format, encode_thumbhash, is_jxl_magic, process_avatar_image, transcode_to_webp,
    validate_gif_and_thumbhash,
};

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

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

/// Encodes palette indices (0..=3) as valid 2-bit-min-code-size GIF LZW by emitting a Clear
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

/// Builds a valid GIF89a with a 4-color global color table:
/// 0 = Red (240, 20, 20), 1 = Green (20, 230, 30), 2 = Blue (20, 30, 240), 3 = Black (0, 0, 0).
fn build_gif89a(screen_w: u16, screen_h: u16, frames: &[GifFrameSpec<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&screen_w.to_le_bytes());
    out.extend_from_slice(&screen_h.to_le_bytes());
    // GCT flag = 1, color resolution = 0, sort = 0, GCT size = 1 (2^(1+1) = 4 colors).
    out.extend_from_slice(&[0x81, 0x00, 0x00]);
    // 4-color Global Color Table (12 bytes).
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
    }

    out.push(0x3B); // GIF Trailer
    out
}

fn encode_png_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Vec<u8> {
    let img = ImageBuffer::<Rgba<u8>, _>::from_raw(w, h, rgba).expect("valid rgba buffer");
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .write_to(&mut out, ImgFmt::Png)
        .expect("encode png");
    out.into_inner()
}

fn encode_jpeg_rgb(w: u32, h: u32, rgb: Vec<u8>) -> Vec<u8> {
    let img = ImageBuffer::<Rgb<u8>, _>::from_raw(w, h, rgb).expect("valid rgb buffer");
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(img)
        .write_to(&mut out, ImgFmt::Jpeg)
        .expect("encode jpeg");
    out.into_inner()
}

fn encode_webp_rgb(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    WebPEncoder::new(&mut out)
        .encode(rgb, w, h, WebpColorType::Rgb8)
        .expect("encode webp");
    out
}

fn craft_jxl_header_with_size(w: u32, h: u32) -> Vec<u8> {
    let mut bits: u64 = 0;
    let mut nbits: u32 = 0;
    let mut push = |val: u64, count: u32| {
        bits |= (val & ((1u64 << count) - 1)) << nbits;
        nbits += count;
    };
    push(0, 1);
    push(1, 2);
    push((h - 1) as u64, 13);
    if w == h {
        push(1, 3);
    } else {
        push(0, 3);
        push(1, 2);
        push((w - 1) as u64, 13);
    }
    push(1, 1);
    push(1, 1);

    let mut out = vec![0xFF, 0x0A];
    let nbytes = nbits.div_ceil(8);
    for i in 0..nbytes {
        out.push(((bits >> (i * 8)) & 0xFF) as u8);
    }
    out.extend_from_slice(&[0u8; 16]);
    out
}

fn pixel_at(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let off = ((y * w + x) * 4) as usize;
    [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
}

#[test]
fn gif_delay_zero_ten_ms_and_huge_are_normalized() {
    let red = [0u8; 4];
    let green = [1u8; 4];
    let blue = [2u8; 4];
    let gif = build_gif89a(
        2,
        2,
        &[
            // delay_cs = 0 (0ms) -> normalized to 100ms
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                disposal: 1,
                transparent_index: None,
                delay_cs: 0,
                pixels: &red,
            },
            // delay_cs = 1 (10ms) -> normalized to 100ms
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                disposal: 1,
                transparent_index: None,
                delay_cs: 1,
                pixels: &green,
            },
            // delay_cs = 2 (20ms) -> preserved at minimum 20ms
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                disposal: 1,
                transparent_index: None,
                delay_cs: 2,
                pixels: &blue,
            },
            // delay_cs = 65535 (655350ms) -> clamped to 10_000ms
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                disposal: 1,
                transparent_index: None,
                delay_cs: u16::MAX,
                pixels: &red,
            },
        ],
    );

    let decoded = decode_image_premul(&gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode gif with edge delays");
    assert!(decoded.is_animated());
    assert_eq!(decoded.frames.len(), 4);
    assert_eq!(decoded.frames[0].delay_ms, 100);
    assert_eq!(decoded.frames[1].delay_ms, 100);
    assert_eq!(decoded.frames[2].delay_ms, 20);
    assert_eq!(decoded.frames[3].delay_ms, 10_000);
    for frame in &decoded.frames {
        assert!(frame.delay_ms >= 20, "frame delay must never be < 20ms");
        assert!(frame.delay_ms <= 10_000, "frame delay must be clamped");
    }
}

#[test]
fn gif_disposal_methods_and_local_transparency_composite_correctly() {
    let f0_pixels = [0u8; 16]; // 4x4 Red
    let f1_pixels = [1u8, 3, 3, 1]; // 2x2 at (0,0): Green, Transparent, Transparent, Green
    let f2_pixels = [2u8, 2, 2, 3]; // 2x2 at (2,2): Blue, Blue, Blue, Transparent
    let f3_pixels = [1u8]; // 1x1 at (1,1): Green

    let gif = build_gif89a(
        4,
        4,
        &[
            // Frame 0: disposal = 1 (None / Keep), opaque Red canvas
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 4,
                height: 4,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &f0_pixels,
            },
            // Frame 1: disposal = 2 (Background), transparent index 3
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                disposal: 2,
                transparent_index: Some(3),
                delay_cs: 10,
                pixels: &f1_pixels,
            },
            // Frame 2: disposal = 3 (Previous), transparent index 3
            GifFrameSpec {
                left: 2,
                top: 2,
                width: 2,
                height: 2,
                disposal: 3,
                transparent_index: Some(3),
                delay_cs: 10,
                pixels: &f2_pixels,
            },
            // Frame 3: disposal = 1 (None / Keep), 1x1 Green patch at (1,1)
            GifFrameSpec {
                left: 1,
                top: 1,
                width: 1,
                height: 1,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &f3_pixels,
            },
        ],
    );

    let decoded = decode_image_premul(&gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("decode multi-disposal gif");
    assert_eq!((decoded.w, decoded.h), (4, 4));
    assert!(decoded.is_animated());
    assert!(decoded.has_alpha);
    assert_eq!(decoded.frames.len(), 4);
    for frame in &decoded.frames {
        assert_eq!(frame.rgba.len(), 4 * 4 * 4);
        for px in frame.rgba.as_chunks::<4>().0 {
            assert!(
                px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                "non-premul gif pixel: {px:?}"
            );
        }
    }

    let red = [240, 20, 20, 255];
    let green = [20, 230, 30, 255];
    let blue = [20, 30, 240, 255];
    let clear = [0, 0, 0, 0];

    // Frame 0: solid Red
    assert_eq!(pixel_at(&decoded.frames[0].rgba, 4, 0, 0), red);
    assert_eq!(pixel_at(&decoded.frames[0].rgba, 4, 3, 3), red);

    // Frame 1: Green at (0,0) and (1,1); transparent (1,0) keeps underlying Red
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 4, 0, 0), green);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 4, 1, 0), red);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 4, 1, 1), green);
    assert_eq!(pixel_at(&decoded.frames[1].rgba, 4, 2, 2), red);

    // Frame 2: (0,0) cleared to transparent by Frame 1's Background disposal;
    // (2,2) is Blue; transparent (3,3) keeps underlying Red.
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 4, 0, 0), clear);
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 4, 2, 2), blue);
    assert_eq!(pixel_at(&decoded.frames[2].rgba, 4, 3, 3), red);

    // Frame 3: (2,2) restored back to Red by Frame 2's Previous disposal;
    // (1,1) is Green; (0,0) remains transparent.
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 4, 0, 0), clear);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 4, 1, 1), green);
    assert_eq!(pixel_at(&decoded.frames[3].rgba, 4, 2, 2), red);
}

#[test]
fn gif_truncated_and_garbage_headers_fail_without_panic() {
    let valid_two_frame = build_gif89a(
        4,
        4,
        &[
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 4,
                height: 4,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &[0u8; 16],
            },
            GifFrameSpec {
                left: 0,
                top: 0,
                width: 4,
                height: 4,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &[1u8; 16],
            },
        ],
    );

    // Valid header + image descriptor + truncated LZW sub-block (declares 12 bytes, only 2 follow).
    let mut truncated_lzw = b"GIF89a\x04\x00\x04\x00\x80\x00\x00".to_vec();
    truncated_lzw.extend_from_slice(&[255, 0, 0, 0, 255, 0]); // 2-color GCT
    truncated_lzw.extend_from_slice(&[0x2C, 0, 0, 0, 0, 4, 0, 4, 0, 0]); // 4x4 descriptor
    truncated_lzw.extend_from_slice(&[2, 12, 0x44, 0x01]); // LZW min=2, sub-block len=12, only 2 bytes
    assert!(decode_image_premul(&truncated_lzw, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(validate_gif_and_thumbhash(&truncated_lzw, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_first_frame_premul(&truncated_lzw).is_err());
    assert!(process_avatar_image(&truncated_lzw).is_err());

    // Valid first frame, truncated second frame in the middle of its LZW stream.
    let cut = valid_two_frame.len() - 6;
    let truncated_second = &valid_two_frame[..cut];
    assert!(decode_image_premul(truncated_second, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(validate_gif_and_thumbhash(truncated_second, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    // First-frame decoder safely returns frame 0 with is_animated = false.
    let first_only = decode_image_first_frame_premul(truncated_second)
        .expect("first frame should survive truncated second frame");
    assert!(!first_only.is_animated);
    assert_eq!((first_only.first_frame.w, first_only.first_frame.h), (4, 4));

    // Garbage / malformed GIF headers must return InvalidInput without panic.
    for bad in [
        &b"GIF88a\x04\x00\x04\x00"[..],
        &b"GIF99a\x04\x00\x04\x00"[..],
        &b"GIF89"[..],
        &b"GIF89a\x04"[..],
        &b"NOTAGIF1234567890"[..],
    ] {
        assert_eq!(
            decode_image_premul(bad, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            validate_gif_and_thumbhash(bad, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
    }
}

#[test]
fn gif_decompression_bomb_rejected_before_allocation() {
    // Logical Screen Descriptor claims 65535 x 65535 (~16 GiB per RGBA frame).
    let mut bomb_lsd = b"GIF89a".to_vec();
    bomb_lsd.extend_from_slice(&u16::MAX.to_le_bytes());
    bomb_lsd.extend_from_slice(&u16::MAX.to_le_bytes());
    bomb_lsd.extend_from_slice(&[0x80, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0x3B]);

    assert_eq!(
        decode_image_premul(&bomb_lsd, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
        Err(MediaError::TooLarge)
    );
    assert_eq!(
        decode_image_first_frame_premul(&bomb_lsd),
        Err(MediaError::TooLarge)
    );
    assert_eq!(
        validate_gif_and_thumbhash(&bomb_lsd, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
        Err(MediaError::TooLarge)
    );
    assert_eq!(process_avatar_image(&bomb_lsd), Err(MediaError::TooLarge));
    assert_eq!(
        transcode_to_webp(&bomb_lsd, 12_000, 50_000_000, 2560),
        Err(MediaError::TooLarge)
    );

    // Zero width or height in LSD must be rejected as InvalidInput.
    for (w, h) in [(0u16, u16::MAX), (u16::MAX, 0u16), (0u16, 0u16)] {
        let mut zero_lsd = b"GIF89a".to_vec();
        zero_lsd.extend_from_slice(&w.to_le_bytes());
        zero_lsd.extend_from_slice(&h.to_le_bytes());
        zero_lsd.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
        assert_eq!(
            decode_image_premul(&zero_lsd, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            validate_gif_and_thumbhash(&zero_lsd, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
    }

    // Small 4x4 LSD, but frame Image Descriptor claims 65535 x 65535.
    let mut bomb_frame_desc = b"GIF89a\x04\x00\x04\x00\x80\x00\x00".to_vec();
    bomb_frame_desc.extend_from_slice(&[255, 0, 0, 0, 0, 0]);
    bomb_frame_desc.push(0x2C);
    bomb_frame_desc.extend_from_slice(&0u16.to_le_bytes());
    bomb_frame_desc.extend_from_slice(&0u16.to_le_bytes());
    bomb_frame_desc.extend_from_slice(&u16::MAX.to_le_bytes());
    bomb_frame_desc.extend_from_slice(&u16::MAX.to_le_bytes());
    bomb_frame_desc.extend_from_slice(&[0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B]);
    assert!(decode_image_premul(&bomb_frame_desc, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(validate_gif_and_thumbhash(&bomb_frame_desc, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
}

#[test]
fn gif_frame_limit_boundary_caps_decode_and_rejects_validate() {
    let px = [0u8];
    let make_frames = |count: usize| -> Vec<GifFrameSpec<'_>> {
        (0..count)
            .map(|_| GifFrameSpec {
                left: 0,
                top: 0,
                width: 1,
                height: 1,
                disposal: 1,
                transparent_index: None,
                delay_cs: 10,
                pixels: &px,
            })
            .collect()
    };

    // Exactly MAX_GIF_FRAMES (300): both decode and validate succeed.
    let exact_specs = make_frames(MAX_GIF_FRAMES);
    let exact_gif = build_gif89a(1, 1, &exact_specs);
    let validated = validate_gif_and_thumbhash(&exact_gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("300 frames must pass validation");
    assert_eq!(validated.frame_count, MAX_GIF_FRAMES);
    let decoded_exact = decode_image_premul(&exact_gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("300 frames must decode");
    assert!(decoded_exact.is_animated());
    assert_eq!(decoded_exact.frames.len(), MAX_GIF_FRAMES);
    assert!(decoded_exact.approx_bytes() <= MAX_GIF_DECODED_BYTES);

    // Over MAX_GIF_FRAMES (301 and 350): validate rejects with TooLarge,
    // while decode caps cleanly at MAX_GIF_FRAMES without OOM.
    for over in [MAX_GIF_FRAMES + 1, MAX_GIF_FRAMES + 50] {
        let over_specs = make_frames(over);
        let over_gif = build_gif89a(1, 1, &over_specs);
        assert_eq!(
            validate_gif_and_thumbhash(&over_gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::TooLarge)
        );
        let decoded_capped = decode_image_premul(&over_gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
            .expect("decode should cap over-limit gif frames cleanly");
        assert!(decoded_capped.is_animated());
        assert_eq!(decoded_capped.frames.len(), MAX_GIF_FRAMES);
        assert!(decoded_capped.approx_bytes() <= MAX_GIF_DECODED_BYTES);
    }
}

#[test]
fn wrong_format_and_magic_byte_mismatch_never_panic() {
    let png = encode_png_rgba(4, 4, vec![200u8; 4 * 4 * 4]);
    let jpeg = encode_jpeg_rgb(4, 4, vec![120u8; 4 * 4 * 3]);
    let webp = encode_webp_rgb(4, 4, &[90u8; 4 * 4 * 3]);
    let gif = build_gif89a(
        2,
        2,
        &[GifFrameSpec {
            left: 0,
            top: 0,
            width: 2,
            height: 2,
            disposal: 1,
            transparent_index: None,
            delay_cs: 10,
            pixels: &[0u8; 4],
        }],
    );

    // Non-GIF payloads passed to GIF validator -> InvalidInput.
    for non_gif in [&png[..], &jpeg[..], &webp[..]] {
        assert_eq!(
            validate_gif_and_thumbhash(non_gif, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
    }

    // Non-JXL payloads passed to JXL decoders -> InvalidInput.
    for non_jxl in [&png[..], &jpeg[..], &webp[..], &gif[..]] {
        assert!(!is_jxl_magic(non_jxl));
        assert_eq!(decode_jxl_premul(non_jxl, 0), Err(MediaError::InvalidInput));
        assert_eq!(
            decode_jxl_straight(non_jxl, 0),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            decode_jxl_straight_with_limits(non_jxl, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
    }

    // Spoofed magic bytes paired with another codec's body.
    let mut png_magic_jpeg_body = PNG_MAGIC.to_vec();
    png_magic_jpeg_body.extend_from_slice(&jpeg);
    assert_eq!(
        detect_image_format(&png_magic_jpeg_body),
        Some(ImageFormat::Png)
    );
    assert!(decode_image_premul(&png_magic_jpeg_body, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(transcode_to_webp(&png_magic_jpeg_body, 12_000, 50_000_000, 2560).is_err());
    assert!(process_avatar_image(&png_magic_jpeg_body).is_err());

    let mut jpeg_magic_png_body = vec![0xFF, 0xD8, 0xFF, 0xE0];
    jpeg_magic_png_body.extend_from_slice(&png);
    assert_eq!(
        detect_image_format(&jpeg_magic_png_body),
        Some(ImageFormat::Jpeg)
    );
    assert!(decode_image_premul(&jpeg_magic_png_body, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());

    let mut gif_magic_png_body = b"GIF89a".to_vec();
    gif_magic_png_body.extend_from_slice(&png);
    assert_eq!(
        detect_image_format(&gif_magic_png_body),
        Some(ImageFormat::Gif)
    );
    assert!(decode_image_premul(&gif_magic_png_body, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());

    let mut webp_magic_png_body = b"RIFF\x40\x00\x00\x00WEBP".to_vec();
    webp_magic_png_body.extend_from_slice(&png);
    assert_eq!(
        detect_image_format(&webp_magic_png_body),
        Some(ImageFormat::WebP)
    );
    assert!(decode_image_premul(&webp_magic_png_body, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());

    // Empty slice and random garbage across all entry points.
    for empty_or_junk in [&[][..], &[0x00][..], &[0xFF][..], b"plain text payload"] {
        assert_eq!(detect_image_format(empty_or_junk), None);
        assert_eq!(
            decode_image_premul(empty_or_junk, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            decode_image_first_frame_premul(empty_or_junk),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            decode_image_first_frame_premul_with_limits(
                empty_or_junk,
                MAX_IMAGE_DIM,
                MAX_IMAGE_PIXELS
            ),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            transcode_to_webp(empty_or_junk, 12_000, 50_000_000, 2560),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            process_avatar_image(empty_or_junk),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            validate_gif_and_thumbhash(empty_or_junk, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
            Err(MediaError::InvalidInput)
        );
    }
}

#[test]
fn truncated_and_corrupt_png_jpeg_webp_jxl_return_err_without_panic() {
    let png = encode_png_rgba(16, 16, vec![180u8; 16 * 16 * 4]);
    let jpeg = encode_jpeg_rgb(16, 16, vec![140u8; 16 * 16 * 3]);
    let webp = encode_webp_rgb(16, 16, &[110u8; 16 * 16 * 3]);

    // PNG: magic-only, truncated IHDR, truncated IDAT, and corrupted chunk CRC.
    assert!(decode_image_premul(&png[..8], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_premul(&png[..20], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_premul(&png[..png.len() / 2], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    let mut bad_crc_png = png.clone();
    let crc_idx = 8 + 4 + 4 + 13; // First byte of IHDR CRC
    bad_crc_png[crc_idx] ^= 0xFF;
    assert!(decode_image_premul(&bad_crc_png, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(transcode_to_webp(&bad_crc_png, 12_000, 50_000_000, 2560).is_err());

    // JPEG: magic-only, truncated header, truncated mid-scan.
    assert!(decode_image_premul(&jpeg[..3], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_premul(&jpeg[..16], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_premul(&jpeg[..jpeg.len() / 2], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(transcode_to_webp(&jpeg[..jpeg.len() / 2], 12_000, 50_000_000, 2560).is_err());

    // WebP: RIFF+WEBP header only, truncated VP8/VP8L body, and corrupted payload.
    assert!(decode_image_premul(&webp[..12], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(decode_image_premul(&webp[..webp.len() / 2], MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    let mut corrupt_webp = webp.clone();
    for byte in &mut corrupt_webp[16..] {
        *byte ^= 0xA5;
    }
    assert!(decode_image_premul(&corrupt_webp, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
    assert!(transcode_to_webp(&corrupt_webp, 12_000, 50_000_000, 2560).is_err());

    // JXL: bare codestream magic, container magic only, truncated valid header, and bomb header.
    let jxl_valid_hdr_truncated = craft_jxl_header_with_size(64, 64);
    let jxl_bomb_hdr = craft_jxl_header_with_size(5000, 5000);
    for bad_jxl in [
        &[0xFFu8, 0x0A][..],
        &b"\x00\x00\x00\x0CJXL \r\n\x87\n"[..],
        &jxl_valid_hdr_truncated[..],
    ] {
        assert!(decode_image_premul(bad_jxl, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err());
        assert!(decode_jxl_premul(bad_jxl, 480).is_err());
    }
    assert_eq!(
        decode_image_premul(&jxl_bomb_hdr, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS),
        Err(MediaError::TooLarge)
    );
    assert_eq!(
        decode_jxl_premul(&jxl_bomb_hdr, 480),
        Err(MediaError::TooLarge)
    );
}

#[test]
fn thumbhash_and_preview_pipeline_handles_1x1_and_extreme_aspect_ratios() {
    // 1x1 PNG -> transcode_to_webp, thumbhash roundtrip, avatar.
    let png_1x1 = encode_png_rgba(1, 1, vec![220, 80, 40, 255]);
    let proc_1x1 =
        transcode_to_webp(&png_1x1, 12_000, 50_000_000, 1600).expect("transcode 1x1 png");
    assert_eq!((proc_1x1.width, proc_1x1.height), (1, 1));
    assert_eq!(
        detect_image_format(&proc_1x1.webp_bytes),
        Some(ImageFormat::WebP)
    );
    let th_1x1 = decode_thumbhash_premul(&proc_1x1.thumbhash).expect("decode 1x1 thumbhash");
    assert!(th_1x1.w > 0 && th_1x1.h > 0);
    assert_eq!(th_1x1.rgba.len(), (th_1x1.w * th_1x1.h * 4) as usize);

    let avatar_1x1 = process_avatar_image(&png_1x1).expect("avatar 1x1");
    assert_eq!((avatar_1x1.width, avatar_1x1.height), (1, 1));

    // 4000x20 wide PNG -> target_max_dim 1600 preserves aspect ratio (1600x8).
    let mut wide_opaque = vec![60u8; 4000 * 20 * 4];
    for px in wide_opaque.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let wide_png = encode_png_rgba(4000, 20, wide_opaque);
    let proc_wide =
        transcode_to_webp(&wide_png, 12_000, 50_000_000, 1600).expect("transcode 4000x20 png");
    assert_eq!((proc_wide.width, proc_wide.height), (1600, 8));
    let th_wide = decode_thumbhash_premul(&proc_wide.thumbhash).expect("decode wide thumbhash");
    assert!(
        th_wide.w > th_wide.h,
        "wide thumbhash must preserve landscape orientation: {}x{}",
        th_wide.w,
        th_wide.h
    );
    assert_eq!(th_wide.rgba.len(), (th_wide.w * th_wide.h * 4) as usize);
    let avatar_wide = process_avatar_image(&wide_png).expect("avatar 4000x20");
    assert_eq!((avatar_wide.width, avatar_wide.height), (20, 20));
    assert!(avatar_wide.width <= AVATAR_MAX_DIM && avatar_wide.height <= AVATAR_MAX_DIM);

    // 20x4000 tall PNG -> target_max_dim 1600 preserves aspect ratio (8x1600).
    let mut tall_opaque = vec![90u8; 20 * 4000 * 4];
    for px in tall_opaque.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let tall_png = encode_png_rgba(20, 4000, tall_opaque);
    let proc_tall =
        transcode_to_webp(&tall_png, 12_000, 50_000_000, 1600).expect("transcode 20x4000 png");
    assert_eq!((proc_tall.width, proc_tall.height), (8, 1600));
    let th_tall = decode_thumbhash_premul(&proc_tall.thumbhash).expect("decode tall thumbhash");
    assert!(
        th_tall.h > th_tall.w,
        "tall thumbhash must preserve portrait orientation: {}x{}",
        th_tall.w,
        th_tall.h
    );
    assert_eq!(th_tall.rgba.len(), (th_tall.w * th_tall.h * 4) as usize);

    // 1x1 and 4000x20 GIF -> validate_gif_and_thumbhash + decode_thumbhash_premul.
    let gif_1x1 = build_gif89a(
        1,
        1,
        &[GifFrameSpec {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            disposal: 1,
            transparent_index: None,
            delay_cs: 10,
            pixels: &[0],
        }],
    );
    let val_1x1 = validate_gif_and_thumbhash(&gif_1x1, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("validate 1x1 gif");
    assert_eq!(
        (val_1x1.width, val_1x1.height, val_1x1.frame_count),
        (1, 1, 1)
    );
    assert!(decode_thumbhash_premul(&val_1x1.thumbhash).is_ok());

    let wide_gif_pixels = vec![1u8; 4000 * 20];
    let gif_wide = build_gif89a(
        4000,
        20,
        &[GifFrameSpec {
            left: 0,
            top: 0,
            width: 4000,
            height: 20,
            disposal: 1,
            transparent_index: None,
            delay_cs: 10,
            pixels: &wide_gif_pixels,
        }],
    );
    let val_wide = validate_gif_and_thumbhash(&gif_wide, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS)
        .expect("validate 4000x20 gif");
    assert_eq!(
        (val_wide.width, val_wide.height, val_wide.frame_count),
        (4000, 20, 1)
    );
    let gif_th_wide =
        decode_thumbhash_premul(&val_wide.thumbhash).expect("decode wide gif thumbhash");
    assert!(gif_th_wide.w > gif_th_wide.h);

    // Direct thumbhash API edge cases: zero dims, wrong buffer size, invalid hash bytes.
    assert_eq!(encode_thumbhash(&[], 0, 1), Err(MediaError::InvalidInput));
    assert_eq!(encode_thumbhash(&[], 1, 0), Err(MediaError::InvalidInput));
    assert_eq!(
        encode_thumbhash(&[255u8; 3], 1, 1),
        Err(MediaError::InvalidInput)
    );
    assert_eq!(
        decode_thumbhash_premul(&[0, 0, 0, 0, 0]),
        Err(MediaError::InvalidInput)
    );
}
