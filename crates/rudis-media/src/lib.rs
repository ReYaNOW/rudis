//! Pure-Rust media codecs: ThumbHash, progressive JXL, and PNG/JPEG/WebP.

#[cfg(feature = "jxl")]
mod jxl;
#[cfg(feature = "raster")]
mod raster;
#[cfg(feature = "thumbhash")]
mod thumbhash;
#[cfg(feature = "tile-codec")]
pub mod tile_codec;

use std::fmt;

pub const MAX_IMAGE_DIM: u32 = 4096;
pub const MAX_IMAGE_PIXELS: u64 = 16_777_216;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRgba {
    pub w: u32,
    pub h: u32,
    pub has_alpha: bool,
    pub rgba: Vec<u8>,
    pub frames: Vec<DecodedFrame>,
}

impl DecodedRgba {
    /// Returns `true` when the decoded image contains multiple animation frames.
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// Approximate total pixel-buffer memory in bytes across `rgba` and all animation frames.
    pub fn approx_bytes(&self) -> usize {
        self.frames
            .iter()
            .fold(self.rgba.len(), |acc, f| acc.saturating_add(f.rgba.len()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaError {
    InvalidInput,
    TooLarge,
    DecodeFailed,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput => f.write_str("invalid media input"),
            Self::TooLarge => f.write_str("image dimensions exceed limit"),
            Self::DecodeFailed => f.write_str("media decode failed"),
        }
    }
}

impl std::error::Error for MediaError {}

#[cfg(feature = "toc")]
pub use jxl::find_preview_prefix;
#[cfg(feature = "jxl")]
pub use jxl::{
    decode_jxl_premul, decode_jxl_straight, decode_jxl_straight_with_limits, is_jxl_magic,
};
#[cfg(feature = "raster")]
pub use raster::{
    AVATAR_MAX_DIM, DecodedFirstFrame, ImageFormat, MAX_GIF_DECODED_BYTES, MAX_GIF_FRAMES,
    ProcessedAvatar, ProcessedImage, ValidatedGif, decode_image_first_frame_premul,
    decode_image_first_frame_premul_scaled, decode_image_first_frame_premul_with_limits,
    decode_image_premul, decode_image_premul_scaled, detect_image_format, process_avatar_image,
    transcode_to_webp, validate_gif_and_thumbhash,
};
#[cfg(feature = "thumbhash")]
pub use thumbhash::{decode_thumbhash_premul, encode_thumbhash};

#[cfg(any(feature = "jxl", feature = "raster", feature = "thumbhash"))]
pub(crate) fn straight_to_premul_in_place(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u16;
        p[0] = ((p[0] as u16 * a + 127) / 255) as u8;
        p[1] = ((p[1] as u16 * a + 127) / 255) as u8;
        p[2] = ((p[2] as u16 * a + 127) / 255) as u8;
    }
}

#[cfg(any(feature = "jxl", feature = "raster", feature = "thumbhash"))]
pub(crate) fn downscale_rgba_box(src: &[u8], sw: u32, sh: u32, max_px: u32) -> (u32, u32, Vec<u8>) {
    if sw == 0 || sh == 0 {
        return (0, 0, Vec::new());
    }
    let Some(expected_bytes) = (sw as usize)
        .checked_mul(sh as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return (0, 0, Vec::new());
    };
    if src.len() < expected_bytes {
        return (0, 0, Vec::new());
    }
    if max_px == 0 || (sw <= max_px && sh <= max_px) {
        return (sw, sh, src[..expected_bytes].to_vec());
    }
    let (dw, dh) = if sw >= sh {
        let dh = ((sh as u64 * max_px as u64 + sw as u64 / 2) / sw as u64).max(1) as u32;
        (max_px, dh)
    } else {
        let dw = ((sw as u64 * max_px as u64 + sh as u64 / 2) / sh as u64).max(1) as u32;
        (dw, max_px)
    };
    if dw == 0 || dh == 0 {
        return (0, 0, Vec::new());
    }
    let Some(dst_bytes) = (dw as usize)
        .checked_mul(dh as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return (0, 0, Vec::new());
    };

    let mut dst = vec![0u8; dst_bytes];
    for dy in 0..dh {
        let y0 = (dy as u64 * sh as u64 / dh as u64) as u32;
        let y1 = (((dy + 1) as u64 * sh as u64).div_ceil(dh as u64))
            .min(sh as u64)
            .max(y0 as u64 + 1) as u32;
        for dx in 0..dw {
            let x0 = (dx as u64 * sw as u64 / dw as u64) as u32;
            let x1 = (((dx + 1) as u64 * sw as u64).div_ceil(dw as u64))
                .min(sw as u64)
                .max(x0 as u64 + 1) as u32;

            let mut acc = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = (sy as usize) * (sw as usize) * 4;
                for sx in x0..x1 {
                    let off = row + (sx as usize) * 4;
                    if let Some(px) = src.get(off..off + 4) {
                        acc[0] += px[0] as u64;
                        acc[1] += px[1] as u64;
                        acc[2] += px[2] as u64;
                        acc[3] += px[3] as u64;
                        count += 1;
                    }
                }
            }

            if count > 0 {
                let out = ((dy as usize) * (dw as usize) + (dx as usize)) * 4;
                if let Some(out_px) = dst.get_mut(out..out + 4) {
                    let half = count / 2;
                    out_px[0] = ((acc[0] + half) / count) as u8;
                    out_px[1] = ((acc[1] + half) / count) as u8;
                    out_px[2] = ((acc[2] + half) / count) as u8;
                    out_px[3] = ((acc[3] + half) / count) as u8;
                }
            }
        }
    }
    (dw, dh, dst)
}

