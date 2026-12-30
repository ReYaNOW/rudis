use jxl::api::{AlphaMode, Event, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer, JxlPixelFormat};

use crate::{DecodedRgba, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, MediaError};

const CODESTREAM_MAGIC: [u8; 2] = [0xFF, 0x0A];
const CONTAINER_MAGIC: [u8; 12] = [
    0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
];

/// Returns `true` if `data` starts with a JPEG XL bare codestream or container signature.
pub fn is_jxl_magic(data: &[u8]) -> bool {
    data.starts_with(&CODESTREAM_MAGIC) || data.starts_with(&CONTAINER_MAGIC)
}

/// Decodes a full or partial JPEG XL buffer into premultiplied RGBA, downscaling to `max_px` if > 0.
pub fn decode_jxl_premul(data: &[u8], max_px: u32) -> Result<DecodedRgba, MediaError> {
    decode_jxl_inner(data, max_px, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, true)
}

/// Decodes a full or partial JPEG XL buffer into straight RGBA, downscaling to `max_px` if > 0.
pub fn decode_jxl_straight(data: &[u8], max_px: u32) -> Result<DecodedRgba, MediaError> {
    decode_jxl_inner(data, max_px, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, false)
}

/// Decodes a full or partial JPEG XL buffer into straight RGBA enforcing caller-supplied
/// dimension and pixel-count limits (`max_dim`, `max_pixels`) before allocating output buffers.
pub fn decode_jxl_straight_with_limits(
    data: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    decode_jxl_inner(data, 0, max_dim, max_pixels, false)
}

pub(crate) fn decode_jxl_premul_with_limits(
    data: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<DecodedRgba, MediaError> {
    decode_jxl_inner(data, 0, max_dim, max_pixels, true)
}

fn map_jxl_err(err: jxl::error::Error) -> MediaError {
    match err {
        jxl::error::Error::ImageSizeTooLarge(_, _)
        | jxl::error::Error::ImageDimensionTooLarge(_)
        | jxl::error::Error::ImageOutOfMemory(_, _)
        | jxl::error::Error::OutOfMemory(_)
        | jxl::error::Error::LevelLimitExceeded { .. } => MediaError::TooLarge,
        jxl::error::Error::InvalidSignature => MediaError::InvalidInput,
        _ => MediaError::DecodeFailed,
    }
}

fn decode_jxl_inner(
    data: &[u8],
    max_px: u32,
    max_dim: u32,
    max_pixels: u64,
    premul: bool,
) -> Result<DecodedRgba, MediaError> {
    if data.is_empty() || !is_jxl_magic(data) {
        return Err(MediaError::InvalidInput);
    }
    if max_dim == 0 || max_pixels == 0 {
        return Err(MediaError::TooLarge);
    }

    let mut options = JxlDecoderOptions::default();
    options.adjust_orientation = true;
    options.alpha_mode = AlphaMode::Unpremultiplied;
    // Allow up to `max_pixels * 8` samples (covers RGBA + up to 4 extra channels),
    // while bounding internal decoder allocations on decompression bombs before BasicInfo.
    let max_pixels_usize = usize::try_from(max_pixels).unwrap_or(usize::MAX);
    options.sample_limit = Some(max_pixels_usize.saturating_mul(8).saturating_add(1));

    let mut decoder = JxlDecoder::new(options);
    let mut input: &[u8] = data;
    let mut dims: Option<(usize, usize)> = None;
    let mut rgba: Vec<u8> = Vec::new();
    let mut have_frame_header = false;
    let mut rendered = false;

    loop {
        let before = input.len();
        let event = if have_frame_header {
            let (w, h) = dims.ok_or(MediaError::DecodeFailed)?;
            let mut out = [JxlOutputBuffer::new(&mut rgba, h, w * 4)];
            decoder
                .process(&mut input, Some(&mut out), None)
                .map_err(map_jxl_err)?
        } else {
            decoder
                .process(&mut input, None, None)
                .map_err(map_jxl_err)?
        };

        match event {
            Event::BasicInfo => {
                let info = decoder.basic_info().ok_or(MediaError::DecodeFailed)?;
                let (w, h) = info.size;
                if w == 0 || h == 0 {
                    return Err(MediaError::InvalidInput);
                }
                if w > max_dim as usize
                    || h > max_dim as usize
                    || (w as u64).saturating_mul(h as u64) > max_pixels
                {
                    return Err(MediaError::TooLarge);
                }
                let num_ec = info.extra_channels.len();
                decoder
                    .set_pixel_format(JxlPixelFormat::rgba8(num_ec))
                    .map_err(map_jxl_err)?;
                let byte_len = w
                    .checked_mul(h)
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(MediaError::TooLarge)?;
                rgba = vec![0u8; byte_len];
                dims = Some((w, h));
            }
            Event::FrameHeader => {
                have_frame_header = true;
            }
            Event::FrameComplete { .. } => {
                if have_frame_header {
                    rendered = true;
                    break;
                }
            }
            Event::Complete => {
                if have_frame_header {
                    rendered = true;
                }
                break;
            }
            Event::NeedMoreInput { .. } => {
                if input.len() < before && !input.is_empty() {
                    continue;
                }
                if have_frame_header {
                    let (w, h) = dims.ok_or(MediaError::DecodeFailed)?;
                    let mut out = [JxlOutputBuffer::new(&mut rgba, h, w * 4)];
                    let flushed = decoder.flush_pixels(&mut out, None).map_err(map_jxl_err)?;
                    if flushed {
                        rendered = true;
                        break;
                    }
                }
                return Err(MediaError::DecodeFailed);
            }
        }
    }

    if !rendered {
        return Err(MediaError::DecodeFailed);
    }

    let (w, h) = dims.ok_or(MediaError::DecodeFailed)?;
    let (w, h) = (w as u32, h as u32);
    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);

    let (w, h, mut rgba) = if max_px > 0 && (w > max_px || h > max_px) {
        crate::downscale_rgba_box(&rgba, w, h, max_px)
    } else {
        (w, h, rgba)
    };

    if premul {
        crate::straight_to_premul_in_place(&mut rgba);
    }

    Ok(DecodedRgba {
        w,
        h,
        has_alpha,
        rgba,
        frames: Vec::new(),
    })
}

