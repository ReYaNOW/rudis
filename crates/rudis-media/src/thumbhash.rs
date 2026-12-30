use crate::{DecodedRgba, MediaError};

const MAX_THUMBHASH_DIM: u32 = 100;

/// Encodes straight RGBA pixels into a compact ThumbHash (downscaling to <= 100x100 if needed).
pub fn encode_thumbhash(rgba_straight: &[u8], w: u32, h: u32) -> Result<Vec<u8>, MediaError> {
    if w == 0 || h == 0 {
        return Err(MediaError::InvalidInput);
    }
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(MediaError::InvalidInput)?;
    if rgba_straight.len() != expected {
        return Err(MediaError::InvalidInput);
    }

    if w > MAX_THUMBHASH_DIM || h > MAX_THUMBHASH_DIM {
        let (dw, dh, scaled) = crate::downscale_rgba_box(rgba_straight, w, h, MAX_THUMBHASH_DIM);
        Ok(thumbhash::rgba_to_thumb_hash(
            dw as usize,
            dh as usize,
            &scaled,
        ))
    } else {
        Ok(thumbhash::rgba_to_thumb_hash(
            w as usize,
            h as usize,
            rgba_straight,
        ))
    }
}

/// Decodes a ThumbHash into premultiplied RGBA pixels.
pub fn decode_thumbhash_premul(hash: &[u8]) -> Result<DecodedRgba, MediaError> {
    if hash.len() < 5 {
        return Err(MediaError::InvalidInput);
    }
    // `thumbhash` derives aspect ratio from `l_min = hash[3] & 7`; 0 would divide by zero / yield 0 dim.
    if (hash[3] & 7) == 0 {
        return Err(MediaError::InvalidInput);
    }

    let (w, h, mut rgba) =
        thumbhash::thumb_hash_to_rgba(hash).map_err(|()| MediaError::DecodeFailed)?;
    let expected = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or(MediaError::DecodeFailed)?;
    if w == 0 || h == 0 || rgba.len() != expected {
        return Err(MediaError::DecodeFailed);
    }

    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255);
    crate::straight_to_premul_in_place(&mut rgba);

    Ok(DecodedRgba {
        w: w as u32,
        h: h as u32,
        has_alpha,
        rgba,
        frames: Vec::new(),
    })
}
