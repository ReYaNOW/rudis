//! Raster image decoding (PNG, JPEG, WebP, JXL, GIF), EXIF auto-orientation, and WebP transcoding.

use std::io::Cursor;

use image::codecs::gif::GifDecoder;
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{
    AnimationDecoder, Delay, DynamicImage, ImageDecoder, ImageError, ImageReader, Limits, RgbaImage,
};
use image_webp::{ColorType as WebpColorType, EncoderParams, EncodingError, WebPEncoder};

use crate::{DecodedFrame, DecodedRgba, MediaError};

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const GIF87A_MAGIC: [u8; 6] = *b"GIF87a";
const GIF89A_MAGIC: [u8; 6] = *b"GIF89a";
const LOSSY_WEBP_QUALITY: u8 = 82;
const MIN_DECODER_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_UPLOAD_IMAGE_DIM: u32 = 12_000;
const MAX_UPLOAD_IMAGE_PIXELS: u64 = 50_000_000;

/// Maximum width and height (square) of a processed user avatar.
pub const AVATAR_MAX_DIM: u32 = 256;

/// Maximum number of frames decoded from an animated GIF.
pub const MAX_GIF_FRAMES: usize = 300;
/// Maximum total decoded RGBA bytes across all frames of an animated GIF (48 MiB).
pub const MAX_GIF_DECODED_BYTES: usize = 48 * 1024 * 1024;
/// Maximum cumulative decoded RGBA bytes scanned during server-side GIF validation (256 MiB).
/// Validation holds only frame 0 and the current frame in memory at once, so normal 498x498
/// Klipy GIFs (50-250 frames) pass while decompression bombs are still rejected.
const MAX_GIF_VALIDATE_DECODED_BYTES: usize = 256 * 1024 * 1024;
const MIN_GIF_DELAY_MS: u32 = 20;
const DEFAULT_GIF_DELAY_MS: u32 = 100;
const MAX_GIF_DELAY_MS: u32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Jxl,
    Gif,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedImage {
    pub webp_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub thumbhash: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedAvatar {
    pub webp_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedGif {
    pub width: u32,
    pub height: u32,
    pub thumbhash: Vec<u8>,
    pub frame_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFirstFrame {
    pub first_frame: DecodedRgba,
    pub is_animated: bool,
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
    if bytes.starts_with(&GIF87A_MAGIC) || bytes.starts_with(&GIF89A_MAGIC) {
        return Some(ImageFormat::Gif);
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
        ImageFormat::Gif => image::ImageFormat::Gif,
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
        frames: Vec::new(),
    })
}

fn normalize_gif_delay_ms(delay: Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    let ms = if denom == 0 {
        0
    } else {
        (u64::from(numer) / u64::from(denom)).min(u64::from(u32::MAX)) as u32
    };
    if ms < MIN_GIF_DELAY_MS {
        DEFAULT_GIF_DELAY_MS
    } else {
        ms.min(MAX_GIF_DELAY_MS)
    }
}

fn parse_gif_header_dims(bytes: &[u8]) -> Result<(u32, u32), MediaError> {
    if bytes.len() < 10 || (!bytes.starts_with(&GIF87A_MAGIC) && !bytes.starts_with(&GIF89A_MAGIC))
    {
        return Err(MediaError::InvalidInput);
    }
    let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    if w == 0 || h == 0 {
        return Err(MediaError::InvalidInput);
    }
    Ok((w, h))
}

type OpenedGifDecoder<'a> = (GifDecoder<Cursor<&'a [u8]>>, u32, u32);

fn open_gif_decoder(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<OpenedGifDecoder<'_>, MediaError> {
    if max_dim == 0 || max_pixels == 0 {
        return Err(MediaError::TooLarge);
    }

    // Check logical screen dimensions from the 10-byte GIF header before instantiating
    // GifDecoder so oversized headers are rejected without allocating decoder buffers.
    let (hdr_w, hdr_h) = parse_gif_header_dims(bytes)?;
    let hdr_pixels = (hdr_w as u64).saturating_mul(hdr_h as u64);
    if hdr_w > max_dim
        || hdr_h > max_dim
        || hdr_pixels > max_pixels
        || hdr_pixels.saturating_mul(4) > MAX_GIF_DECODED_BYTES as u64
    {
        return Err(MediaError::TooLarge);
    }

    let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(map_image_err)?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(MediaError::InvalidInput);
    }
    let pixels = (w as u64).saturating_mul(h as u64);
    if w > max_dim
        || h > max_dim
        || pixels > max_pixels
        || pixels.saturating_mul(4) > MAX_GIF_DECODED_BYTES as u64
    {
        return Err(MediaError::TooLarge);
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(max_dim);
    limits.max_image_height = Some(max_dim);
    limits.max_alloc = Some(MAX_GIF_DECODED_BYTES as u64);
    decoder.set_limits(limits).map_err(map_image_err)?;

    Ok((decoder, w, h))
}

fn decode_gif_premul(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    let (decoder, w, h) = open_gif_decoder(bytes, max_dim, max_pixels)?;
    let frame_bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(MediaError::TooLarge)?;

    let mut decoded_frames: Vec<DecodedFrame> = Vec::new();
    let mut total_decoded_bytes: usize = 0;
    let mut first_frame_bytes: usize = 0;
    let mut has_alpha = false;

    for frame_res in decoder.into_frames() {
        if decoded_frames.len() >= MAX_GIF_FRAMES {
            break;
        }
        // When >= 2 frames are decoded, `DecodedRgba::rgba` holds a clone of frame 0 in addition
        // to `frames`, so account for `first_frame_bytes` to keep `approx_bytes()` within budget.
        let extra_first_clone = if decoded_frames.is_empty() {
            0
        } else {
            first_frame_bytes
        };
        if total_decoded_bytes
            .saturating_add(frame_bytes)
            .saturating_add(extra_first_clone)
            > MAX_GIF_DECODED_BYTES
        {
            if decoded_frames.is_empty() {
                return Err(MediaError::TooLarge);
            }
            break;
        }

        let frame = frame_res.map_err(map_image_err)?;
        let delay_ms = normalize_gif_delay_ms(frame.delay());
        let buf = frame.into_buffer();
        let (fw, fh) = buf.dimensions();
        if fw == 0 || fh == 0 {
            return Err(MediaError::InvalidInput);
        }
        if fw > max_dim || fh > max_dim || (fw as u64).saturating_mul(fh as u64) > max_pixels {
            return Err(MediaError::TooLarge);
        }

        let mut rgba = buf.into_raw();
        let next_total = total_decoded_bytes.saturating_add(rgba.len());
        let approx_after = next_total.saturating_add(extra_first_clone);
        if approx_after > MAX_GIF_DECODED_BYTES {
            if decoded_frames.is_empty() {
                return Err(MediaError::TooLarge);
            }
            break;
        }

        if rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255) {
            has_alpha = true;
        }
        crate::straight_to_premul_in_place(&mut rgba);
        if decoded_frames.is_empty() {
            first_frame_bytes = rgba.len();
        }
        total_decoded_bytes = next_total;
        decoded_frames.push(DecodedFrame { rgba, delay_ms });
    }

    if decoded_frames.is_empty() {
        return Err(MediaError::InvalidInput);
    }
    if decoded_frames.len() == 1 {
        let first = decoded_frames.remove(0);
        return Ok(DecodedRgba {
            w,
            h,
            has_alpha,
            rgba: first.rgba,
            frames: Vec::new(),
        });
    }

    let first_rgba = decoded_frames
        .first()
        .map(|f| f.rgba.clone())
        .unwrap_or_default();
    Ok(DecodedRgba {
        w,
        h,
        has_alpha,
        rgba: first_rgba,
        frames: decoded_frames,
    })
}