#[cfg(all(test, any(feature = "jxl", feature = "raster", feature = "thumbhash")))]
mod tests {
    use super::*;

    #[cfg(feature = "jxl")]
    const OPAQUE_JXL: &[u8] = include_bytes!("fixtures/opaque_16x16.jxl");
    #[cfg(feature = "jxl")]
    const ALPHA_JXL: &[u8] = include_bytes!("fixtures/alpha_16x16.jxl");
    #[cfg(feature = "jxl")]
    const EXIF_ORIENT6_JXL: &[u8] = include_bytes!("fixtures/exif_orient6_64x32.jxl");
    #[cfg(feature = "toc")]
    const PROGRESSIVE_JXL: &[u8] = include_bytes!("fixtures/progressive_preview.jxl");

    /// Build a minimal bare JXL codestream header with arbitrary width/height (<= 8192).
    #[cfg(feature = "jxl")]
    fn craft_jxl_header_with_size(w: u32, h: u32) -> Vec<u8> {
        let mut bits: u64 = 0;
        let mut nbits: u32 = 0;
        let mut push = |val: u64, count: u32| {
            bits |= (val & ((1u64 << count) - 1)) << nbits;
            nbits += count;
        };
        // small = false (1 bit)
        push(0, 1);
        // ysize: selector = 1 (Bits(13)), value = h - 1
        push(1, 2);
        push((h - 1) as u64, 13);
        if w == h {
            // ratio = Ratio1Over1 (1)
            push(1, 3);
        } else {
            // ratio = Unknown (0), then xsize: selector = 1 (Bits(13)), value = w - 1
            push(0, 3);
            push(1, 2);
            push((w - 1) as u64, 13);
        }
        // ImageMetadata: all_default = true (1 bit)
        push(1, 1);
        // CustomTransformData: all_default = true (1 bit)
        push(1, 1);

        let mut out = vec![0xFF, 0x0A];
        let nbytes = nbits.div_ceil(8);
        for i in 0..nbytes {
            out.push(((bits >> (i * 8)) & 0xFF) as u8);
        }
        // Pad a few trailing zero bytes so header parsing doesn't hit EOF prematurely.
        out.extend_from_slice(&[0u8; 16]);
        out
    }

    #[cfg(feature = "thumbhash")]
    #[test]
    fn thumbhash_roundtrip_premul() {
        let (w, h) = (64u32, 48u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 4) % 256) as u8;
                let g = ((y * 5) % 256) as u8;
                let b = 180u8;
                let a = if x < w / 2 { 128 } else { 220 };
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        let hash = encode_thumbhash(&rgba, w, h).expect("encode thumbhash");
        assert!(!hash.is_empty());

