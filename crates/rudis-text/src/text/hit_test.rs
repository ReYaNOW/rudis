//! Hit-testing laid-out [`Paragraph`] lines and clusters.
//!
//! Kept in a dedicated submodule so `layout.rs` stays focused on shaping and
//! line breaking.

use super::layout::{Line, Paragraph};

impl Paragraph {
    /// Maps a point `(x_px, y_px)` in physical pixels relative to the
    /// paragraph's top-left corner to a valid UTF-8 byte offset in
    /// [`Paragraph::text`].
    ///
    /// - Empty or unlaid-out paragraphs return `0`.
    /// - `y_px` above the first line clamps to the first line; `y_px` below
    ///   the last line clamps to the last line; `NaN` maps to the start.
    /// - `x_px` left of the line clamps to the line's first byte; `x_px` right
    ///   of the line clamps to the line's last byte (before any trailing
    ///   newline).
    pub fn hit_test(&self, x_px: f32, y_px: f32) -> usize {
        let text = self.text();
        let lines = self.lines();
        if text.is_empty() || lines.is_empty() {
            return 0;
        }

        let line = select_line(lines, y_px);
        let clusters = self.clusters();
        let start = line.clusters.start as usize;
        let end = (line.clusters.end as usize).min(clusters.len());
        if start >= end {
            return 0;
        }

        let x = if x_px.is_nan() { 0.0 } else { x_px };
        let line_clusters = &clusters[start..end];
        let mut pen = 0.0f32;
        let mut last_byte: Option<usize> = None;

        for cluster in line_clusters {
            if cluster.is_newline() {
                return clamp_to_char_boundary(text, cluster.bytes.start as usize);
            }

            // Inline padding clusters have an empty byte span; advance the pen
            // without producing a caret stop inside the pad.
            if cluster.bytes.start >= cluster.bytes.end {
                pen += cluster.advance.max(0.0);
                continue;
            }

            let advance = cluster.advance.max(0.0);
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