/// Validates a GIF payload against dimension/pixel/frame/decoded-byte limits and computes a
/// ThumbHash from the first frame without re-encoding the original GIF bytes.
pub fn validate_gif_and_thumbhash(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<ValidatedGif, MediaError> {
    if detect_image_format(bytes) != Some(ImageFormat::Gif) {
        return Err(MediaError::InvalidInput);
    }

    let (decoder, w, h) = open_gif_decoder(bytes, max_dim, max_pixels)?;
    let frame_bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(MediaError::TooLarge)?;

    let mut first_rgba: Option<Vec<u8>> = None;
    let mut frame_count: usize = 0;
    let mut total_decoded_bytes: usize = 0;

    for frame_res in decoder.into_frames() {
        if frame_count >= MAX_GIF_FRAMES {
            return Err(MediaError::TooLarge);
        }
        if total_decoded_bytes.saturating_add(frame_bytes) > MAX_GIF_VALIDATE_DECODED_BYTES {
            return Err(MediaError::TooLarge);
        }

        let frame = frame_res.map_err(map_image_err)?;
        let buf = frame.into_buffer();
        let (fw, fh) = buf.dimensions();
        if fw == 0 || fh == 0 {
            return Err(MediaError::InvalidInput);
        }
        if fw > max_dim || fh > max_dim || (fw as u64).saturating_mul(fh as u64) > max_pixels {
            return Err(MediaError::TooLarge);
        }

        let raw_len = buf.len();
        let next_total = total_decoded_bytes.saturating_add(raw_len);
        if next_total > MAX_GIF_VALIDATE_DECODED_BYTES {
            return Err(MediaError::TooLarge);
        }

        if first_rgba.is_none() {
            first_rgba = Some(buf.into_raw());
        }
        total_decoded_bytes = next_total;
        frame_count = frame_count.saturating_add(1);
    }

    let first_rgba = first_rgba.ok_or(MediaError::InvalidInput)?;
    let thumbhash = crate::encode_thumbhash(&first_rgba, w, h)?;

    Ok(ValidatedGif {
        width: w,
        height: h,
        thumbhash,
        frame_count,
    })
}

fn decode_gif_first_frame_straight(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
    check_animated: bool,
) -> Result<(DecodedRgba, bool), MediaError> {
    let (decoder, _, _) = open_gif_decoder(bytes, max_dim, max_pixels)?;
    let mut frames = decoder.into_frames();
    let first = frames
        .next()
        .ok_or(MediaError::InvalidInput)?
        .map_err(map_image_err)?;
    let buf = first.into_buffer();
    let (fw, fh) = buf.dimensions();
    if fw == 0 || fh == 0 {
        return Err(MediaError::InvalidInput);
    }
    if fw > max_dim || fh > max_dim || (fw as u64).saturating_mul(fh as u64) > max_pixels {
        return Err(MediaError::TooLarge);
    }
    let rgba = buf.into_raw();
    if rgba.len() > MAX_GIF_DECODED_BYTES {
        return Err(MediaError::TooLarge);
    }
    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);
    let is_animated = if check_animated {
        match frames.next() {
            Some(Ok(_)) => true,
            Some(Err(err)) => return Err(map_image_err(err)),
            None => false,
        }
    } else {
        false
    };

    Ok((
        DecodedRgba {
            w: fw,
            h: fh,
            has_alpha,
            rgba,
            frames: Vec::new(),
        },
        is_animated,
    ))
}

