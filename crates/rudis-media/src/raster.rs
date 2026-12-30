//! Raster image decoding (PNG, JPEG, WebP, JXL), EXIF auto-orientation, and WebP transcoding.

use std::io::Cursor;

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageError, ImageReader, Limits};
use image_webp::{ColorType as WebpColorType, EncoderParams, EncodingError, WebPEncoder};

use crate::{DecodedRgba, MediaError};

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const LOSSY_WEBP_QUALITY: u8 = 82;
const MIN_DECODER_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Jxl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedImage {
    pub webp_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub thumbhash: Vec<u8>,
}

/// Detects supported raster image formats strictly from magic bytes.
pub fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&PNG_MAGIC) {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&JPEG_MAGIC) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::WebP);
    }
    if crate::jxl::is_jxl_magic(bytes) {
        return Some(ImageFormat::Jxl);
    }
    None
}

fn map_image_err(err: ImageError) -> MediaError {
    match err {
        ImageError::Limits(_) => MediaError::TooLarge,
        ImageError::Unsupported(_) | ImageError::Parameter(_) => MediaError::InvalidInput,
        ImageError::Decoding(_) | ImageError::IoError(_) | ImageError::Encoding(_) => {
            MediaError::DecodeFailed
        }
    }
}

fn map_webp_encode_err(err: EncodingError) -> MediaError {
    match err {
        EncodingError::InvalidDimensions => MediaError::TooLarge,
        _ => MediaError::DecodeFailed,
    }
}

fn decode_raster_straight(
    bytes: &[u8],
    fmt: ImageFormat,
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    if max_dim == 0 || max_pixels == 0 {
        return Err(MediaError::TooLarge);
    }

    let img_fmt = match fmt {
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::WebP => image::ImageFormat::WebP,
        ImageFormat::Jxl => {
            return crate::jxl::decode_jxl_straight_with_limits(bytes, max_dim, max_pixels);
        }
    };

    let mut limits = Limits::default();
    limits.max_image_width = Some(max_dim);
    limits.max_image_height = Some(max_dim);
    limits.max_alloc = Some(max_pixels.saturating_mul(16).max(MIN_DECODER_ALLOC_BYTES));

    let mut reader = ImageReader::with_format(Cursor::new(bytes), img_fmt);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(map_image_err)?;

    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(MediaError::InvalidInput);
    }
    if w > max_dim || h > max_dim || (w as u64).saturating_mul(h as u64) > max_pixels {
        return Err(MediaError::TooLarge);
    }

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut dyn_img = DynamicImage::from_decoder(decoder).map_err(map_image_err)?;
    dyn_img.apply_orientation(orientation);

    let rgba_img = dyn_img.into_rgba8();
    let (out_w, out_h) = rgba_img.dimensions();
    if out_w == 0 || out_h == 0 {
        return Err(MediaError::InvalidInput);
    }
    let rgba = rgba_img.into_raw();
    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);

    Ok(DecodedRgba {
        w: out_w,
        h: out_h,
        has_alpha,
        rgba,
    })
}

/// Decodes PNG, JPEG, WebP, or JXL into premultiplied RGBA with EXIF auto-orientation applied.
///
/// Rejects images exceeding `max_dim` on either side or `max_pixels` total pixels before
/// allocating full-frame pixel buffers.
pub fn decode_image_premul(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    let fmt = detect_image_format(bytes).ok_or(MediaError::InvalidInput)?;
    if fmt == ImageFormat::Jxl {
        return crate::jxl::decode_jxl_premul_with_limits(bytes, max_dim, max_pixels);
    }

    let mut decoded = decode_raster_straight(bytes, fmt, max_dim, max_pixels)?;
    crate::straight_to_premul_in_place(&mut decoded.rgba);
    Ok(decoded)
}