/// Finds the smallest verified progressive preview prefix length for a JPEG XL codestream.
///
/// - Files `<= 16 KiB` return `Some(jxl.len())`.
/// - Otherwise TOC section boundaries are extracted via `jxl-oxide` and verified against
///   `decode_jxl_premul`; if no verified prefix fits within `70%` of `jxl.len()`, returns
///   `Some(jxl.len())`.
#[cfg(feature = "toc")]
pub fn find_preview_prefix(jxl: &[u8]) -> Option<usize> {
    const SMALL_FILE_THRESHOLD: usize = 16 * 1024;

    if jxl.is_empty() || !is_jxl_magic(jxl) {
        return None;
    }
    if jxl.len() <= SMALL_FILE_THRESHOLD {
        return Some(jxl.len());
    }

    let max_preview = (jxl.len() * 70) / 100;
    let Ok(image) = jxl_oxide::JxlImage::builder().read(std::io::Cursor::new(jxl)) else {
        return decode_jxl_premul(jxl, 64).ok().map(|_| jxl.len());
    };

    let mut candidates: Vec<usize> = Vec::new();
    let num_frames = image.num_loaded_frames();
    for i in 0..num_frames {
        let Some(frame_off) = image.frame_offset(i) else {
            continue;
        };
        if i > 0 && frame_off > 0 && frame_off <= max_preview {
            candidates.push(frame_off);
        }
        let Some(frame) = image.frame(i) else {
            continue;
        };

        let mut lf_end = 0usize;
        let mut pass0_end = 0usize;
        let mut pass1_end = 0usize;

        for group in frame.toc().iter_bitstream_order() {
            let end = frame_off
                .saturating_add(group.offset)
                .saturating_add(group.size as usize);
            let kind = format!("{:?}", group.kind);
            if kind == "LfGlobal" || kind.starts_with("LfGroup(") {
                lf_end = lf_end.max(end);
            } else if kind == "HfGlobal" || kind.starts_with("GroupPass { pass_idx: 0,") {
                pass0_end = pass0_end.max(end);
            } else if kind.starts_with("GroupPass { pass_idx: 1,") {
                pass1_end = pass1_end.max(end);
            }
        }

        for end in [lf_end, pass0_end, pass1_end] {
            if end > 0 && end <= max_preview {
                candidates.push(end);
            }
        }
    }

    candidates.sort_unstable();
    candidates.dedup();

    for cand in candidates {
        if let Ok(dec) = decode_jxl_premul(&jxl[..cand], 64)
            && dec.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0)
        {
            return Some(cand);
        }
    }

    Some(jxl.len())
}