/// Decodes PNG, JPEG, WebP, JXL, or GIF into premultiplied RGBA with EXIF auto-orientation applied.
///
/// Rejects images exceeding `max_dim` on either side or `max_pixels` total pixels before
/// allocating full-frame pixel buffers. For animated GIFs, client decoding intentionally soft-caps
/// at [`MAX_GIF_FRAMES`] frames and [`MAX_GIF_DECODED_BYTES`] total RGBA bytes so oversized valid
/// GIFs still display their initial frames without OOM, whereas [`validate_gif_and_thumbhash`]
/// enforces hard server-side rejection.
pub fn decode_image_premul(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    let fmt = detect_image_format(bytes).ok_or(MediaError::InvalidInput)?;
    if fmt == ImageFormat::Jxl {
        return crate::jxl::decode_jxl_premul_with_limits(bytes, max_dim, max_pixels);
    }
    if fmt == ImageFormat::Gif {
        return decode_gif_premul(bytes, max_dim, max_pixels);
    }

    let mut decoded = decode_raster_straight(bytes, fmt, max_dim, max_pixels)?;
    crate::straight_to_premul_in_place(&mut decoded.rgba);
    Ok(decoded)
}

/// Decodes only the first frame of an image into premultiplied RGBA using the default
/// [`crate::MAX_IMAGE_DIM`] and [`crate::MAX_IMAGE_PIXELS`] limits.
///
/// For GIF inputs, only the first frame is kept in memory while checking whether a second frame
/// exists (`is_animated`); a truncated or corrupt second frame returns an error consistently with
/// [`decode_image_premul`]. For PNG, JPEG, WebP, and JXL inputs, delegates to
/// [`decode_image_premul`] with `is_animated = false`.
pub fn decode_image_first_frame_premul(bytes: &[u8]) -> Result<DecodedFirstFrame, MediaError> {
    decode_image_first_frame_premul_with_limits(
        bytes,
        crate::MAX_IMAGE_DIM,
        crate::MAX_IMAGE_PIXELS,
    )
}

