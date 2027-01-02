//! Android emoji rasterizer combining vendored sprite sheet and JNI `EmojiBridge` fallback.

use rudis_text::{BitmapEmojiRaster, EmojiBitmap, EmojiRaster};

/// 20-byte little-endian header: `(w, h, baseline, advance_bits, elapsed_ns)`.
const BRIDGE_HEADER_BYTES: usize = 20;
/// Upper bound on rasterized emoji bitmap width or height in pixels.
pub const MAX_EMOJI_DIMENSION: u32 = 512;

/// Fallback rasterizer closure returning the raw 20-byte header + premultiplied RGBA payload
/// from `dev.rudis.app.EmojiBridge.raster(cluster, sizePx)`.
pub type EmojiBridgeFallback = Box<dyn FnMut(&str, u32) -> Option<Vec<u8>> + Send>;

/// [`EmojiRaster`] implementation for Android: tries [`BitmapEmojiRaster::bundled_only`] first
/// and falls back to Android's `Canvas`/`Paint` via `EmojiBridge.raster`.
pub struct AndroidEmojiRaster {
    bundled: BitmapEmojiRaster,
    fallback: EmojiBridgeFallback,
}

impl AndroidEmojiRaster {
    /// Creates an [`AndroidEmojiRaster`] with an explicit fallback closure (used in tests and JNI).
    #[must_use]
    pub fn with_fallback<F>(fallback: F) -> Self
    where
        F: FnMut(&str, u32) -> Option<Vec<u8>> + Send + 'static,
    {
        Self {
            bundled: BitmapEmojiRaster::bundled_only(),
            fallback: Box::new(fallback),
        }
    }

    /// Creates an [`AndroidEmojiRaster`] backed by `dev.rudis.app.EmojiBridge.raster` over JNI.
    #[cfg(target_os = "android")]
    #[must_use]
    pub fn new_android() -> Self {
        Self::with_fallback(crate::jni_entry::raster_emoji_via_jni)
    }

    /// Parses the 20-byte little-endian header `(w, h, baseline, advance_bits, elapsed_ns)` +
    /// premultiplied RGBA payload produced by `EmojiBridge.raster`.
    ///
    /// `baseline`, `advance_bits`, and `elapsed_ns` are ignored. Returns `None` on empty,
    /// truncated, zero-sized, overflowing, oversized, or length-mismatched payloads.
    #[must_use]
    pub fn parse_bridge_bytes(bytes: &[u8]) -> Option<EmojiBitmap> {
        if bytes.len() < BRIDGE_HEADER_BYTES {
            return None;
        }
        let w = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let h = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if w == 0 || h == 0 || w > MAX_EMOJI_DIMENSION || h > MAX_EMOJI_DIMENSION {
            return None;
        }
        let rgba_len = w
            .checked_mul(h)
            .and_then(|px| px.checked_mul(4))
            .and_then(|n| usize::try_from(n).ok())?;
        let expected_len = BRIDGE_HEADER_BYTES.checked_add(rgba_len)?;
        if bytes.len() != expected_len {
            return None;
        }
        Some(EmojiBitmap {
            w,
            h,
            rgba_premul: bytes[BRIDGE_HEADER_BYTES..].to_vec(),
        })
    }
}

impl EmojiRaster for AndroidEmojiRaster {
    fn raster(&mut self, cluster: &str, size_px: u32) -> Option<EmojiBitmap> {
        if cluster.is_empty() || size_px == 0 {
            return None;
        }
        if let Some(bundled) = self.bundled.raster(cluster, size_px) {
            return Some(bundled);
        }
        let raw = (self.fallback)(cluster, size_px)?;
        Self::parse_bridge_bytes(&raw)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rudis_text::EmojiRaster;

    use super::AndroidEmojiRaster;

    fn make_bridge_payload(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + rgba.len());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&12_i32.to_le_bytes()); // baseline (ignored)
        out.extend_from_slice(&(w as f32).to_bits().to_le_bytes()); // advance_bits (ignored)
        out.extend_from_slice(&1234_i32.to_le_bytes()); // elapsed_ns (ignored)
        out.extend_from_slice(rgba);
        out
    }

    #[test]
    fn test_android_emoji_raster_uses_bundled_first_and_fallback_closure_on_miss() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);

        let mut raster = AndroidEmojiRaster::with_fallback(move |cluster, size_px| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            if cluster == "\u{1F9A5}" && size_px == 32 {
                Some(make_bridge_payload(2, 2, &[255; 16]))
            } else {
                None
            }
        });

        // Bundled emoji (👍) must be served from the vendored sprite sheet without calling fallback.
        let bundled = raster.raster("\u{1F44D}", 32);
        assert!(bundled.is_some(), "bundled emoji must rasterize");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "bundled emoji must not invoke fallback bridge"
        );

        // Unbundled emoji (🦥 U+1F9A5) must invoke the fallback closure and decode its payload.
        let fallback_bmp = raster.raster("\u{1F9A5}", 32);
        let bmp = fallback_bmp.expect("fallback emoji must decode");
        assert_eq!(bmp.w, 2);
        assert_eq!(bmp.h, 2);
        assert_eq!(bmp.rgba_premul, vec![255; 16]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_android_emoji_raster_handles_empty_or_malformed_bridge_bytes_without_panic() {
        // Empty slice.
        assert!(AndroidEmojiRaster::parse_bridge_bytes(&[]).is_none());

        // Shorter than 20-byte header.
        assert!(AndroidEmojiRaster::parse_bridge_bytes(&[0u8; 19]).is_none());

        // w = 0 or h = 0.
        assert!(AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(0, 4, &[])).is_none());
        assert!(AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(4, 0, &[])).is_none());

        // Overflowing dimensions (u32::MAX * u32::MAX * 4).
        assert!(
            AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(u32::MAX, u32::MAX, &[]))
                .is_none()
        );
        assert!(
            AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(u32::MAX, 2, &[0u8; 8]))
                .is_none()
        );

        // Mismatched RGBA length (too short and too long).
        assert!(
            AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(2, 2, &[0u8; 12]))
                .is_none()
        );
        assert!(
            AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(2, 2, &[0u8; 20]))
                .is_none()
        );

        // Excessive dimensions above reasonable upper bound.
        assert!(
            AndroidEmojiRaster::parse_bridge_bytes(&make_bridge_payload(2048, 2048, &[])).is_none()
        );

        // Via raster() with malformed fallback output: must return None cleanly.
        let mut raster = AndroidEmojiRaster::with_fallback(|_, _| Some(vec![1, 2, 3]));
        assert!(raster.raster("\u{1F9A5}", 32).is_none());
    }
}
