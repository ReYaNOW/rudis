//! Hit-testing laid-out [`Paragraph`] lines and clusters.
//!
//! Kept in a dedicated submodule so `layout.rs` stays focused on shaping and
//! line breaking.

use super::layout::{Cluster, Line, Paragraph};

impl Paragraph {
    /// Maps a point `(x_px, y_px)` in physical pixels relative to the
    /// paragraph's top-left corner to a valid UTF-8 byte offset in
    /// [`Paragraph::text`].
    ///
    /// - Empty or unlaid-out paragraphs return `0`.
    /// - `y_px` above the first line clamps to the first line; `y_px` below
    ///   the last line clamps to the last line (or to `text.len()` when the
    ///   last line ends with a trailing newline); `NaN` maps to the start.
    /// - `x_px` left of the line clamps to the line's first byte; `x_px` right
    ///   of the line clamps to the line's last byte (before any trailing
    ///   newline).
    pub fn hit_test(&self, x_px: f32, y_px: f32) -> usize {
        let text = self.text();
        let lines = self.lines();
        if text.is_empty() || lines.is_empty() {
            return 0;
        }

        let clusters = self.clusters();
        if let Some(last_line) = lines.last() {
            let last_bottom = last_line.top.saturating_add(last_line.height) as f32;
            if y_px >= last_bottom && y_px > last_line.top as f32 {
                let last_start = last_line.clusters.start as usize;
                let last_end = (last_line.clusters.end as usize).min(clusters.len());
                if last_start < last_end && clusters[last_end - 1].is_newline() {
                    return clamp_to_char_boundary(text, text.len());
                }
            }
        }

        let line = select_line(lines, y_px);
        let start = line.clusters.start as usize;
        let end = (line.clusters.end as usize).min(clusters.len());
        if start >= end {
            return empty_line_byte(text, clusters, start);
        }

        let x = if x_px.is_nan() { 0.0 } else { x_px };
        let line_clusters = &clusters[start..end];
        let mut pen = 0.0f32;
        let mut last_byte: Option<usize> = None;

        for cluster in line_clusters {
            if cluster.is_newline() {
                return clamp_to_char_boundary(text, cluster.bytes.start as usize);
            }

            let advance = if cluster.advance.is_finite() {
                cluster.advance.max(0.0)
            } else {
                0.0
            };

            // Inline padding clusters have an empty byte span; advance the pen
            // without producing a caret stop inside the pad.
            if cluster.bytes.start >= cluster.bytes.end {
                pen += advance;
                continue;
            }

            if x <= pen {
                return clamp_to_char_boundary(text, cluster.bytes.start as usize);
            }

            let mid = pen + advance * 0.5;
            if x < mid {
                return clamp_to_char_boundary(text, cluster.bytes.start as usize);
            }
            if x <= pen + advance {
                return clamp_to_char_boundary(text, cluster.bytes.end as usize);
            }

            pen += advance;
            last_byte = Some(cluster.bytes.end as usize);
        }

        match last_byte {
            Some(byte) => clamp_to_char_boundary(text, byte),
            None => clamp_to_char_boundary(text, line_clusters[0].bytes.start as usize),
        }
    }
}

fn empty_line_byte(text: &str, clusters: &[Cluster], start: usize) -> usize {
    if let Some(cluster) = clusters.get(start) {
        return clamp_to_char_boundary(text, cluster.bytes.start as usize);
    }
    if let Some(prev) = start
        .min(clusters.len())
        .checked_sub(1)
        .and_then(|idx| clusters.get(idx))
    {
        return clamp_to_char_boundary(text, prev.bytes.end as usize);
    }
    0
}

fn select_line(lines: &[Line], y_px: f32) -> &Line {
    if y_px.is_nan() || y_px <= lines[0].top as f32 {
        return &lines[0];
    }
    for line in lines {
        let bottom = line.top.saturating_add(line.height) as f32;
        if y_px < bottom {
            return line;
        }
    }
    &lines[lines.len() - 1]
}

fn clamp_to_char_boundary(text: &str, byte: usize) -> usize {
    let mut idx = byte.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{TextStyle, TextSystem, Wrap};
    use rudis_draw::palette;

    #[test]
    fn empty_line_byte_resolves_cluster_start_and_end_without_falling_back_to_zero() {
        let mut ts = TextSystem::without_fallback();
        let text = "первая\n\nтретья\n";
        let mut para = Paragraph::new(Wrap::Words);
        para.push(text, TextStyle::sans(16.0, palette::TEXT));
        para.layout(&mut ts, 400.0, 1.0);

        let clusters = para.clusters();
        assert!(!clusters.is_empty());

        // Start of paragraph still maps to 0.
        assert_eq!(empty_line_byte(text, clusters, 0), 0);

        // Middle empty line cluster index maps to that cluster's byte start (!= 0).
        let second_line_start = para.lines()[1].clusters.start as usize;
        let second_byte = empty_line_byte(text, clusters, second_line_start);
        assert_eq!(second_byte, "первая\n".len());
        assert!(text.is_char_boundary(second_byte));

        // Past-the-end empty line maps to text.len(), not 0.
        assert_eq!(empty_line_byte(text, clusters, clusters.len()), text.len());
        assert_eq!(
            empty_line_byte(text, clusters, clusters.len() + 4),
            text.len()
        );

        // Empty clusters slice falls back cleanly to 0.
        assert_eq!(empty_line_byte(text, &[], 0), 0);
        assert_eq!(empty_line_byte(text, &[], 3), 0);
    }

    #[test]
    fn clamp_to_char_boundary_handles_multibyte_and_out_of_bounds() {
        let text = "ёжик";
        assert_eq!(clamp_to_char_boundary(text, 0), 0);
        assert_eq!(clamp_to_char_boundary(text, 1), 0);
        assert_eq!(clamp_to_char_boundary(text, 2), 2);
        assert_eq!(clamp_to_char_boundary(text, 3), 2);
        assert_eq!(clamp_to_char_boundary(text, text.len() + 99), text.len());
    }
}