/// Decodes PNG, JPEG, WebP, or JXL (checking magic and dimensions before decoding), applies EXIF
/// orientation, resizes the longest side to `<= target_max_dim`, computes ThumbHash from straight
/// RGBA, and encodes to WebP (lossy q=82 RGB8 for opaque images, lossless RGBA8 fallback when
/// transparency is present, with EXIF stripped).
pub fn transcode_to_webp(
    bytes: &[u8],
    max_upload_dim: u32,
    max_upload_pixels: u64,
    target_max_dim: u32,
) -> Result<ProcessedImage, MediaError> {
    let fmt = detect_image_format(bytes).ok_or(MediaError::InvalidInput)?;
    let decoded = decode_raster_straight(bytes, fmt, max_upload_dim, max_upload_pixels)?;

    let (width, height, rgba) =
        if target_max_dim > 0 && (decoded.w > target_max_dim || decoded.h > target_max_dim) {
            crate::downscale_rgba_box(&decoded.rgba, decoded.w, decoded.h, target_max_dim)
        } else {
            (decoded.w, decoded.h, decoded.rgba)
        };

    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);
    let thumbhash = crate::encode_thumbhash(&rgba, width, height)?;

    let mut webp_bytes = Vec::new();
    let mut encoder = WebPEncoder::new(&mut webp_bytes);
    if has_alpha {
        let mut params = EncoderParams::default();
        params.use_lossy = false;
        encoder.set_params(params);
        encoder
            .encode(&rgba, width, height, WebpColorType::Rgba8)
            .map_err(map_webp_encode_err)?;
    } else {
        let mut rgb = Vec::with_capacity(
            (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(3),
        );
        for px in rgba.as_chunks::<4>().0 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut params = EncoderParams::default();
        params.use_lossy = true;
        params.lossy_quality = LOSSY_WEBP_QUALITY;
        encoder.set_params(params);
        encoder
            .encode(&rgb, width, height, WebpColorType::Rgb8)
            .map_err(map_webp_encode_err)?;
    }

    Ok(ProcessedImage {
        webp_bytes,
        width,
        height,
        thumbhash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb, Rgba};

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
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

    fn craft_png_header_only(w: u32, h: u32) -> Vec<u8> {
        let mut out = PNG_MAGIC.to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(6); // RGBA
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        // Minimal IDAT header so png::Decoder::read_info stops before decompressing pixels.
        out.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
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

    fn encode_png_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Vec<u8> {
        let img = ImageBuffer::<Rgba<u8>, _>::from_raw(w, h, rgba).expect("valid rgba buffer");
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    fn encode_jpeg_rgb(w: u32, h: u32, rgb: Vec<u8>) -> Vec<u8> {
        let img = ImageBuffer::<Rgb<u8>, _>::from_raw(w, h, rgb).expect("valid rgb buffer");
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        out.into_inner()
    }

    fn inject_jpeg_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let mut exif_segment = Vec::new();
        exif_segment.extend_from_slice(&[0xFF, 0xE1]); // APP1
        exif_segment.extend_from_slice(&34u16.to_be_bytes()); // length including these 2 bytes
        exif_segment.extend_from_slice(b"Exif\0\0");
        exif_segment.extend_from_slice(b"MM"); // big-endian TIFF
        exif_segment.extend_from_slice(&42u16.to_be_bytes());
        exif_segment.extend_from_slice(&8u32.to_be_bytes()); // IFD0 offset
        exif_segment.extend_from_slice(&1u16.to_be_bytes()); // 1 IFD entry
        exif_segment.extend_from_slice(&0x0112u16.to_be_bytes()); // Orientation tag
        exif_segment.extend_from_slice(&3u16.to_be_bytes()); // SHORT
        exif_segment.extend_from_slice(&1u32.to_be_bytes()); // count = 1
        exif_segment.extend_from_slice(&orientation.to_be_bytes());
        exif_segment.extend_from_slice(&0u16.to_be_bytes());
        exif_segment.extend_from_slice(&0u32.to_be_bytes()); // next IFD = 0

        let mut out = Vec::with_capacity(jpeg.len() + exif_segment.len());
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&exif_segment);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn detect_image_format_all_and_invalid() {
        assert_eq!(detect_image_format(&PNG_MAGIC), Some(ImageFormat::Png));
        assert_eq!(
            detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            detect_image_format(b"RIFF\x24\x00\x00\x00WEBP"),
            Some(ImageFormat::WebP)
        );
        assert_eq!(
            detect_image_format(&[0xFF, 0x0A, 0x00]),
            Some(ImageFormat::Jxl)
        );
        assert_eq!(
            detect_image_format(&[
                0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A
            ]),
            Some(ImageFormat::Jxl)
        );

        assert_eq!(detect_image_format(&[]), None);
        assert_eq!(detect_image_format(b"GIF89a123456"), None);
        assert_eq!(detect_image_format(b"RIFF\x00\x00\x00\x00WAVE"), None);
        assert_eq!(detect_image_format(&[0x89, b'P', b'N', b'G']), None);
        assert_eq!(detect_image_format(b"not an image"), None);
    }

    #[test]
    fn decode_png_jpeg_webp_premul() {
        let (w, h) = (12u32, 8u32);
        // Semi-transparent PNG: straight (200, 100, 50, 128) -> premul (~100, ~50, ~25, 128)
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[200, 100, 50, 128]);
        }
        let png = encode_png_rgba(w, h, rgba);
        let dec_png = decode_image_premul(&png, 4096, 16_777_216).expect("decode png");
        assert_eq!((dec_png.w, dec_png.h), (w, h));
        assert!(dec_png.has_alpha);
        assert!((dec_png.rgba[0] as i32 - 100).abs() <= 1);
        assert!((dec_png.rgba[1] as i32 - 50).abs() <= 1);
        assert!((dec_png.rgba[2] as i32 - 25).abs() <= 1);
        assert_eq!(dec_png.rgba[3], 128);

        // Opaque JPEG
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[20, 180, 90]);
        }
        let jpeg = encode_jpeg_rgb(w, h, rgb.clone());
        let dec_jpeg = decode_image_premul(&jpeg, 4096, 16_777_216).expect("decode jpeg");
        assert_eq!((dec_jpeg.w, dec_jpeg.h), (w, h));
        assert!(!dec_jpeg.has_alpha);
        assert_eq!(dec_jpeg.rgba[3], 255);

        // WebP encoded via image-webp
        let mut webp = Vec::new();
        WebPEncoder::new(&mut webp)
            .encode(&rgb, w, h, WebpColorType::Rgb8)
            .expect("encode webp");
        let dec_webp = decode_image_premul(&webp, 4096, 16_777_216).expect("decode webp");
        assert_eq!((dec_webp.w, dec_webp.h), (w, h));
        assert!(!dec_webp.has_alpha);
        assert_eq!(&dec_webp.rgba[..4], &[20, 180, 90, 255]);
    }

    #[test]
    fn transcode_opaque_to_lossy_webp_odd_and_noisy_roundtrip() {
        let cases: &[(u32, u32, u64)] = &[
            (17, 13, 0x1234_5678),
            (33, 19, 0xDEAD_BEEF),
            (65, 47, 0xCAFE_BABE),
            (127, 91, 0x9E37_79B9),
        ];

        for &(w, h, seed) in cases {
            let mut state = seed;
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let noise = (state >> 32) as u32;
                    let r = (((x * 13) ^ (noise & 0xFF)) & 0xFF) as u8;
                    let g = (((y * 17) ^ ((noise >> 8) & 0xFF)) & 0xFF) as u8;
                    let b = ((((x + y) * 7) ^ ((noise >> 16) & 0xFF)) & 0xFF) as u8;
                    rgba.extend_from_slice(&[r, g, b, 255]);
                }
            }
            let png = encode_png_rgba(w, h, rgba);
            let out = transcode_to_webp(&png, 12_000, 50_000_000, 2560)
                .unwrap_or_else(|e| panic!("transcode {w}x{h} failed: {e}"));

            assert_eq!((out.width, out.height), (w, h));
            assert_eq!(
                detect_image_format(&out.webp_bytes),
                Some(ImageFormat::WebP)
            );
            assert!(!out.thumbhash.is_empty());

            // Verify VP8 lossy chunk is produced for opaque input
            assert!(
                out.webp_bytes.windows(4).any(|win| win == b"VP8 "),
                "expected lossy VP8 chunk for opaque {w}x{h}"
            );

            // Round-trip decode must succeed with exact dimensions (catches image-webp PR #223)
            let decoded = decode_image_premul(&out.webp_bytes, 4096, 16_777_216)
                .unwrap_or_else(|e| panic!("roundtrip decode {w}x{h} failed: {e}"));
            assert_eq!((decoded.w, decoded.h), (w, h));
            assert!(!decoded.has_alpha);
            assert_eq!(decoded.rgba.len(), (w * h * 4) as usize);
        }

        // Also check resizing when longest side exceeds target_max_dim
        let (big_w, big_h) = (200u32, 100u32);
        let rgba = vec![120u8; (big_w * big_h * 4) as usize];
        let mut opaque_rgba = rgba;
        for px in opaque_rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let png = encode_png_rgba(big_w, big_h, opaque_rgba);
        let resized = transcode_to_webp(&png, 12_000, 50_000_000, 80).expect("resize transcode");
        assert_eq!((resized.width, resized.height), (80, 40));
    }

    #[test]
    fn transcode_alpha_png_preserves_transparency() {
        let (w, h) = (16u32, 16u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    // Fully transparent left half
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else if y < h / 2 {
                    // Semi-transparent bright cyan top-right
                    rgba.extend_from_slice(&[40, 220, 240, 128]);
                } else {
                    // Opaque warm orange bottom-right
                    rgba.extend_from_slice(&[240, 140, 30, 255]);
                }
            }
        }
        let png = encode_png_rgba(w, h, rgba);
        let out = transcode_to_webp(&png, 12_000, 50_000_000, 2560).expect("transcode alpha png");
        assert_eq!((out.width, out.height), (w, h));
        assert!(
            out.webp_bytes.windows(4).any(|win| win == b"VP8L"),
            "expected lossless VP8L fallback for alpha image"
        );

        let decoded = decode_image_premul(&out.webp_bytes, 4096, 16_777_216).expect("decode webp");
        assert!(decoded.has_alpha);
        // Left-half pixel must stay fully transparent (not blackened opaque)
        assert_eq!(decoded.rgba[3], 0);
        // Top-right semi-transparent pixel (x=12, y=4): straight (40, 220, 240, 128) -> premul (~20, ~110, ~120, 128)
        let off = ((4 * w + 12) * 4) as usize;
        assert_eq!(decoded.rgba[off + 3], 128);
        assert!((decoded.rgba[off] as i32 - 20).abs() <= 1);
        assert!((decoded.rgba[off + 1] as i32 - 110).abs() <= 1);
        assert!((decoded.rgba[off + 2] as i32 - 120).abs() <= 1);
    }

    #[test]
    fn transcode_applies_exif_orientation() {
        // Wide 32x16 image: left half red, right half blue.
        let (w, h) = (32u32, 16u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    rgb.extend_from_slice(&[230, 20, 20]);
                } else {
                    rgb.extend_from_slice(&[20, 40, 230]);
                }
            }
        }
        let jpeg = encode_jpeg_rgb(w, h, rgb);
        // Orientation 6 = Rotate 90 degrees clockwise -> output becomes 16x32,
        // left (red) moves to top half, right (blue) moves to bottom half.
        let oriented_jpeg = inject_jpeg_exif_orientation(&jpeg, 6);

        let out = transcode_to_webp(&oriented_jpeg, 12_000, 50_000_000, 2560)
            .expect("transcode exif jpeg");
        assert_eq!((out.width, out.height), (16, 32));
        // EXIF must be stripped from the encoded WebP
        assert!(!out.webp_bytes.windows(4).any(|win| win == b"EXIF"));

        let dec = decode_image_premul(&out.webp_bytes, 4096, 16_777_216).expect("decode webp");
        assert_eq!((dec.w, dec.h), (16, 32));
        let top_px = ((4 * dec.w + 8) * 4) as usize;
        let bot_px = ((28 * dec.w + 8) * 4) as usize;
        assert!(
            dec.rgba[top_px] > 180 && dec.rgba[top_px + 2] < 80,
            "expected red in top half after 90° CW rotation, got {:?}",
            &dec.rgba[top_px..top_px + 4]
        );
        assert!(
            dec.rgba[bot_px + 2] > 180 && dec.rgba[bot_px] < 80,
            "expected blue in bottom half after 90° CW rotation, got {:?}",
            &dec.rgba[bot_px..bot_px + 4]
        );
    }

    #[test]
    fn rejects_oversized_dimensions_before_decode() {
        // 100_000 x 100_000 PNG header-only bomb: rejected immediately without allocating gigabytes.
        let huge_png = craft_png_header_only(100_000, 100_000);
        assert_eq!(
            decode_image_premul(&huge_png, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            transcode_to_webp(&huge_png, 12_000, 50_000_000, 2560),
            Err(MediaError::TooLarge)
        );

        // Within max_dim (4096), but exceeds max_pixels (3000 * 3000 = 9_000_000 > 1_000_000).
        let pixel_bomb_png = craft_png_header_only(3000, 3000);
        assert_eq!(
            decode_image_premul(&pixel_bomb_png, 4096, 1_000_000),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            transcode_to_webp(&pixel_bomb_png, 4096, 1_000_000, 2560),
            Err(MediaError::TooLarge)
        );

        // 0x0 PNG must be rejected cleanly.
        let zero_png = craft_png_header_only(0, 0);
        assert!(decode_image_premul(&zero_png, 4096, 16_777_216).is_err());

        // JXL limits: 5000x100 exceeds default 4096 max_dim -> TooLarge,
        // but with server upload limits (12000, 50_000_000) it passes BasicInfo (fails later as truncated).
        let wide_jxl_hdr = craft_jxl_header_with_size(5000, 100);
        assert_eq!(
            crate::decode_jxl_straight_with_limits(&wide_jxl_hdr, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            crate::decode_jxl_straight_with_limits(&wide_jxl_hdr, 12_000, 50_000_000),
            Err(MediaError::DecodeFailed)
        );
        // Same 5000x100 JXL rejected when max_pixels is 400_000 (< 500_000).
        assert_eq!(
            crate::decode_jxl_straight_with_limits(&wide_jxl_hdr, 12_000, 400_000),
            Err(MediaError::TooLarge)
        );
    }

    #[test]
    fn rejects_corrupt_and_empty_bytes() {
        assert_eq!(
            decode_image_premul(&[], 4096, 16_777_216),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            transcode_to_webp(&[], 12_000, 50_000_000, 2560),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            decode_image_premul(b"not an image at all", 4096, 16_777_216),
            Err(MediaError::InvalidInput)
        );

        // Valid magic, truncated/corrupt payload
        let mut corrupt_png = PNG_MAGIC.to_vec();
        corrupt_png.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', 0xFF]);
        assert!(decode_image_premul(&corrupt_png, 4096, 16_777_216).is_err());

        let corrupt_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xDE, 0xAD];
        assert!(decode_image_premul(&corrupt_jpeg, 4096, 16_777_216).is_err());

        let corrupt_webp = b"RIFF\x10\x00\x00\x00WEBPVP8 \x00\x00\x00\x00".to_vec();
        assert!(decode_image_premul(&corrupt_webp, 4096, 16_777_216).is_err());

        let corrupt_jxl = vec![0xFF, 0x0A, 0xFF, 0xFF, 0xFF];
        assert!(decode_image_premul(&corrupt_jxl, 4096, 16_777_216).is_err());
    }
}
