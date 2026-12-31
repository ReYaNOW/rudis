//! Pure-Rust media codecs: ThumbHash, progressive JXL, and PNG/JPEG/WebP.

mod jxl;
mod raster;
mod thumbhash;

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
pub use jxl::{
    decode_jxl_premul, decode_jxl_straight, decode_jxl_straight_with_limits, is_jxl_magic,
};
pub use raster::{
    AVATAR_MAX_DIM, DecodedFirstFrame, ImageFormat, MAX_GIF_DECODED_BYTES, MAX_GIF_FRAMES,
    ProcessedAvatar, ProcessedImage, ValidatedGif, decode_image_first_frame_premul,
    decode_image_first_frame_premul_with_limits, decode_image_premul, detect_image_format,
    process_avatar_image, transcode_to_webp, validate_gif_and_thumbhash,
};
pub use thumbhash::{decode_thumbhash_premul, encode_thumbhash};

pub(crate) fn straight_to_premul_in_place(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u16;
        p[0] = ((p[0] as u16 * a + 127) / 255) as u8;
        p[1] = ((p[1] as u16 * a + 127) / 255) as u8;
        p[2] = ((p[2] as u16 * a + 127) / 255) as u8;
    }
}

pub(crate) fn downscale_rgba_box(src: &[u8], sw: u32, sh: u32, max_px: u32) -> (u32, u32, Vec<u8>) {
    if max_px == 0 || (sw <= max_px && sh <= max_px) {
        return (sw, sh, src.to_vec());
    }
    let (dw, dh) = if sw >= sh {
        let dh = ((sh as u64 * max_px as u64 + sw as u64 / 2) / sw as u64).max(1) as u32;
        (max_px, dh)
    } else {
        let dw = ((sw as u64 * max_px as u64 + sh as u64 / 2) / sh as u64).max(1) as u32;
        (dw, max_px)
    };

    let mut dst = vec![0u8; (dw as usize) * (dh as usize) * 4];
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
                    acc[0] += src[off] as u64;
                    acc[1] += src[off + 1] as u64;
                    acc[2] += src[off + 2] as u64;
                    acc[3] += src[off + 3] as u64;
                    count += 1;
                }
            }

            let out = ((dy as usize) * (dw as usize) + (dx as usize)) * 4;
            let half = count / 2;
            dst[out] = ((acc[0] + half) / count) as u8;
            dst[out + 1] = ((acc[1] + half) / count) as u8;
            dst[out + 2] = ((acc[2] + half) / count) as u8;
            dst[out + 3] = ((acc[3] + half) / count) as u8;
        }
    }
    (dw, dh, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(ext: &str) -> std::path::PathBuf {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "rudis-media-test-{}-{}.{ext}",
            std::process::id(),
            id
        ))
    }

    fn write_ppm(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        out.extend_from_slice(rgb);
        out
    }

    fn write_pam_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out =
            format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n")
                .into_bytes();
        out.extend_from_slice(rgba);
        out
    }

    fn encode_with_cjxl(
        input_bytes: &[u8],
        input_ext: &str,
        extra_args: &[&str],
    ) -> Option<Vec<u8>> {
        let in_path = temp_path(input_ext);
        let out_path = temp_path("jxl");
        std::fs::write(&in_path, input_bytes).expect("write temp input");
        let mut cmd = Command::new("cjxl");
        cmd.args(extra_args).arg(&in_path).arg(&out_path);
        let status = match rudis_platform::run_command_output(
            &mut cmd,
            std::time::Duration::from_secs(30),
        ) {
            Ok(output) => output.status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&in_path);
                eprintln!("skipping test: cjxl binary not found in PATH");
                return None;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&in_path);
                panic!("run cjxl: {e}");
            }
        };
        let _ = std::fs::remove_file(&in_path);
        assert!(status.success(), "cjxl failed with {status}");
        let jxl = std::fs::read(&out_path).expect("read jxl output");
        let _ = std::fs::remove_file(&out_path);
        Some(jxl)
    }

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

    fn adler32(data: &[u8]) -> u32 {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in data {
            s1 = (s1 + b as u32) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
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

    /// Minimal uncompressed RGB PNG with an optional EXIF orientation tag (1..=8).
    fn write_png_rgb_with_orientation(
        w: u32,
        h: u32,
        rgb: &[u8],
        orientation: Option<u16>,
    ) -> Vec<u8> {
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(2); // color type RGB
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));

        if let Some(orient) = orientation {
            let mut exif = Vec::new();
            exif.extend_from_slice(b"II"); // little-endian TIFF
            exif.extend_from_slice(&42u16.to_le_bytes());
            exif.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
            exif.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
            exif.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
            exif.extend_from_slice(&3u16.to_le_bytes()); // SHORT
            exif.extend_from_slice(&1u32.to_le_bytes()); // count = 1
            exif.extend_from_slice(&orient.to_le_bytes());
            exif.extend_from_slice(&0u16.to_le_bytes());
            exif.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
            out.extend_from_slice(&png_chunk(b"eXIf", &exif));
        }

        // Raw scanlines (filter byte 0 + RGB row)
        let row_bytes = (w as usize) * 3;
        let mut raw = Vec::with_capacity((row_bytes + 1) * (h as usize));
        for y in 0..h as usize {
            raw.push(0);
            raw.extend_from_slice(&rgb[y * row_bytes..(y + 1) * row_bytes]);
        }

        // Zlib wrapper with stored (uncompressed) deflate blocks
        let mut zlib = vec![0x78, 0x01];
        let mut pos = 0;
        while pos < raw.len() {
            let chunk_len = (raw.len() - pos).min(65535);
            let is_last = pos + chunk_len == raw.len();
            zlib.push(if is_last { 0x01 } else { 0x00 });
            let len16 = chunk_len as u16;
            zlib.extend_from_slice(&len16.to_le_bytes());
            zlib.extend_from_slice(&(!len16).to_le_bytes());
            zlib.extend_from_slice(&raw[pos..pos + chunk_len]);
            pos += chunk_len;
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
        out.extend_from_slice(&png_chunk(b"IDAT", &zlib));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    /// Build a minimal bare JXL codestream header with arbitrary width/height (<= 8192).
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
        // Negative cases for find_preview_prefix (do not require cjxl)
        assert_eq!(find_preview_prefix(&[]), None);
        assert_eq!(find_preview_prefix(b"not a jxl"), None);

        // Generate a textured 640x480 RGB image so cjxl output is > 16 KiB and exercises TOC prefix.
        let (w, h) = (640u32, 480u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        let mut state = 0x1234_5678u32;
        for y in 0..h {
            for x in 0..w {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = (state >> 24) as u8;
                let r = ((x * 255 / w) as u8).saturating_add(noise / 3);
                let g = ((y * 255 / h) as u8).saturating_add((noise >> 1) / 3);
                let b = (((x ^ y) & 0xFF) as u8).saturating_add(noise / 4);
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        let ppm = write_ppm(w, h, &rgb);
        let Some(jxl) = encode_with_cjxl(
            &ppm,
            "ppm",
            &[
                "-d",
                "1.5",
                "-e",
                "5",
                "--progressive_ac",
                "--progressive_dc=1",
                "--container=0",
            ],
        ) else {
            return;
        };
        assert!(is_jxl_magic(&jxl));
        assert!(
            jxl.len() > 16 * 1024,
            "expected cjxl output > 16 KiB to exercise partial TOC prefix, got {} bytes",
            jxl.len()
        );

        let prefix = find_preview_prefix(&jxl).expect("find_preview_prefix");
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

        let full = decode_jxl_premul(&jxl, 1600).expect("decode full jxl");
        assert_eq!((full.w, full.h), (w, h));
        assert_eq!(full.rgba.len(), (w * h * 4) as usize);
        assert!(!full.has_alpha);
    }

    #[test]
    fn jxl_orientation_transforms_dimensions() {
        let (w, h) = (64u32, 32u32);
        let mut rgb = vec![20u8; (w * h * 3) as usize];
        // Paint top-left 16x16 block bright red so we can verify 90° CW rotation moves it to top-right.
        for y in 0..16usize {
            for x in 0..16usize {
                let idx = (y * w as usize + x) * 3;
                rgb[idx] = 240;
                rgb[idx + 1] = 10;
                rgb[idx + 2] = 10;
            }
        }
        let png = write_png_rgb_with_orientation(w, h, &rgb, Some(6));
        let Some(jxl) = encode_with_cjxl(&png, "png", &["-d", "0.5", "-e", "3", "--container=0"])
        else {
            return;
        };

        let decoded = decode_jxl_premul(&jxl, 1600).expect("decode oriented jxl");
        assert_eq!((decoded.w, decoded.h), (32, 64), "orientation 6 swaps w/h");
        // Top-right corner (x=28, y=4) should be red after 90° CW rotation.
        let tr = ((4 * decoded.w + 28) * 4) as usize;
        assert!(
            decoded.rgba[tr] > 180 && decoded.rgba[tr + 1] < 80,
            "expected red at top-right after 90° CW, got {:?}",
            &decoded.rgba[tr..tr + 4]
        );
    }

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

    #[test]
    fn jxl_straight_vs_premul_and_has_alpha() {
        let (w, h) = (64u32, 48u32);
        // 1. Opaque RGB image -> has_alpha == false
        let rgb = vec![120u8; (w * h * 3) as usize];
        let ppm = write_ppm(w, h, &rgb);
        let Some(jxl_opaque) =
            encode_with_cjxl(&ppm, "ppm", &["-d", "0.5", "-e", "3", "--container=0"])
        else {
            return;
        };

        let straight_op = decode_jxl_straight(&jxl_opaque, 1600).expect("opaque straight");
        let premul_op = decode_jxl_premul(&jxl_opaque, 1600).expect("opaque premul");
        assert!(!straight_op.has_alpha);
        assert!(!premul_op.has_alpha);
        assert_eq!(straight_op.rgba, premul_op.rgba);

        // 2. Semi-transparent RGBA image -> has_alpha == true and straight != premul
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[240, 80, 40, 128]);
        }
        let pam = write_pam_rgba(w, h, &rgba);
        let Some(jxl_alpha) =
            encode_with_cjxl(&pam, "pam", &["-d", "0.0", "-e", "3", "--container=0"])
        else {
            return;
        };

        let straight = decode_jxl_straight(&jxl_alpha, 1600).expect("alpha straight");
        let premul = decode_jxl_premul(&jxl_alpha, 1600).expect("alpha premul");
        assert!(straight.has_alpha);
        assert!(premul.has_alpha);

        // Center pixel in straight RGBA should be near (240, 80, 40, 128), so r > a.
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
}
