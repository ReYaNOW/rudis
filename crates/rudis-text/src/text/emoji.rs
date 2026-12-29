//! Emoji cluster detection and the platform rasterizer hook.
//!
//! An emoji cluster is what a platform rasterizer draws as one image: a base
//! with emoji presentation (or any base followed by VS16), extended by VS16,
//! keycap, skin tone modifiers, tag characters and ZWJ + next character; or a
//! pair of regional indicators (a flag).
//!
//! The layout asks [`EmojiRaster::raster`] once per (cluster, size) and draws
//! the result as one RGBA texture; no text font is involved.

const VS15: char = '\u{FE0E}';
const VS16: char = '\u{FE0F}';
const ZWJ: char = '\u{200D}';
const KEYCAP: char = '\u{20E3}';

/// Premultiplied RGBA image of one emoji cluster, `w * h * 4` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmojiBitmap {
    pub w: u32,
    pub h: u32,
    pub rgba_premul: Vec<u8>,
}

/// Platform emoji rasterizer hook.
pub trait EmojiRaster {
    /// Renders `cluster` at `size_px`; `None` when the platform cannot.
    fn raster(&mut self, cluster: &str, size_px: u32) -> Option<EmojiBitmap>;
}

/// A rasterizer that never finds emoji (tests, headless without images).
pub struct NoEmoji;

impl EmojiRaster for NoEmoji {
    fn raster(&mut self, _cluster: &str, _size_px: u32) -> Option<EmojiBitmap> {
        None
    }
}

fn is_regional(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Default emoji presentation (subset of `Emoji_Presentation=Yes`).
fn is_presentation(c: char) -> bool {
    matches!(c as u32,
        0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A | 0x1F201 | 0x1F21A | 0x1F22F
        | 0x1F232..=0x1F236 | 0x1F238..=0x1F23A | 0x1F250..=0x1F251
        | 0x1F300..=0x1F320 | 0x1F32D..=0x1F335 | 0x1F337..=0x1F37C | 0x1F37E..=0x1F393
        | 0x1F3A0..=0x1F3CA | 0x1F3CF..=0x1F3D3 | 0x1F3E0..=0x1F3F0 | 0x1F3F4 | 0x1F3F8..=0x1F43E
        | 0x1F440 | 0x1F442..=0x1F4FC | 0x1F4FF..=0x1F53D | 0x1F54B..=0x1F54E | 0x1F550..=0x1F567
        | 0x1F57A | 0x1F595..=0x1F596 | 0x1F5A4 | 0x1F5FB..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC
        | 0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7 | 0x1F6DC..=0x1F6DF | 0x1F6EB..=0x1F6EC
        | 0x1F6F4..=0x1F6FC | 0x1F7E0..=0x1F7EB | 0x1F7F0 | 0x1F90C..=0x1F93A | 0x1F93C..=0x1F945
        | 0x1F947..=0x1F9FF | 0x1FA70..=0x1FAFF
        | 0x231A..=0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE | 0x2614..=0x2615
        | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD
        | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757
        | 0x2795..=0x2797 | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55)
}

/// Byte length of the emoji cluster at the start of `s`, or `None` when `s`
/// does not start with one.
pub fn cluster_len(s: &str) -> Option<usize> {
    let mut chars = s.chars();
    let c0 = chars.next()?;
    let next = chars.next();
    if is_regional(c0) {
        return Some(match next {
            Some(n) if is_regional(n) => c0.len_utf8() + n.len_utf8(),
            _ => c0.len_utf8(),
        });
    }
    if next == Some(VS15) || !(is_presentation(c0) || next == Some(VS16)) {
        return None;
    }
    let mut end = c0.len_utf8();
    while let Some(c) = s[end..].chars().next() {
        match c {
            VS16 | KEYCAP | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}' => {
                end += c.len_utf8()
            }
            ZWJ => {
                end += c.len_utf8();
                if let Some(n) = s[end..].chars().next() {
                    end += n.len_utf8();
                }
            }
            _ => break,
        }
    }
    Some(end)
}

#[cfg(test)]
mod tests {
    use super::cluster_len;

    #[test]
    fn emoji_clusters() {
        // ZWJ sequence: woman + ZWJ + laptop.
        assert_eq!(cluster_len("\u{1F469}\u{200D}\u{1F4BB} x"), Some(11));
        // Flag: two regional indicators.
        assert_eq!(cluster_len("\u{1F1EF}\u{1F1F5}\u{1F1EF}"), Some(8));
        // VS16: heart without default emoji presentation.
        assert_eq!(cluster_len("\u{2764}\u{FE0F}!"), Some(6));
        assert_eq!(cluster_len("\u{2764}"), None);
        assert_eq!(cluster_len("\u{2764}\u{FE0E}"), None);
        assert_eq!(cluster_len("a\u{1F600}"), None);
        // Skin tone modifier stays in the cluster.
        assert_eq!(cluster_len("\u{1F44D}\u{1F3FD}"), Some(8));
    }
}