/// Same as [`decode_image_first_frame_premul`], enforcing caller-supplied dimension and
/// pixel-count limits.
pub fn decode_image_first_frame_premul_with_limits(
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedFirstFrame, MediaError> {
    let fmt = detect_image_format(bytes).ok_or(MediaError::InvalidInput)?;
    if fmt == ImageFormat::Gif {
        let (mut first_frame, is_animated) =
            decode_gif_first_frame_straight(bytes, max_dim, max_pixels, true)?;
        crate::straight_to_premul_in_place(&mut first_frame.rgba);
        return Ok(DecodedFirstFrame {
            first_frame,
            is_animated,
        });
    }

    let first_frame = decode_image_premul(bytes, max_dim, max_pixels)?;
    Ok(DecodedFirstFrame {
        first_frame,
        is_animated: false,
    })
}

fn downscale_decoded_rgba(mut decoded: DecodedRgba, max_dim: u32) -> DecodedRgba {
    if max_dim == 0 || (decoded.w <= max_dim && decoded.h <= max_dim) {
        return decoded;
    }
    let (sw, sh) = (decoded.w, decoded.h);
    let expected_len = (sw as usize).saturating_mul(sh as usize).saturating_mul(4);
    let (dw, dh, rgba) = crate::downscale_rgba_box(&decoded.rgba, sw, sh, max_dim);
    decoded.w = dw;
    decoded.h = dh;
    decoded.rgba = rgba;
    for frame in &mut decoded.frames {
        if frame.rgba.len() == expected_len {
            let (_, _, scaled) = crate::downscale_rgba_box(&frame.rgba, sw, sh, max_dim);
            frame.rgba = scaled;
        }
    }
    decoded
}

/// Decodes an image into premultiplied RGBA8 (using [`crate::MAX_IMAGE_DIM`] and
/// [`crate::MAX_IMAGE_PIXELS`] safety limits) and downscales the longest side to `<= max_dim`
/// using box filtering when needed.
pub fn decode_image_premul_scaled(bytes: &[u8], max_dim: u32) -> Result<DecodedRgba, MediaError> {
    let decoded = decode_image_premul(bytes, crate::MAX_IMAGE_DIM, crate::MAX_IMAGE_PIXELS)?;
    Ok(downscale_decoded_rgba(decoded, max_dim))
}

/// Decodes only the first frame of an image into premultiplied RGBA8 and downscales the longest
/// side to `<= max_dim` using box filtering when needed.
pub fn decode_image_first_frame_premul_scaled(
    bytes: &[u8],
    max_dim: u32,
) -> Result<DecodedFirstFrame, MediaError> {
    let mut decoded = decode_image_first_frame_premul(bytes)?;
    decoded.first_frame = downscale_decoded_rgba(decoded.first_frame, max_dim);
    Ok(decoded)
}

fn encode_rgba_to_webp(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, MediaError> {
    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);
    let mut webp_bytes = Vec::new();
    let mut encoder = WebPEncoder::new(&mut webp_bytes);
    if has_alpha {
        let mut params = EncoderParams::default();
        params.use_lossy = false;
        encoder.set_params(params);
        encoder
            .encode(rgba, width, height, WebpColorType::Rgba8)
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
    Ok(webp_bytes)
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
    let decoded = if fmt == ImageFormat::Gif {
        let (frame, _) =
            decode_gif_first_frame_straight(bytes, max_upload_dim, max_upload_pixels, false)?;
        frame
    } else {
        decode_raster_straight(bytes, fmt, max_upload_dim, max_upload_pixels)?
    };

    let (width, height, rgba) =
        if target_max_dim > 0 && (decoded.w > target_max_dim || decoded.h > target_max_dim) {
            crate::downscale_rgba_box(&decoded.rgba, decoded.w, decoded.h, target_max_dim)
        } else {
            (decoded.w, decoded.h, decoded.rgba)
        };

    let thumbhash = crate::encode_thumbhash(&rgba, width, height)?;
    let webp_bytes = encode_rgba_to_webp(&rgba, width, height)?;

    Ok(ProcessedImage {
        webp_bytes,
        width,
        height,
        thumbhash,
    })
}

/// Decodes an uploaded user avatar (PNG, JPEG, WebP, JXL, or first frame of GIF), applies EXIF
/// orientation, center-crops to a square, downscales to at most [`AVATAR_MAX_DIM`] using Lanczos3,
/// and encodes as WebP (lossless RGBA when any pixel has alpha < 255, otherwise lossy RGB q=82).
pub fn process_avatar_image(bytes: &[u8]) -> Result<ProcessedAvatar, MediaError> {
    let fmt = detect_image_format(bytes).ok_or(MediaError::InvalidInput)?;
    let decoded = if fmt == ImageFormat::Gif {
        let (frame, _) = decode_gif_first_frame_straight(
            bytes,
            MAX_UPLOAD_IMAGE_DIM,
            MAX_UPLOAD_IMAGE_PIXELS,
            false,
        )?;
        frame
    } else {
        decode_raster_straight(bytes, fmt, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS)?
    };

    let side = decoded.w.min(decoded.h);
    if side == 0 {
        return Err(MediaError::InvalidInput);
    }
    let x = (decoded.w - side) / 2;
    let y = (decoded.h - side) / 2;

    let img =
        RgbaImage::from_raw(decoded.w, decoded.h, decoded.rgba).ok_or(MediaError::DecodeFailed)?;
    let final_img = if side > AVATAR_MAX_DIM {
        let cropped = imageops::crop_imm(&img, x, y, side, side);
        imageops::resize(
            &*cropped,
            AVATAR_MAX_DIM,
            AVATAR_MAX_DIM,
            FilterType::Lanczos3,
        )
    } else if decoded.w == side && decoded.h == side {
        img
    } else {
        imageops::crop_imm(&img, x, y, side, side).to_image()
    };

    let (width, height) = final_img.dimensions();
    let rgba = final_img.into_raw();
    let webp_bytes = encode_rgba_to_webp(&rgba, width, height)?;

    Ok(ProcessedAvatar {
        webp_bytes,
        width,
        height,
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

        assert_eq!(detect_image_format(b"GIF87a123456"), Some(ImageFormat::Gif));
        assert_eq!(detect_image_format(b"GIF89a123456"), Some(ImageFormat::Gif));

        assert_eq!(detect_image_format(&[]), None);
        assert_eq!(detect_image_format(b"GIF88a123456"), None);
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

        let corrupt_gif = b"GIF89a\x04\x00\x04\x00\xFF\x00\x00".to_vec();
        assert!(decode_image_premul(&corrupt_gif, 4096, 16_777_216).is_err());
        assert!(validate_gif_and_thumbhash(&corrupt_gif, 4096, 16_777_216).is_err());
        assert_eq!(
            validate_gif_and_thumbhash(&[], 4096, 16_777_216),
            Err(MediaError::InvalidInput)
        );
    }

    fn encode_test_gif(w: u32, h: u32, frames_spec: &[([u8; 4], u32)]) -> Vec<u8> {
        use image::Frame;
        use image::codecs::gif::GifEncoder;

        let mut out = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut out);
            for &(px, delay_ms) in frames_spec {
                let mut raw = Vec::with_capacity((w * h * 4) as usize);
                for _ in 0..(w * h) {
                    raw.extend_from_slice(&px);
                }
                let img = ImageBuffer::<Rgba<u8>, _>::from_raw(w, h, raw).expect("valid rgba");
                let frame = Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(delay_ms, 1));
                encoder.encode_frame(frame).expect("encode gif frame");
            }
        }
        out
    }

    #[test]
    fn decode_animated_gif_and_validate() {
        let gif = encode_test_gif(6, 4, &[([240, 20, 30, 255], 120), ([20, 220, 40, 255], 0)]);
        assert_eq!(detect_image_format(&gif), Some(ImageFormat::Gif));

        let decoded = decode_image_premul(&gif, 4096, 16_777_216).expect("decode animated gif");
        assert_eq!((decoded.w, decoded.h), (6, 4));
        assert!(decoded.is_animated());
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.frames[0].delay_ms, 120);
        // Delay < 20ms normalizes to 100ms.
        assert_eq!(decoded.frames[1].delay_ms, 100);
        assert_eq!(decoded.rgba, decoded.frames[0].rgba);
        assert_eq!(decoded.approx_bytes(), 3 * (6 * 4 * 4));
        // Frame 0 is reddish, frame 1 is greenish.
        assert!(decoded.frames[0].rgba[0] > 200 && decoded.frames[0].rgba[1] < 50);
        assert!(decoded.frames[1].rgba[1] > 180 && decoded.frames[1].rgba[0] < 50);

        let validated =
            validate_gif_and_thumbhash(&gif, 4096, 16_777_216).expect("validate animated gif");
        assert_eq!(validated.width, 6);
        assert_eq!(validated.height, 4);
        assert_eq!(validated.frame_count, 2);
        assert!(!validated.thumbhash.is_empty());

        // Exceeding max_dim returns TooLarge.
        assert_eq!(
            decode_image_premul(&gif, 4, 16_777_216),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            validate_gif_and_thumbhash(&gif, 4, 16_777_216),
            Err(MediaError::TooLarge)
        );

        // Single-frame GIF stays non-animated with empty `frames`.
        let static_gif = encode_test_gif(4, 4, &[([10, 20, 230, 255], 100)]);
        let static_dec = decode_image_premul(&static_gif, 4096, 16_777_216).expect("static gif");
        assert!(!static_dec.is_animated());
        assert!(static_dec.frames.is_empty());
        assert_eq!(static_dec.approx_bytes(), 4 * 4 * 4);
    }

    /// Fast encoder for a valid solid-color multi-frame GIF89a using minimal LZW over all-zero
    /// palette indices, allowing large-dimension budget tests to run in milliseconds.
    fn encode_solid_zero_gif(w: u16, h: u16, frame_count: usize) -> Vec<u8> {
        let mut lzw_bytes = Vec::new();
        let mut bit_buf: u32 = 0;
        let mut bit_count: u32 = 0;
        let mut push_code = |code: u16, size: u32| {
            bit_buf |= u32::from(code) << bit_count;
            bit_count += size;
            while bit_count >= 8 {
                lzw_bytes.push((bit_buf & 0xFF) as u8);
                bit_buf >>= 8;
                bit_count -= 8;
            }
        };

        let mut rem = usize::from(w) * usize::from(h);
        let mut code_size: u32 = 3;
        let mut next_code: u16 = 6;
        let mut cur_len: usize = 1;
        let mut first_after_clear = true;
        push_code(4, code_size); // Clear

        while rem > 0 {
            let take = rem.min(cur_len);
            let code = if take == 1 { 0 } else { (take + 4) as u16 };
            push_code(code, code_size);
            rem -= take;
            if first_after_clear {
                first_after_clear = false;
            } else {
                next_code += 1;
                if next_code == (1 << code_size) && code_size < 12 {
                    code_size += 1;
                }
            }
            if rem > 0 {
                if next_code >= 4096 {
                    push_code(4, code_size); // Clear
                    code_size = 3;
                    next_code = 6;
                    cur_len = 1;
                    first_after_clear = true;
                } else {
                    cur_len += 1;
                }
            }
        }
        push_code(5, code_size); // EOI
        if bit_count > 0 {
            lzw_bytes.push((bit_buf & 0xFF) as u8);
        }

        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&[0x80, 0x00, 0x00]); // GCT flag, 2 colors
        out.extend_from_slice(&[0x40, 0x80, 0xC0, 0x00, 0x00, 0x00]); // 2-entry palette

        for _ in 0..frame_count {
            // Graphic Control Extension (100ms delay)
            out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
            // Image Descriptor
            out.push(0x2C);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.push(0x00);
            // LZW minimum code size = 2
            out.push(2);
            for chunk in lzw_bytes.chunks(255) {
                out.push(chunk.len() as u8);
                out.extend_from_slice(chunk);
            }
            out.push(0x00); // Block terminator
        }
        out.push(0x3B); // Trailer
        out
    }

    #[test]
    fn gif_header_precheck_rejects_oversized_and_zero_dims() {
        let mut oversized_header = b"GIF89a".to_vec();
        oversized_header.extend_from_slice(&5000u16.to_le_bytes());
        oversized_header.extend_from_slice(&5000u16.to_le_bytes());
        assert_eq!(
            validate_gif_and_thumbhash(&oversized_header, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );
        assert_eq!(
            decode_image_premul(&oversized_header, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );

        let mut pixel_limit_header = b"GIF89a".to_vec();
        pixel_limit_header.extend_from_slice(&2500u16.to_le_bytes());
        pixel_limit_header.extend_from_slice(&2000u16.to_le_bytes());
        assert_eq!(
            validate_gif_and_thumbhash(&pixel_limit_header, 4096, 4_194_304),
            Err(MediaError::TooLarge)
        );

        let mut zero_dim_header = b"GIF89a".to_vec();
        zero_dim_header.extend_from_slice(&0u16.to_le_bytes());
        zero_dim_header.extend_from_slice(&16u16.to_le_bytes());
        assert_eq!(
            validate_gif_and_thumbhash(&zero_dim_header, 4096, 16_777_216),
            Err(MediaError::InvalidInput)
        );
    }

    #[test]
    fn validate_gif_rejects_frame_count_over_limit() {
        let at_limit = encode_solid_zero_gif(1, 1, MAX_GIF_FRAMES);
        let validated =
            validate_gif_and_thumbhash(&at_limit, 4096, 16_777_216).expect("300 frames allowed");
        assert_eq!(validated.frame_count, MAX_GIF_FRAMES);

        let over_limit = encode_solid_zero_gif(1, 1, MAX_GIF_FRAMES + 1);
        assert_eq!(
            validate_gif_and_thumbhash(&over_limit, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );
    }

    #[test]
    fn gif_decoded_bytes_budget_enforced_in_validate_and_decode() {
        // 2560x2048 = 5,242,880 px = 20 MiB per RGBA frame.
        // Client decode caps at MAX_GIF_DECODED_BYTES (48 MiB), so 2 frames + frame-0 clone
        // (60 MiB) falls back to frame 0; server validation allows it under its 256 MiB ceiling.
        let two_large_frames = encode_solid_zero_gif(2560, 2048, 2);
        let validated_two = validate_gif_and_thumbhash(&two_large_frames, 4096, 16_777_216)
            .expect("40 MiB cumulative GIF allowed by validation");
        assert_eq!(validated_two.frame_count, 2);
        let decoded_single =
            decode_image_premul(&two_large_frames, 4096, 16_777_216).expect("fallback to frame 0");
        assert!(!decoded_single.is_animated());
        assert!(decoded_single.approx_bytes() <= MAX_GIF_DECODED_BYTES);

        // 2048x2048 = 4,194,304 px = 16 MiB per RGBA frame.
        // Client decode fits 2 frames: (2 + 1) * 16 MiB = 48 MiB == MAX_GIF_DECODED_BYTES.
        // 3 frames would require 64 MiB > 48 MiB, so decode caps at 2 frames.
        let three_medium_frames = encode_solid_zero_gif(2048, 2048, 3);
        let validated_three = validate_gif_and_thumbhash(&three_medium_frames, 4096, 16_777_216)
            .expect("48 MiB cumulative GIF allowed by validation");
        assert_eq!(validated_three.frame_count, 3);
        let decoded_anim = decode_image_premul(&three_medium_frames, 4096, 16_777_216)
            .expect("decode capped animated gif");
        assert!(decoded_anim.is_animated());
        assert_eq!(decoded_anim.frames.len(), 2);
        assert_eq!(decoded_anim.approx_bytes(), MAX_GIF_DECODED_BYTES);

        // 3072x3072 = 9,437,184 px = 36 MiB per RGBA frame (<= 48 MiB single-frame limit).
        // 8 frames = 288 MiB > MAX_GIF_VALIDATE_DECODED_BYTES (256 MiB) -> rejected.
        let over_validate_budget = encode_solid_zero_gif(3072, 3072, 8);
        assert_eq!(
            validate_gif_and_thumbhash(&over_validate_budget, 4096, 16_777_216),
            Err(MediaError::TooLarge)
        );
    }

    #[test]
    fn validate_gif_accepts_klipy_md_80_frames_and_rejects_bombs() {
        // Legitimate Klipy `md` GIF: 498x498, 80 frames (~75.7 MiB cumulative RGBA > 48 MiB).
        let klipy_md = encode_solid_zero_gif(498, 498, 80);
        let validated = validate_gif_and_thumbhash(&klipy_md, 2560, 4_194_304)
            .expect("legitimate 498x498 80-frame GIF must pass validation");
        assert_eq!((validated.width, validated.height), (498, 498));
        assert_eq!(validated.frame_count, 80);
        assert!(!validated.thumbhash.is_empty());

        // Real GIF bombs remain rejected: over MAX_GIF_FRAMES and oversized header dims.
        let too_many_frames = encode_solid_zero_gif(1, 1, MAX_GIF_FRAMES + 1);
        assert_eq!(
            validate_gif_and_thumbhash(&too_many_frames, 2560, 4_194_304),
            Err(MediaError::TooLarge)
        );

        let mut oversized_header = b"GIF89a".to_vec();
        oversized_header.extend_from_slice(&5000u16.to_le_bytes());
        oversized_header.extend_from_slice(&5000u16.to_le_bytes());
        assert_eq!(
            validate_gif_and_thumbhash(&oversized_header, 2560, 4_194_304),
            Err(MediaError::TooLarge)
        );
    }

    #[test]
    fn process_avatar_image_center_crops_and_downscales() {
        // 400x200 opaque PNG: left/right 100px borders are blue, center 200x200 square is red.
        let (w, h) = (400u32, 200u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if (100..300).contains(&x) {
                    rgba.extend_from_slice(&[230, 30, 20, 255]);
                } else {
                    rgba.extend_from_slice(&[20, 30, 230, 255]);
                }
            }
        }
        let rect_png = encode_png_rgba(w, h, rgba);
        let cropped = process_avatar_image(&rect_png).expect("process 400x200 avatar");
        assert_eq!((cropped.width, cropped.height), (200, 200));
        assert_eq!(
            detect_image_format(&cropped.webp_bytes),
            Some(ImageFormat::WebP)
        );
        assert!(cropped.webp_bytes.windows(4).any(|win| win == b"VP8 "));
        let dec = decode_image_premul(&cropped.webp_bytes, 4096, 16_777_216).expect("decode webp");
        assert_eq!((dec.w, dec.h), (200, 200));
        assert!(!dec.has_alpha);
        // Corners of the cropped square must be red (blue outer margins cropped off).
        assert!(dec.rgba[0] > 180 && dec.rgba[2] < 80);
        let mid = ((100 * dec.w + 100) * 4) as usize;
        assert!(dec.rgba[mid] > 180 && dec.rgba[mid + 2] < 80);

        // 600x400 opaque PNG -> center 400x400 -> downscaled to 256x256.
        let (bw, bh) = (600u32, 400u32);
        let mut big_rgba = Vec::with_capacity((bw * bh * 4) as usize);
        for _y in 0..bh {
            for x in 0..bw {
                if (100..500).contains(&x) {
                    big_rgba.extend_from_slice(&[30, 210, 40, 255]);
                } else {
                    big_rgba.extend_from_slice(&[220, 20, 20, 255]);
                }
            }
        }
        let big_png = encode_png_rgba(bw, bh, big_rgba);
        let downscaled = process_avatar_image(&big_png).expect("process 600x400 avatar");
        assert_eq!(
            (downscaled.width, downscaled.height),
            (AVATAR_MAX_DIM, AVATAR_MAX_DIM)
        );
        assert_eq!(
            detect_image_format(&downscaled.webp_bytes),
            Some(ImageFormat::WebP)
        );
        let dec_big =
            decode_image_premul(&downscaled.webp_bytes, 4096, 16_777_216).expect("decode 256 webp");
        assert_eq!((dec_big.w, dec_big.h), (AVATAR_MAX_DIM, AVATAR_MAX_DIM));
        let center = ((128 * dec_big.w + 128) * 4) as usize;
        assert!(dec_big.rgba[center + 1] > 160 && dec_big.rgba[center] < 80);
    }

    #[test]
    fn process_avatar_image_preserves_alpha_exif_and_gif_first_frame() {
        // Transparent 300x200 PNG -> 200x200 lossless WebP preserving alpha.
        let (w, h) = (300u32, 200u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    rgba.extend_from_slice(&[40, 220, 240, 128]);
                }
            }
        }
        let alpha_png = encode_png_rgba(w, h, rgba);
        let out_alpha = process_avatar_image(&alpha_png).expect("process alpha avatar");
        assert_eq!((out_alpha.width, out_alpha.height), (200, 200));
        assert!(out_alpha.webp_bytes.windows(4).any(|win| win == b"VP8L"));
        let dec_alpha =
            decode_image_premul(&out_alpha.webp_bytes, 4096, 16_777_216).expect("decode alpha");
        assert!(dec_alpha.has_alpha);
        assert_eq!(dec_alpha.rgba[3], 0);
        let right_mid = ((100 * dec_alpha.w + 150) * 4) as usize;
        assert_eq!(dec_alpha.rgba[right_mid + 3], 128);

        // EXIF orientation 6 on 64x32 JPEG (top half after 90 CW = original left red strip).
        let (jw, jh) = (64u32, 32u32);
        let mut rgb = Vec::with_capacity((jw * jh * 3) as usize);
        for _y in 0..jh {
            for x in 0..jw {
                if x < jw / 2 {
                    rgb.extend_from_slice(&[230, 20, 20]);
                } else {
                    rgb.extend_from_slice(&[20, 40, 230]);
                }
            }
        }
        let oriented_jpeg = inject_jpeg_exif_orientation(&encode_jpeg_rgb(jw, jh, rgb), 6);
        let out_exif = process_avatar_image(&oriented_jpeg).expect("process exif avatar");
        assert_eq!((out_exif.width, out_exif.height), (32, 32));
        assert!(!out_exif.webp_bytes.windows(4).any(|win| win == b"EXIF"));
        let dec_exif =
            decode_image_premul(&out_exif.webp_bytes, 4096, 16_777_216).expect("decode exif webp");
        // After 90 CW: 32x64 (y=0..32 red, y=32..64 blue); center crop y=16..48 -> top red, bottom blue.
        let top_px = ((4 * dec_exif.w + 16) * 4) as usize;
        let bot_px = ((28 * dec_exif.w + 16) * 4) as usize;
        assert!(dec_exif.rgba[top_px] > 180 && dec_exif.rgba[top_px + 2] < 80);
        assert!(dec_exif.rgba[bot_px + 2] > 180 && dec_exif.rgba[bot_px] < 80);

        // 2-frame rectangular 40x20 animated GIF -> 1st frame (red) cropped to 20x20 WebP.
        let anim_gif = encode_test_gif(
            40,
            20,
            &[([240, 20, 30, 255], 100), ([20, 220, 40, 255], 100)],
        );
        let out_gif = process_avatar_image(&anim_gif).expect("process gif avatar");
        assert_eq!((out_gif.width, out_gif.height), (20, 20));
        assert_eq!(
            detect_image_format(&out_gif.webp_bytes),
            Some(ImageFormat::WebP)
        );
        let dec_gif =
            decode_image_premul(&out_gif.webp_bytes, 4096, 16_777_216).expect("decode gif webp");
        assert_eq!((dec_gif.w, dec_gif.h), (20, 20));
        assert!(dec_gif.rgba[0] > 180 && dec_gif.rgba[1] < 80);
    }

    #[test]
    fn process_avatar_image_rejects_invalid_and_oversized() {
        assert_eq!(process_avatar_image(&[]), Err(MediaError::InvalidInput));
        assert_eq!(
            process_avatar_image(b"not an image"),
            Err(MediaError::InvalidInput)
        );

        let mut truncated_png = PNG_MAGIC.to_vec();
        truncated_png.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', 0xFF]);
        assert!(process_avatar_image(&truncated_png).is_err());

        let zero_png = craft_png_header_only(0, 0);
        assert!(process_avatar_image(&zero_png).is_err());

        let mut zero_gif = b"GIF89a".to_vec();
        zero_gif.extend_from_slice(&0u16.to_le_bytes());
        zero_gif.extend_from_slice(&16u16.to_le_bytes());
        assert_eq!(
            process_avatar_image(&zero_gif),
            Err(MediaError::InvalidInput)
        );

        let huge_dim_png = craft_png_header_only(MAX_UPLOAD_IMAGE_DIM + 1, 64);
        assert_eq!(
            process_avatar_image(&huge_dim_png),
            Err(MediaError::TooLarge)
        );

        // 10_000 x 6_000 = 60_000_000 > MAX_UPLOAD_IMAGE_PIXELS (50_000_000).
        let huge_pixels_png = craft_png_header_only(10_000, 6_000);
        assert_eq!(
            process_avatar_image(&huge_pixels_png),
            Err(MediaError::TooLarge)
        );

        let mut huge_gif = b"GIF89a".to_vec();
        huge_gif.extend_from_slice(&5000u16.to_le_bytes());
        huge_gif.extend_from_slice(&5000u16.to_le_bytes());
        assert_eq!(process_avatar_image(&huge_gif), Err(MediaError::TooLarge));
    }

    #[test]
    fn decode_image_first_frame_premul_gif_and_static() {
        // 2-frame GIF: animated flag set, only frame 0 retained in memory.
        let anim_gif =
            encode_test_gif(6, 4, &[([240, 20, 30, 255], 120), ([20, 220, 40, 255], 80)]);
        let anim = decode_image_first_frame_premul(&anim_gif).expect("decode anim gif first frame");
        assert!(anim.is_animated);
        assert!(anim.first_frame.frames.is_empty());
        assert!(!anim.first_frame.is_animated());
        assert_eq!((anim.first_frame.w, anim.first_frame.h), (6, 4));
        assert_eq!(anim.first_frame.approx_bytes(), 6 * 4 * 4);
        assert!(anim.first_frame.rgba[0] > 200 && anim.first_frame.rgba[1] < 50);

        // 1-frame GIF: not animated.
        let single_gif = encode_test_gif(4, 4, &[([10, 20, 230, 255], 100)]);
        let single =
            decode_image_first_frame_premul(&single_gif).expect("decode single gif first frame");
        assert!(!single.is_animated);
        assert!(single.first_frame.frames.is_empty());
        assert_eq!((single.first_frame.w, single.first_frame.h), (4, 4));
        assert!(single.first_frame.rgba[2] > 200 && single.first_frame.rgba[0] < 50);

        // Static semi-transparent PNG: not animated, premultiplied RGBA.
        let (w, h) = (12u32, 8u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[200, 100, 50, 128]);
        }
        let png = encode_png_rgba(w, h, rgba);
        let dec_png = decode_image_first_frame_premul(&png).expect("decode png first frame");
        assert!(!dec_png.is_animated);
        assert!(dec_png.first_frame.frames.is_empty());
        assert_eq!((dec_png.first_frame.w, dec_png.first_frame.h), (w, h));
        assert!(dec_png.first_frame.has_alpha);
        assert!((dec_png.first_frame.rgba[0] as i32 - 100).abs() <= 1);
        assert_eq!(dec_png.first_frame.rgba[3], 128);

        // Negative cases and explicit limits.
        assert_eq!(
            decode_image_first_frame_premul(&[]),
            Err(MediaError::InvalidInput)
        );
        assert_eq!(
            decode_image_first_frame_premul(b"garbage bytes"),
            Err(MediaError::InvalidInput)
        );
        let corrupt_gif = b"GIF89a\x04\x00\x04\x00\xFF\x00\x00";
        assert!(decode_image_first_frame_premul(corrupt_gif).is_err());
        assert_eq!(
            decode_image_first_frame_premul_with_limits(&anim_gif, 4, 16_777_216),
            Err(MediaError::TooLarge)
        );
    }
}
