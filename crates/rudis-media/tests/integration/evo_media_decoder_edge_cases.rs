//! Cross-OS, mock-free edge-case tests for `rudis-media` decoders and encoders:
//! malformed/truncated/0-byte/garbage payloads across PNG, JPEG, WebP, GIF,
//! JXL, and ThumbHash must always return clean `Err` without panicking or OOM.

use rudis_media::{
    MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, MediaError, decode_image_first_frame_premul,
    decode_image_first_frame_premul_with_limits, decode_image_premul, decode_jxl_premul,
    decode_jxl_straight, decode_jxl_straight_with_limits, decode_thumbhash_premul,
    detect_image_format, encode_thumbhash, is_jxl_magic, process_avatar_image, transcode_to_webp,
    validate_gif_and_thumbhash,
};

fn assert_all_image_apis_reject(payload: &[u8], label: &str) {
    assert!(
        decode_image_premul(payload, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err(),
        "{label}: decode_image_premul unexpectedly succeeded"
    );
    assert!(
        decode_image_first_frame_premul(payload).is_err(),
        "{label}: decode_image_first_frame_premul unexpectedly succeeded"
    );
    assert!(
        decode_image_first_frame_premul_with_limits(payload, 512, 262_144).is_err(),
        "{label}: decode_image_first_frame_premul_with_limits unexpectedly succeeded"
    );
    assert!(
        transcode_to_webp(payload, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, 512).is_err(),
        "{label}: transcode_to_webp unexpectedly succeeded"
    );
    assert!(
        process_avatar_image(payload).is_err(),
        "{label}: process_avatar_image unexpectedly succeeded"
    );
    assert!(
        validate_gif_and_thumbhash(payload, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err(),
        "{label}: validate_gif_and_thumbhash unexpectedly succeeded"
    );
    assert!(
        decode_jxl_premul(payload, 512).is_err(),
        "{label}: decode_jxl_premul unexpectedly succeeded"
    );
    assert!(
        decode_jxl_straight(payload, 512).is_err(),
        "{label}: decode_jxl_straight unexpectedly succeeded"
    );
    assert!(
        decode_jxl_straight_with_limits(payload, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS).is_err(),
        "{label}: decode_jxl_straight_with_limits unexpectedly succeeded"
    );
}

#[test]
fn empty_and_garbage_buffers_return_clean_errors() {
    let zeros_512 = vec![0u8; 512];
    let ones_512 = vec![0xFFu8; 512];
    let pattern: Vec<u8> = (0u8..=255).cycle().take(512).collect();

    let cases: [(&str, &[u8]); 8] = [
        ("empty", &[]),
        ("single_zero", &[0x00]),
        ("single_ff", &[0xFF]),
        ("short_ascii", b"not-an-image"),
        (
            "random_like_16",
            b"\x13\x37\xDE\xAD\xBE\xEF\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09",
        ),
        ("zeros_512", &zeros_512),
        ("ones_512", &ones_512),
        ("pattern_512", &pattern),
    ];

    for (label, payload) in cases {
        assert_eq!(
            detect_image_format(payload),
            None,
            "{label}: unexpected format"
        );
        assert!(!is_jxl_magic(payload), "{label}: unexpected jxl magic");
        assert_all_image_apis_reject(payload, label);
    }
}

#[test]
fn truncated_and_corrupt_codec_headers_never_panic_or_oom() {
    // PNG: magic only, truncated IHDR, zero-dim IHDR, huge-dim IHDR bomb.
    let mut png_zero_ihdr = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_zero_ihdr.extend_from_slice(&13u32.to_be_bytes());
    png_zero_ihdr.extend_from_slice(b"IHDR");
    png_zero_ihdr.extend_from_slice(&[0u8; 17]);

    let mut png_bomb_ihdr = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bomb_ihdr.extend_from_slice(&13u32.to_be_bytes());
    png_bomb_ihdr.extend_from_slice(b"IHDR");
    png_bomb_ihdr.extend_from_slice(&65_535u32.to_be_bytes());
    png_bomb_ihdr.extend_from_slice(&65_535u32.to_be_bytes());
    png_bomb_ihdr.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);

    // JPEG: SOI+marker only, truncated SOF0 with huge dims.
    let jpeg_magic_only = [0xFFu8, 0xD8, 0xFF];
    let jpeg_corrupt = [
        0xFFu8, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0x03,
    ];

    // WebP: RIFF header only, truncated VP8/VP8L chunks.
    let webp_header_only = b"RIFF\x10\x00\x00\x00WEBP";
    let webp_truncated_vp8 = b"RIFF\x20\x00\x00\x00WEBPVP8 \x0A\x00\x00\x00\x9D\x01\x2A";
    let webp_truncated_vp8l = b"RIFF\x18\x00\x00\x00WEBPVP8L\x06\x00\x00\x00\x2F\xFF\xFF";

    // GIF: header only, 0x0 screen, truncated image descriptor.
    let gif_header_only = b"GIF89a";
    let gif_zero_screen = b"GIF89a\x00\x00\x00\x00\x00\x00\x00;";
    let gif_truncated_lzw = b"GIF89a\x04\x00\x04\x00\x80\x00\x00\x00\x00\x00\xFF\xFF\xFF\x2C\x00\x00\x00\x00\x04\x00\x04\x00\x00\x02\x02\x4C";

    // JXL: bare codestream magic, truncated container, garbage codestream.
    let jxl_bare_magic = [0xFFu8, 0x0A];
    let jxl_garbage = [0xFFu8, 0x0A, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x01];
    let jxl_container_magic = b"\x00\x00\x00\x0CJXL \r\n\x87\n";
    let jxl_container_corrupt =
        b"\x00\x00\x00\x0CJXL \r\n\x87\n\x00\x00\x00\x14jxlc\xFF\x0A\xDE\xAD";

    let cases: [(&str, &[u8]); 15] = [
        (
            "png_magic_only",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        ),
        ("png_zero_ihdr", &png_zero_ihdr),
        ("png_bomb_ihdr", &png_bomb_ihdr),
        ("jpeg_magic_only", &jpeg_magic_only),
        ("jpeg_corrupt", &jpeg_corrupt),
        ("webp_header_only", webp_header_only),
        ("webp_truncated_vp8", webp_truncated_vp8),
        ("webp_truncated_vp8l", webp_truncated_vp8l),
        ("gif_header_only", gif_header_only),
        ("gif_zero_screen", gif_zero_screen),
        ("gif_truncated_lzw", gif_truncated_lzw),
        ("jxl_bare_magic", &jxl_bare_magic),
        ("jxl_garbage", &jxl_garbage),
        ("jxl_container_magic", jxl_container_magic),
        ("jxl_container_corrupt", jxl_container_corrupt),
    ];

    for (label, payload) in cases {
        assert_all_image_apis_reject(payload, label);
    }
}

#[test]
fn thumbhash_decode_and_encode_reject_malformed_and_zero_dim_inputs() {
    for (label, bad_hash) in [
        ("empty", &[][..]),
        ("one_byte", &[0x01]),
        ("four_bytes", &[0x01, 0x02, 0x03, 0x04]),
    ] {
        assert!(
            decode_thumbhash_premul(bad_hash).is_err(),
            "{label}: decode_thumbhash_premul unexpectedly succeeded"
        );
    }

    // ThumbHash has no checksum, so arbitrary long byte slices may decode as valid
    // hashes or fail cleanly; either way they must never panic, and any Ok result
    // must satisfy basic dimension/buffer invariants.
    let huge_garbage = vec![0xAAu8; 4096];
    for (label, raw_hash) in [
        ("zeros_25", &[0u8; 25][..]),
        ("zeros_32", &[0u8; 32][..]),
        ("ones_32", &[0xFFu8; 32][..]),
        ("huge_garbage", &huge_garbage[..]),
    ] {
        if let Ok(img) = decode_thumbhash_premul(raw_hash) {
            assert!(
                img.w > 0 && img.h > 0 && img.rgba.len() == img.w as usize * img.h as usize * 4,
                "{label}: decoded image violated dimension/buffer invariants"
            );
        }
    }

    // Zero dimensions, overflow dimensions, and truncated buffers must never panic
    // (including when width or height exceeds MAX_THUMBHASH_DIM = 100).
    let invalid_encode_cases: [(&str, &[u8], u32, u32); 7] = [
        ("zero_both", &[], 0, 0),
        ("zero_w_100", &[], 0, 100),
        ("zero_w_200", &[], 0, 200),
        ("zero_h_100", &[], 100, 0),
        ("zero_h_200", &[], 200, 0),
        ("short_buf_16x16", &[128u8; 32], 16, 16),
        ("short_buf_200x150", &[128u8; 64], 200, 150),
    ];
    for (label, rgba, w, h) in invalid_encode_cases {
        assert_eq!(
            encode_thumbhash(rgba, w, h),
            Err(MediaError::InvalidInput),
            "{label}: expected InvalidInput"
        );
    }

    assert_eq!(
        encode_thumbhash(&[0u8; 16], u32::MAX, 2),
        Err(MediaError::InvalidInput)
    );

    // Valid >100px input exercises the box downscale path and round-trips cleanly.
    let valid_rgba = [90u8, 150, 210, 180].repeat(200 * 120);
    let hash = encode_thumbhash(&valid_rgba, 200, 120).expect("valid thumbhash encode");
    let decoded = decode_thumbhash_premul(&hash).expect("valid thumbhash decode");
    assert!(decoded.w > 0 && decoded.h > 0);
    assert_eq!(decoded.rgba.len(), (decoded.w * decoded.h * 4) as usize);
    for px in decoded.rgba.as_chunks::<4>().0 {
        assert!(
            px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
            "decoded pixel must be premultiplied: {px:?}"
        );
    }
}