        let decoded = decode_thumbhash_premul(&hash).expect("decode thumbhash");
        assert!(decoded.w > 0 && decoded.h > 0);
        assert_eq!(decoded.rgba.len(), (decoded.w * decoded.h * 4) as usize);
        assert!(decoded.has_alpha);
        for p in decoded.rgba.as_chunks::<4>().0 {
            assert!(
                p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3],
                "non-premul pixel: {p:?}"
            );
        }

        // Downscale path for > 100px input
        let big = vec![200u8; 200 * 150 * 4];
        let big_hash = encode_thumbhash(&big, 200, 150).expect("encode big thumbhash");
        assert!(decode_thumbhash_premul(&big_hash).is_ok());

        // Negative cases
        assert_eq!(encode_thumbhash(&[], 0, 10), Err(MediaError::InvalidInput));
        assert_eq!(
            encode_thumbhash(&[0; 8], 2, 2),
            Err(MediaError::InvalidInput)
        );
        assert!(decode_thumbhash_premul(&[]).is_err());
        assert!(decode_thumbhash_premul(&[0x01, 0x02]).is_err());
        assert!(decode_thumbhash_premul(&[0u8; 25]).is_err());
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn is_jxl_magic_recognizes_codestream_and_container() {
        assert!(is_jxl_magic(&[0xFF, 0x0A]));
        assert!(is_jxl_magic(&[0xFF, 0x0A, 0x00, 0x01]));
        assert!(is_jxl_magic(b"\x00\x00\x00\x0CJXL \r\n\x87\n"));
        assert!(is_jxl_magic(b"\x00\x00\x00\x0CJXL \r\n\x87\nextra"));

        assert!(!is_jxl_magic(&[]));
        assert!(!is_jxl_magic(&[0xFF]));
        assert!(!is_jxl_magic(&[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A
        ])); // PNG
        assert!(!is_jxl_magic(&[0xFF, 0xD8, 0xFF, 0xE0])); // JPEG
        assert!(!is_jxl_magic(b"\x00\x00\x00\x0CJXL \r\n\x87")); // truncated container
    }

    #[cfg(feature = "toc")]
    #[test]
    fn jxl_partial_prefix_and_tail_upgrade() {
        // Negative cases for find_preview_prefix
        assert_eq!(find_preview_prefix(&[]), None);
        assert_eq!(find_preview_prefix(b"not a jxl"), None);

        // Small file branch (<= 16 KiB) returns the full file length.
        assert_eq!(find_preview_prefix(OPAQUE_JXL), Some(OPAQUE_JXL.len()));

        let (w, h) = (320u32, 240u32);
        let jxl = PROGRESSIVE_JXL;
        assert!(is_jxl_magic(jxl));
        assert!(
            jxl.len() > 16 * 1024,
            "expected progressive fixture > 16 KiB to exercise partial TOC prefix, got {} bytes",
            jxl.len()
        );

        let prefix = find_preview_prefix(jxl).expect("find_preview_prefix");
        assert!(
            prefix > 0 && prefix < jxl.len(),
            "expected strict preview prefix < full file ({} bytes), got {}",
            jxl.len(),
            prefix
        );

        let preview = decode_jxl_premul(&jxl[..prefix], 480).expect("decode preview prefix");
        assert!(preview.w > 0 && preview.h > 0);
        assert!(preview.w <= 480 && preview.h <= 480);
        assert_eq!(preview.rgba.len(), (preview.w * preview.h * 4) as usize);
        assert!(
            preview
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] > 0 || p[1] > 0 || p[2] > 0),
            "preview must have non-zero pixels"
        );

        let full = decode_jxl_premul(jxl, 1600).expect("decode full jxl");
        assert_eq!((full.w, full.h), (w, h));
        assert_eq!(full.rgba.len(), (w * h * 4) as usize);
        assert!(!full.has_alpha);
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn jxl_orientation_transforms_dimensions() {
        let decoded = decode_jxl_premul(EXIF_ORIENT6_JXL, 1600).expect("decode oriented jxl");
        assert_eq!((decoded.w, decoded.h), (32, 64), "orientation 6 swaps w/h");
        // Top-right corner (x=28, y=4) should be red after 90° CW rotation.
        let tr = ((4 * decoded.w + 28) * 4) as usize;
        assert!(
            decoded.rgba[tr] > 180 && decoded.rgba[tr + 1] < 80,
            "expected red at top-right after 90° CW, got {:?}",
            &decoded.rgba[tr..tr + 4]
        );
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn jxl_rejects_bomb_over_4096() {
        let bomb_5000 = craft_jxl_header_with_size(5000, 5000);
        assert_eq!(
            decode_jxl_premul(&bomb_5000, 1600),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            decode_jxl_straight(&bomb_5000, 1600),
            Err(MediaError::TooLarge)
        );

        let bomb_wide = craft_jxl_header_with_size(4097, 16);
        assert_eq!(
            decode_jxl_premul(&bomb_wide, 1600),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            decode_jxl_straight(&bomb_wide, 1600),
            Err(MediaError::TooLarge)
        );
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn jxl_straight_vs_premul_and_has_alpha() {
        let (w, h) = (16u32, 16u32);
        // 1. Opaque RGB image -> has_alpha == false
        let straight_op = decode_jxl_straight(OPAQUE_JXL, 1600).expect("opaque straight");
        let premul_op = decode_jxl_premul(OPAQUE_JXL, 1600).expect("opaque premul");
        assert_eq!((straight_op.w, straight_op.h), (w, h));
        assert!(!straight_op.has_alpha);
        assert!(!premul_op.has_alpha);
        assert_eq!(straight_op.rgba, premul_op.rgba);

        // 2. Semi-transparent RGBA image -> has_alpha == true and straight != premul
        let straight = decode_jxl_straight(ALPHA_JXL, 1600).expect("alpha straight");
        let premul = decode_jxl_premul(ALPHA_JXL, 1600).expect("alpha premul");
        assert_eq!((straight.w, straight.h), (w, h));
        assert!(straight.has_alpha);
        assert!(premul.has_alpha);

        // Center pixel (8, 8) in straight RGBA should be near (240, 80, 40, 128), so r > a.
        let mid = (((h / 2) * w + (w / 2)) * 4) as usize;
        assert!(
            straight.rgba[mid] > 200 && straight.rgba[mid + 3] < 160,
            "straight pixel unexpected: {:?}",
            &straight.rgba[mid..mid + 4]
        );
        // Premul pixel must have r <= a, g <= a, b <= a and match (c * a + 127) / 255.
        for (sp, pp) in straight
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(premul.rgba.as_chunks::<4>().0.iter())
        {
            assert_eq!(sp[3], pp[3]);
            assert!(pp[0] <= pp[3] && pp[1] <= pp[3] && pp[2] <= pp[3]);
            let expected_r = ((sp[0] as u16 * sp[3] as u16 + 127) / 255) as u8;
            assert_eq!(pp[0], expected_r);
        }
        assert_ne!(straight.rgba, premul.rgba);
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn jxl_invalid_or_empty_returns_error() {
        for bad in [
            &[][..],
            b"not a jxl file",
            &[0xFF, 0x0A],
            b"\x00\x00\x00\x0CJXL \r\n\x87\ngarbage",
        ] {
            let e1 = decode_jxl_premul(bad, 1600).unwrap_err();
            assert!(matches!(
                e1,
                MediaError::InvalidInput | MediaError::DecodeFailed
            ));
            let e2 = decode_jxl_straight(bad, 1600).unwrap_err();
            assert!(matches!(
                e2,
                MediaError::InvalidInput | MediaError::DecodeFailed
            ));
        }
    }

    #[test]
    fn downscale_rgba_box_handles_zero_dims_short_buffers_and_valid_scaling() {
        assert_eq!(downscale_rgba_box(&[], 0, 100, 50), (0, 0, Vec::new()));
        assert_eq!(downscale_rgba_box(&[], 100, 0, 50), (0, 0, Vec::new()));
        assert_eq!(downscale_rgba_box(&[], 0, 0, 50), (0, 0, Vec::new()));
        assert_eq!(
            downscale_rgba_box(&[1, 2, 3, 4], 0, 200, 64),
            (0, 0, Vec::new())
        );
        assert_eq!(
            downscale_rgba_box(&[1, 2, 3, 4], 200, 0, 64),
            (0, 0, Vec::new())
        );
        assert_eq!(
            downscale_rgba_box(&[42; 12], 200, 100, 50),
            (0, 0, Vec::new())
        );
        assert_eq!(
            downscale_rgba_box(&[0; 16], u32::MAX, u32::MAX, 64),
            (0, 0, Vec::new())
        );

        let src = [120u8, 60, 30, 255].repeat(200 * 100);
        let (dw, dh, out) = downscale_rgba_box(&src, 200, 100, 50);
        assert_eq!((dw, dh), (50, 25));
        assert_eq!(out.len(), 50 * 25 * 4);
        for px in out.as_chunks::<4>().0 {
            assert_eq!(*px, [120, 60, 30, 255]);
        }
    }
}
