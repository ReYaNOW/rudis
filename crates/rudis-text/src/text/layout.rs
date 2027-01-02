//! Paragraph layout: shaping (swash, kerning and ligatures from the font),
//! line breaking, exact pixel heights, incremental append, resumable steps.
//!
//! Narrow interface: build a `Paragraph` with `push(text, style)`, call
//! `layout(text_system, max_width_dp, scale)`, read `height_px()` / `lines()`,
//! and draw it with `TextSystem::draw_paragraph`.
//!
//! Caching: a `Paragraph` owns its layout. Shaping is redone only for text
//! changed since the last call (or for everything when `scale` changes);
//! line breaking only when the width changed or text was appended.
//!
//! Units: everything stored is in physical pixels; line heights and baselines
//! are whole pixels, so `height_px()` is exact.
//!
//! Mono style: a glyph from a fallback file has its own advance, so its
//! cluster is forced into whole cells of the primary mono font (advance and
//! horizontal glyph scale), keeping columns of code and box drawing aligned.

use crate::text::{EMOJI_FONT, TextStyle, TextSystem, emoji_cluster_len};
use rudis_draw::Rect;
use std::ops::Range;
use swash::Setting;
use swash::text::{Codepoint, Script};

/// Line height as a multiple of the font size.
pub const LINE_HEIGHT_FACTOR: f32 = 1.45;
/// Longest shaping piece inside a word without spaces, in characters.
pub const WORD_CHUNK_CHARS: usize = 256;

/// How lines are broken.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Wrap {
    /// Prose: break after spaces; a word longer than the line is cut by clusters.
    Words,
    /// Code block: break at any cluster when the line is full; spaces are kept.
    Chars,
}

/// One shaped glyph (pixels, relative to the pen position).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ShapedGlyph {
    pub id: u16,
    pub x: f32,
    pub y: f32,
    pub advance: f32,
    /// Horizontal scale of the rasterized bitmap (fallback glyph in a mono
    /// cell); 1.0 normally.
    pub scale_x: f32,
}

const FLAG_WHITESPACE: u8 = 1;
const FLAG_NEWLINE: u8 = 2;

/// A shaped cluster: the smallest unit a line can be broken at.
#[derive(Clone, Debug, PartialEq)]
pub struct Cluster {
    /// Byte range in the paragraph text.
    pub bytes: Range<u32>,
    /// Range in `Paragraph::glyphs()`.
    pub glyphs: Range<u32>,
    pub advance: f32,
    /// Index into the paragraph style table.
    pub style: u16,
    /// Font id the cluster was shaped with ([`EMOJI_FONT`] for emoji).
    pub font: u8,
    flags: u8,
}

impl Cluster {
    pub fn is_whitespace(&self) -> bool {
        self.flags & FLAG_WHITESPACE != 0
    }

    pub fn is_newline(&self) -> bool {
        self.flags & FLAG_NEWLINE != 0
    }
}

/// Text frame of a line laid out with explicit metrics, physical pixels.
/// `top` is the frame top relative to the baseline (at or above it), `height`
/// the calibrated frame height.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LineFrame {
    pub top: i32,
    pub height: u32,
}

/// One laid-out line; all values in physical pixels relative to the paragraph top.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Range in `Paragraph::clusters()`.
    pub clusters: Range<u32>,
    /// Start of the line step (the vertical layout unit).
    pub top: u32,
    /// Height of the line step.
    pub height: u32,
    pub baseline: u32,
    /// Ink advance width without trailing whitespace.
    pub width: f32,
    /// Frame of the text for styles with explicit metrics. `None` for the
    /// default `LINE_HEIGHT_FACTOR` metrics, where the step is the frame.
    pub frame: Option<LineFrame>,
    /// Exact (unrounded) top of the next line, physical pixels. A tail
    /// rebuild continues from it, so the fractional remainder never shifts
    /// the following lines.
    next_top: f32,
}

/// An inline fragment of a paragraph: a run whose box adds advance before and
/// after its text and, with `nowrap`, never breaks inside.
#[derive(Clone, Debug, PartialEq)]
pub struct Inline {
    /// Text byte range of the run.
    pub bytes: Range<u32>,
    /// Extra advance before and after the run, dp.
    pub pad: [f32; 2],
    /// The run stays on one line (`white-space: nowrap`).
    pub nowrap: bool,
}

/// Where an inline fragment sits in the laid-out paragraph, physical pixels
/// relative to the paragraph's top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InlinePlace {
    /// Left edge of the fragment's box: its left pad starts here.
    pub x: f32,
    /// Advance of the box: the pads and the text.
    pub width: f32,
    /// Index into [`Paragraph::lines`].
    pub line: usize,
    /// Baseline of the line from the paragraph top.
    pub baseline: u32,
}

/// One line's part of an inline fragment, physical pixels relative to the
/// paragraph's top-left.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineSegment {
    /// Left edge of the fragment's box on this line: its pad starts here.
    pub x: f32,
    /// Advance of the fragment's clusters on this line, pads included.
    pub width: f32,
    /// Ink advance of the fragment's text clusters on this line, pads and
    /// trailing whitespace excluded (as [`Line::width`]).
    pub text_width: f32,
    /// Index into [`Paragraph::lines`].
    pub line: usize,
    /// Baseline of the line from the paragraph top.
    pub baseline: u32,
    /// Bytes of [`Paragraph::text`] the fragment shows on this line.
    pub bytes: Range<u32>,
}

/// Vertical metrics of one line, physical pixels.
struct LineMetrics {
    /// Exact line step (unrounded).
    step: f32,
    /// Baseline offset from the line top.
    baseline: u32,
    /// Frame offset from the line top and its height, with explicit metrics.
    frame: Option<(i32, u32)>,
    /// The step comes from explicit `line-height` metrics.
    explicit: bool,
}

#[derive(Copy, Clone, Debug, PartialEq)]
struct Segment {
    byte_start: u32,
    cluster_start: u32,
    glyph_start: u32,
}

/// A paragraph of styled text with its cached layout.
#[derive(Clone, Debug)]
pub struct Paragraph {
    wrap: Wrap,
    text: String,
    styles: Vec<TextStyle>,
    /// Style runs: (end byte, style index), ascending, covering the text.
    runs: Vec<(u32, u16)>,
    // Shaping cache (valid for `scale`).
    scale: f32,
    segments: Vec<Segment>,
    clusters: Vec<Cluster>,
    glyphs: Vec<ShapedGlyph>,
    /// Text bytes before this offset are shaped.
    shaped_upto: usize,
    /// Text length when shaping last ran (an append makes the last segment stale).
    shaped_text_len: usize,
    // Line cache (valid for `width_px`).
    width_px: f32,
    lines: Vec<Line>,
    /// First cluster whose line breaking is stale (`u32::MAX` = none).
    dirty_cluster: u32,
    /// The first style asks for one-line truncation with "…".
    ellipsis: bool,
    /// The truncation already ran; the tail clusters are synthetic.
    ellipsis_done: bool,
    /// The inline fragments pushed with [`Paragraph::push_inline`].
    inlines: Vec<Inline>,
}

impl Paragraph {
    pub fn new(wrap: Wrap) -> Self {
        Self {
            wrap,
            text: String::new(),
            styles: Vec::new(),
            runs: Vec::new(),
            scale: 0.0,
            segments: Vec::new(),
            clusters: Vec::new(),
            glyphs: Vec::new(),
            shaped_upto: 0,
            shaped_text_len: 0,
            width_px: -1.0,
            lines: Vec::new(),
            dirty_cluster: u32::MAX,
            ellipsis: false,
            ellipsis_done: false,
            inlines: Vec::new(),
        }
    }

    /// Appends `text` in `style` (also the streaming path: cheap re-layout).
    /// U+0000 is replaced by U+FFFD at once: no font has a glyph for it.
    pub fn push(&mut self, text: &str, style: TextStyle) {
        if text.is_empty() {
            return;
        }
        if self.ellipsis_done {
            self.release_layout();
        }
        let idx = match self.styles.iter().position(|s| *s == style) {
            Some(i) => i as u16,
            None => {
                self.styles.push(style);
                (self.styles.len() - 1) as u16
            }
        };
        if text.contains('\0') {
            self.text.push_str(&text.replace('\0', "\u{FFFD}"));
        } else {
            self.text.push_str(text);
        }
        let end = self.text.len() as u32;
        match self.runs.last_mut() {
            Some((e, s)) if *s == idx => *e = end,
            _ => self.runs.push((end, idx)),
        }
        self.ellipsis = self.styles.first().is_some_and(|s| s.ellipsis);
    }

    /// Appends `text` in `style` as an inline fragment: the line flow gains
    /// `pad[0]` before the text and `pad[1]` after it, and with `nowrap` no
    /// line break falls inside the fragment.
    pub fn push_inline(&mut self, text: &str, style: TextStyle, pad: [f32; 2], nowrap: bool) {
        let start = self.text.len() as u32;
        self.push(text, style);
        let end = self.text.len() as u32;
        if end > start {
            self.inlines.push(Inline {
                bytes: start..end,
                pad,
                nowrap,
            });
        }
    }

    /// The inline fragments of the paragraph, in push order.
    pub fn inlines(&self) -> &[Inline] {
        &self.inlines
    }

    /// Where inline fragment `index` sits after the last layout, physical
    /// pixels relative to the paragraph's top-left; `None` before a layout or
    /// for an unknown index.
    pub fn inline_place(&self, index: usize) -> Option<InlinePlace> {
        let inline = self.inlines.get(index)?;
        for (line_index, line) in self.lines.iter().enumerate() {
            let mut pen = 0.0f32;
            let mut start = None;
            let mut width = 0.0f32;
            for c in &self.clusters[line.clusters.start as usize..line.clusters.end as usize] {
                if cluster_in(inline, c) {
                    start.get_or_insert(pen);
                    width += c.advance;
                }
                pen += c.advance;
            }
            if let Some(x) = start {
                return Some(InlinePlace {
                    x,
                    width,
                    line: line_index,
                    baseline: line.baseline,
                });
            }
        }
        None
    }

    /// [`Paragraph::inline_place`] for every inline fragment, indexed like
    /// [`Paragraph::inlines`], from one pass over the clusters of each line.
    pub fn inline_places(&self) -> Vec<Option<InlinePlace>> {
        let mut places: Vec<Option<InlinePlace>> = vec![None; self.inlines.len()];
        for (line_index, line) in self.lines.iter().enumerate() {
            let mut pen = 0.0f32;
            for c in &self.clusters[line.clusters.start as usize..line.clusters.end as usize] {
                for index in self.inline_candidates(c) {
                    if !cluster_in(&self.inlines[index], c) {
                        continue;
                    }
                    if let Some(place) = places[index].as_mut() {
                        if place.line == line_index {
                            place.width += c.advance;
                        }
                    } else {
                        places[index] = Some(InlinePlace {
                            x: pen,
                            width: c.advance,
                            line: line_index,
                            baseline: line.baseline,
                        });
                    }
                }
                pen += c.advance;
            }
        }
        places
    }

    /// The parts of inline fragment `index` after the last layout, one per
    /// line that holds its text, in reading order.
    pub fn inline_segments(&self, index: usize) -> Vec<InlineSegment> {
        let Some(inline) = self.inlines.get(index) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (line_index, line) in self.lines.iter().enumerate() {
            let mut pen = 0.0f32;
            let mut x: Option<f32> = None;
            let mut width = 0.0f32;
            let mut text_width = 0.0f32;
            let mut trailing_ws = 0.0f32;
            let mut bytes: Option<Range<u32>> = None;
            for c in &self.clusters[line.clusters.start as usize..line.clusters.end as usize] {
                if cluster_in(inline, c) {
                    x.get_or_insert(pen);
                    width += c.advance;
                    if c.bytes.start < c.bytes.end {
                        text_width += c.advance;
                        if c.is_whitespace() {
                            trailing_ws += c.advance;
                        } else {
                            trailing_ws = 0.0;
                        }
                        bytes = Some(match bytes {
                            Some(range) => {
                                range.start.min(c.bytes.start)..range.end.max(c.bytes.end)
                            }
                            None => c.bytes.clone(),
                        });
                    }
                }
                pen += c.advance;
            }
            let (Some(x), Some(bytes)) = (x, bytes) else {
                continue;
            };
            out.push(InlineSegment {
                x,
                width,
                text_width: (text_width - trailing_ws).max(0.0),
                line: line_index,
                baseline: line.baseline,
                bytes,
            });
        }
        out
    }

    /// Appends to `out` the rectangles of the own text of `bytes` after the
    /// last layout, in lp relative to the paragraph's top-left: one per line
    /// the range touches.
    pub fn range_rects(&self, bytes: Range<u32>, out: &mut Vec<Rect>) {
        if self.scale <= 0.0 || bytes.start >= bytes.end {
            return;
        }
        let scale = self.scale;
        for line in &self.lines {
            let mut pen = 0.0f32;
            let mut left: Option<f32> = None;
            let mut right = 0.0f32;
            for c in &self.clusters[line.clusters.start as usize..line.clusters.end as usize] {
                if c.bytes.start < bytes.end
                    && c.bytes.end > bytes.start
                    && !c.is_newline()
                    && !self.is_inline_cluster(c)
                {
                    left.get_or_insert(pen);
                    right = pen + c.advance;
                }
                pen += c.advance;
            }
            let Some(left) = left else { continue };
            let (top, height) = self.frame_lp(line);
            out.push(Rect::new(left / scale, top, (right - left) / scale, height));
        }
    }

    /// The caret position at text byte `byte` after the last layout, in lp
    /// relative to the paragraph's top-left: a zero-width rectangle of the
    /// line's text frame, its x at the pen.
    pub fn caret_rect(&self, byte: u32) -> Rect {
        if self.scale <= 0.0 {
            return Rect::new(0.0, 0.0, 0.0, 0.0);
        }
        let line = self
            .lines
            .iter()
            .find(|line| byte < self.clusters[line.clusters.end as usize - 1].bytes.end)
            .or_else(|| self.lines.last());
        let Some(line) = line else {
            return Rect::new(0.0, 0.0, 0.0, 0.0);
        };
        self.caret_on_line(line, byte)
    }

    fn caret_on_line(&self, line: &Line, byte: u32) -> Rect {
        let mut pen = 0.0f32;
        for c in &self.clusters[line.clusters.start as usize..line.clusters.end as usize] {
            if c.bytes.start >= byte {
                break;
            }
            pen += c.advance;
        }
        let (top, height) = self.frame_lp(line);
        Rect::new(pen / self.scale, top, 0.0, height)
    }

    /// Whether the cluster belongs to an inline fragment: its text or one of
    /// the empty pad clusters.
    pub(crate) fn is_inline_cluster(&self, c: &Cluster) -> bool {
        self.inline_candidates(c)
            .any(|index| cluster_in(&self.inlines[index], c))
    }

    fn inline_candidates(&self, c: &Cluster) -> Range<usize> {
        let before = self
            .inlines
            .partition_point(|inline| inline.bytes.start <= c.bytes.start);
        before.saturating_sub(2)..before
    }

    fn frame_lp(&self, line: &Line) -> (f32, f32) {
        match line.frame {
            Some(f) => (
                (line.baseline as f32 + f.top as f32) / self.scale,
                f.height as f32 / self.scale,
            ),
            None => (
                line.top as f32 / self.scale,
                line.height as f32 / self.scale,
            ),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn wrap(&self) -> Wrap {
        self.wrap
    }

    /// Lays the paragraph out for `max_width` dp at density `scale`, reusing
    /// whatever is still valid. Returns the height in physical pixels.
    pub fn layout(&mut self, ts: &mut TextSystem, max_width: f32, scale: f32) -> u32 {
        self.set_scale(scale);
        self.set_width(self.layout_width(max_width, scale));
        if self.shaped_upto < self.text.len() {
            self.reshape_tail(ts, usize::MAX);
        }
        if self.dirty_cluster != u32::MAX {
            self.rebreak(ts);
            self.dirty_cluster = u32::MAX;
        }
        self.finish_ellipsis(ts);
        self.height_px()
    }

    fn set_scale(&mut self, scale: f32) {
        if scale != self.scale {
            self.scale = scale;
            self.segments.clear();
            self.clusters.clear();
            self.glyphs.clear();
            self.shaped_upto = 0;
            self.lines.clear();
            self.dirty_cluster = 0;
            self.ellipsis_done = false;
        }
    }

    fn layout_width(&self, max_width: f32, scale: f32) -> f32 {
        let width = max_width * scale;
        if !width.is_finite() || width <= 0.0 {
            return 0.0;
        }
        if self.styles.iter().any(|s| s.explicit_metrics().is_some()) {
            width
        } else {
            width.floor()
        }
    }

    fn set_width(&mut self, width_px: f32) {
        let width_px = if width_px.is_finite() && width_px > 0.0 {
            width_px
        } else {
            0.0
        };
        if width_px == self.width_px {
            return;
        }
        if self.ellipsis_done {
            let scale = self.scale;
            self.release_layout();
            self.set_scale(scale);
        }
        self.width_px = width_px;
        self.lines.clear();
        self.dirty_cluster = 0;
    }

    /// Resumable form of `layout`: shapes up to `budget` more segments (at
    /// least one) and, once all text is shaped, breaks the lines. Returns
    /// `(done, segments shaped)`.
    pub fn layout_step(
        &mut self,
        ts: &mut TextSystem,
        max_width: f32,
        scale: f32,
        budget: usize,
    ) -> (bool, usize) {
        self.set_scale(scale);
        self.set_width(self.layout_width(max_width, scale));
        let mut spent = 0;
        if self.shaped_upto < self.text.len() {
            spent = self.reshape_tail(ts, budget.max(1));
            if self.shaped_upto < self.text.len() {
                return (false, spent);
            }
        }
        self.layout(ts, max_width, scale);
        (true, spent)
    }

    /// Exact height in physical pixels (sum of whole-pixel line heights).
    pub fn height_px(&self) -> u32 {
        self.lines.last().map_or(0, |l| l.top + l.height)
    }

    /// Height in dp (`height_px / scale`).
    pub fn height_dp(&self) -> f32 {
        if self.scale > 0.0 {
            self.height_px() as f32 / self.scale
        } else {
            0.0
        }
    }

    /// Widest line in physical pixels.
    pub fn max_line_width_px(&self) -> f32 {
        self.lines.iter().fold(0.0, |m, l| m.max(l.width))
    }

    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    pub fn clusters(&self) -> &[Cluster] {
        &self.clusters
    }

    pub fn glyphs(&self) -> &[ShapedGlyph] {
        &self.glyphs
    }

    pub fn style(&self, idx: u16) -> &TextStyle {
        &self.styles[idx as usize]
    }

    /// Density the current layout was computed for.
    pub fn layout_scale(&self) -> f32 {
        self.scale
    }

    /// Width in physical pixels the line breaking was computed for, or -1.
    pub fn laid_width_px(&self) -> f32 {
        self.width_px
    }

    fn style_at(&self, byte: usize) -> u16 {
        let i = self
            .runs
            .partition_point(|(end, _)| (*end as usize) <= byte);
        self.runs.get(i).map_or(0, |r| r.1)
    }

    fn reshape_tail(&mut self, ts: &mut TextSystem, limit: usize) -> usize {
        let grown = self.text.len() != self.shaped_text_len;
        let last = if grown { self.segments.pop() } else { None };
        let restart = match last {
            Some(seg) => {
                self.clusters.truncate(seg.cluster_start as usize);
                self.glyphs.truncate(seg.glyph_start as usize);
                seg.byte_start as usize
            }
            None => self.shaped_upto,
        };
        self.dirty_cluster = self.dirty_cluster.min(self.clusters.len() as u32);
        let from = self.shaped_upto.max(restart);
        let mut pos = restart;
        let mut new = 0;
        while pos < self.text.len() && (pos < from || new < limit) {
            if pos >= from {
                new += 1;
            }
            let (end, font) = self.segment_end(ts, pos);
            self.shape_segment(ts, pos, end, font);
            pos = end;
        }
        self.shaped_upto = pos;
        self.shaped_text_len = self.text.len();
        new
    }

    fn segment_end(&mut self, ts: &mut TextSystem, start: usize) -> (usize, u8) {
        let text = &self.text;
        let run_end = self.runs[self
            .runs
            .partition_point(|(end, _)| (*end as usize) <= start)]
        .0 as usize;
        let style_end = self
            .inlines
            .iter()
            .filter(|i| i.pad != [0.0; 2])
            .flat_map(|i| [i.bytes.start as usize, i.bytes.end as usize])
            .filter(|&edge| edge > start)
            .fold(run_end, usize::min);
        let primary = self.styles[self.style_at(start) as usize].font_id();
        if let Some(first) = emoji_cluster_len(&text[start..style_end]) {
            let mut n = first;
            let mut clusters = 1;
            while clusters < WORD_CHUNK_CHARS {
                let Some(m) = emoji_cluster_len(&text[start + n..style_end]) else {
                    break;
                };
                n += m;
                clusters += 1;
            }
            return (start + n, EMOJI_FONT);
        }
        let mut script = Script::Common;
        let mut prev_ws = false;
        let mut font: Option<u8> = None;
        let mut chars = 0usize;
        for (off, ch) in text[start..style_end].char_indices() {
            let at = start + off;
            let f = font.unwrap_or(primary);
            if ch == '\n' {
                return (if at == start { at + 1 } else { at }, f);
            }
            if ch == '\r' {
                if at != start {
                    return (at, f);
                }
                let next = text.as_bytes().get(at + 1);
                let len = if next == Some(&b'\n') && at + 2 <= style_end {
                    2
                } else {
                    1
                };
                return (at + len, f);
            }
            let ws = ch.is_whitespace();
            if prev_ws && !ws {
                return (at, f);
            }
            if !ws {
                if at > start && emoji_cluster_len(&text[at..style_end]).is_some() {
                    return (at, f);
                }
                let s = ch.script();
                if s != Script::Inherited && ch != '\u{200D}' {
                    let pick = ts
                        .font_for(primary, ch)
                        .unwrap_or_else(|| ts.replacement_font(primary));
                    match font {
                        None => font = Some(pick),
                        Some(p) if p != pick => return (at, p),
                        _ => {}
                    }
                }
                if !matches!(s, Script::Common | Script::Inherited | Script::Unknown) {
                    if script == Script::Common {
                        script = s;
                    } else if s != script {
                        return (at, font.unwrap_or(primary));
                    }
                }
            }
            chars += 1;
            if chars >= WORD_CHUNK_CHARS && at + ch.len_utf8() < style_end {
                let next = text[at + ch.len_utf8()..].chars().next();
                let continuation = next.is_some_and(|n| {
                    matches!(n.category(), swash::text::Category::Mark)
                        || matches!(n.category(), swash::text::Category::SpacingMark)
                        || matches!(n.category(), swash::text::Category::EnclosingMark)
                        || n == '\u{200D}'
                        || n == '\u{FE0F}'
                        || n == '\u{FE0E}'
                });
                if !continuation {
                    return (at + ch.len_utf8(), font.unwrap_or(primary));
                }
            }
            prev_ws = ws;
        }
        (style_end, font.unwrap_or(primary))
    }

    fn emoji_segment(&mut self, ts: &mut TextSystem, start: usize, end: usize, style_idx: u16) {
        let style = self.styles[style_idx as usize];
        let px = style.size_lp * self.scale;
        let mut pos = start;
        while pos < end {
            let n = emoji_cluster_len(&self.text[pos..end]).unwrap_or_else(|| {
                self.text[pos..end]
                    .chars()
                    .next()
                    .map_or(end - pos, char::len_utf8)
            });
            let mut advance = ts.emoji_advance(&self.text[pos..pos + n], px);
            advance += style.letter_spacing_lp * self.scale;
            let g = self.glyphs.len() as u32;
            self.clusters.push(Cluster {
                bytes: pos as u32..(pos + n) as u32,
                glyphs: g..g,
                advance,
                style: style_idx,
                font: EMOJI_FONT,
                flags: 0,
            });
            pos += n;
        }
    }

    fn shape_segment(&mut self, ts: &mut TextSystem, start: usize, end: usize, font: u8) {
        let left = self.style_at(start);
        self.segments.push(Segment {
            byte_start: start as u32,
            cluster_start: self.clusters.len() as u32,
            glyph_start: self.glyphs.len() as u32,
        });
        self.push_pad(start as u32, 0, left);
        self.shape_segment_inner(ts, start, end, font);
        let right = self.style_at(end.saturating_sub(1));
        self.push_pad(end as u32, 1, right);
    }

    fn push_pad(&mut self, at: u32, side: usize, style: u16) {
        let Some(inline) = self.inlines.iter().find(|i| {
            if side == 0 {
                i.bytes.start == at
            } else {
                i.bytes.end == at
            }
        }) else {
            return;
        };
        let advance = inline.pad[side] * self.scale;
        if advance <= 0.0 {
            return;
        }
        let g = self.glyphs.len() as u32;
        self.clusters.push(Cluster {
            bytes: at..at,
            glyphs: g..g,
            advance,
            style,
            font: self.styles[style as usize].font_id(),
            flags: 0,
        });
    }

    fn shape_segment_inner(&mut self, ts: &mut TextSystem, start: usize, end: usize, font: u8) {
        let style_idx = self.style_at(start);
        let style = self.styles[style_idx as usize];
        let text = &self.text[start..end];
        if matches!(text, "\n" | "\r\n" | "\r") {
            let g = self.glyphs.len() as u32;
            self.clusters.push(Cluster {
                bytes: start as u32..end as u32,
                glyphs: g..g,
                advance: 0.0,
                style: style_idx,
                font,
                flags: FLAG_NEWLINE | FLAG_WHITESPACE,
            });
            return;
        }
        if font == EMOJI_FONT {
            self.emoji_segment(ts, start, end, style_idx);
            return;
        }
        let primary = style.font_id();
        let segment = self.text[start..end].to_string();
        let (shaped_text, byte_map) = self.sanitize(ts, font, primary, &segment);
        let text = &shaped_text;
        let script = text
            .chars()
            .map(|c| c.script())
            .find(|s| !matches!(s, Script::Common | Script::Inherited | Script::Unknown))
            .unwrap_or(Script::Latin);
        let px = style.size_lp * self.scale;
        let entry = ts.font_entry(font);
        let spacing = style.letter_spacing_lp * self.scale;
        let mono_fallback =
            style.face == crate::text::Face::Mono && font >= crate::text::FALLBACK_BASE;
        let cell = if mono_fallback {
            ts.mono_cell_px(px)
        } else {
            0.0
        };
        let mut shaper = ts
            .shape
            .builder(entry.font)
            .script(script)
            .size(px)
            .features(shaping_features(&style))
            .build();
        shaper.add_str(text);
        let clusters = &mut self.clusters;
        let glyphs = &mut self.glyphs;
        shaper.shape_with(|c| {
            let g0 = glyphs.len() as u32;
            let mut adv = 0.0;
            for g in c.glyphs {
                glyphs.push(ShapedGlyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                    advance: g.advance,
                    scale_x: 1.0,
                });
                adv += g.advance;
            }
            let r = c.source.to_range();
            let ws = text[r.clone()].chars().all(char::is_whitespace);
            let b0 = byte_map[r.start];
            let b1 = byte_map[r.end];
            let columns = segment[b0 as usize..b1 as usize].chars().count().max(1) as f32;
            let mut advance = adv;
            if mono_fallback && !ws && adv > 0.0 {
                let target = cell * columns;
                let f = target / adv;
                advance = target;
                for g in &mut glyphs[g0 as usize..] {
                    g.x *= f;
                    g.advance *= f;
                    g.scale_x = f;
                }
            }
            clusters.push(Cluster {
                bytes: (start as u32 + b0)..(start as u32 + b1),
                glyphs: g0..glyphs.len() as u32,
                advance: advance + spacing,
                style: style_idx,
                font,
                flags: if ws { FLAG_WHITESPACE } else { 0 },
            });
        });
    }

    fn sanitize(
        &mut self,
        ts: &mut TextSystem,
        font: u8,
        primary: u8,
        text: &str,
    ) -> (String, Vec<u32>) {
        let needs = text.chars().any(|ch| {
            !ch.is_whitespace()
                && ch != '\n'
                && ts.font_for(primary, ch).is_none()
                && !ts.font_entry(font).covers_char(ch)
        });
        if !needs {
            let map = (0..=text.len() as u32).collect();
            return (text.to_string(), map);
        }
        let mut out = String::with_capacity(text.len());
        let mut map = Vec::with_capacity(text.len() + 1);
        for (off, ch) in text.char_indices() {
            let keep = ch.is_whitespace()
                || ch == '\n'
                || ts.font_for(primary, ch).is_some()
                || ts.font_entry(font).covers_char(ch);
            let repl = if keep { ch } else { '\u{FFFD}' };
            let sc = repl.len_utf8();
            let oc = ch.len_utf8();
            for k in 0..sc {
                map.push((off + k.min(oc - 1)) as u32);
            }
            out.push(repl);
        }
        map.push(text.len() as u32);
        (out, map)
    }

    fn rebreak(&mut self, ts: &TextSystem) {
        let dirty = self.dirty_cluster;
        let keep = self
            .lines
            .partition_point(|l| l.clusters.start <= dirty)
            .saturating_sub(2);
        self.lines.truncate(keep);
        let mut start = self.lines.last().map_or(0, |l| l.clusters.end);
        let mut top_int = self.lines.last().map_or(0, |l| l.top + l.height);
        let mut top_exact = self.lines.last().map_or(0.0, |l| l.next_top);
        let n = self.clusters.len() as u32;
        let max_w = self.width_px.max(1.0);
        let nowrap_fits = self.nowrap_fits(max_w);
        while start < n {
            let end = self.find_line_end(start, max_w, &nowrap_fits);
            let m = self.line_metrics(ts, start, end);
            let (top, next_top) = if m.explicit {
                (top_exact.round().max(0.0) as u32, top_exact + m.step)
            } else {
                let top = top_int;
                (top, (top + m.step.round() as u32) as f32)
            };
            let height = m.step.round().max(0.0) as u32;
            let width = self.clusters[start as usize..end as usize]
                .iter()
                .rev()
                .skip_while(|c| c.is_whitespace())
                .map(|c| c.advance)
                .sum();
            self.lines.push(Line {
                clusters: start..end,
                top,
                height,
                baseline: top + m.baseline,
                width,
                frame: m.frame.map(|(offset, h)| LineFrame {
                    top: offset - m.baseline as i32,
                    height: h,
                }),
                next_top,
            });
            top_int = top + height;
            top_exact = next_top;
            start = end;
        }
    }

    fn nowrap_fits(&self, max_w: f32) -> Vec<bool> {
        let mut widths = vec![0.0f32; self.inlines.len()];
        for c in &self.clusters {
            for index in self.inline_candidates(c) {
                if cluster_in(&self.inlines[index], c) {
                    widths[index] += c.advance;
                }
            }
        }
        widths
            .into_iter()
            .zip(&self.inlines)
            .map(|(width, inline)| !inline.nowrap || width <= max_w + 0.01)
            .collect()
    }

    fn find_line_end(&self, start: u32, max_w: f32, nowrap_fits: &[bool]) -> u32 {
        let n = self.clusters.len() as u32;
        let mut x = 0.0f32;
        let mut last_break: Option<u32> = None;
        let mut hyphen_break: Option<u32> = None;
        let mut i = start;
        let mut nowrap_start: Option<u32> = None;
        while i < n {
            let c = &self.clusters[i as usize];
            if c.is_newline() {
                return i + 1;
            }
            let nowrap = self.inline_candidates(c).find(|&index| {
                let inl = &self.inlines[index];
                inl.nowrap && cluster_in(inl, c)
            });
            match nowrap {
                Some(_) => {
                    nowrap_start.get_or_insert(i);
                }
                None => nowrap_start = None,
            }
            let breakable = nowrap.is_none_or(|index| !nowrap_fits[index]);
            let wide = nowrap.filter(|&index| !nowrap_fits[index]);
            let limit = wide.map_or(max_w, |index| {
                let pad = self.inlines[index].pad;
                (max_w - (pad[0] + pad[1]) * self.scale).max(1.0)
            });
            if self.wrap == Wrap::Words && c.is_whitespace() {
                x += c.advance;
                if breakable {
                    last_break = Some(i + 1);
                }
                i += 1;
                continue;
            }
            if x + c.advance > limit && i > start {
                if let Some(b) = nowrap_start.filter(|b| *b > start)
                    && nowrap.is_some_and(|index| nowrap_fits[index])
                {
                    return b;
                }
                let space = last_break.filter(|b| *b > start && *b <= i);
                let hyphen = hyphen_break.filter(|b| *b > start && *b <= i);
                if let Some(b) = space.max(hyphen) {
                    return b;
                }
                return i;
            }
            x += c.advance;
            if self.wrap == Wrap::Words && breakable && self.breaks_after_hyphen(c) {
                hyphen_break = Some(i + 1);
            }
            i += 1;
        }
        n
    }

    fn breaks_after_hyphen(&self, c: &Cluster) -> bool {
        self.styles[c.style as usize].explicit_metrics().is_some()
            && !c.is_whitespace()
            && self
                .text
                .get(c.bytes.start as usize..c.bytes.end as usize)
                .is_some_and(|t| t.ends_with('-'))
    }

    fn line_metrics(&self, ts: &TextSystem, start: u32, end: u32) -> LineMetrics {
        let mut step_default = 0.0f32;
        let mut step_explicit = 0.0f32;
        let mut frame_explicit = 0.0f32;
        let mut ascent = 0.0f32;
        let mut descent = 0.0f32;
        let mut explicit = false;
        let mut last_style = u16::MAX;
        for c in &self.clusters[start as usize..end as usize] {
            if c.style == last_style {
                continue;
            }
            last_style = c.style;
            let style = &self.styles[c.style as usize];
            let px = style.size_lp * self.scale;
            match style.explicit_metrics() {
                Some((step, frame)) => {
                    explicit = true;
                    step_explicit = step_explicit.max(step * self.scale);
                    frame_explicit = frame_explicit.max(frame * self.scale);
                }
                None => step_default = step_default.max((px * LINE_HEIGHT_FACTOR).round()),
            }
            if c.font == EMOJI_FONT {
                ascent = ascent.max(px * 0.8);
                descent = descent.max(px * 0.2);
                continue;
            }
            let font = ts.font_entry(c.font);
            ascent = ascent.max(font.ascent_em * px);
            descent = descent.max(font.descent_em * px);
        }
        if !explicit {
            let height = step_default;
            let baseline = ((height - (ascent + descent)) * 0.5 + ascent).round();
            return LineMetrics {
                step: height,
                baseline: baseline.max(0.0) as u32,
                frame: None,
                explicit: false,
            };
        }
        let step = step_explicit.max(step_default);
        let frame = if frame_explicit > 0.0 {
            frame_explicit
        } else {
            ascent + descent
        };
        let offset = ((step - frame) * 0.5).floor().max(0.0);
        let baseline = (offset + ascent).round().max(0.0);
        LineMetrics {
            step,
            baseline: baseline as u32,
            frame: Some((offset as i32, frame.round().max(1.0) as u32)),
            explicit: true,
        }
    }

    fn finish_ellipsis(&mut self, ts: &mut TextSystem) {
        if !self.ellipsis || self.ellipsis_done || self.width_px <= 0.0 {
            return;
        }
        self.ellipsis_done = true;
        let max_w = self.width_px;
        let overflows =
            self.lines.len() > 1 || self.lines.first().is_some_and(|l| l.width > max_w + 0.01);
        if !overflows {
            return;
        }
        let style_idx = self.style_at(0);
        let Some((ell_glyphs, ell_advance)) = self.shape_ellipsis(ts, style_idx) else {
            return;
        };
        let avail = (max_w - ell_advance).max(0.0);
        let first = self
            .lines
            .first()
            .map(|l| l.clusters.clone())
            .unwrap_or(0..0);
        let mut x = 0.0f32;
        let mut cut = first.start;
        for i in first.clone() {
            let cluster = &self.clusters[i as usize];
            if cluster.is_newline() || x + cluster.advance > avail {
                break;
            }
            x += cluster.advance;
            cut = i + 1;
        }
        if cut >= self.clusters.len() as u32 {
            return;
        }
        let cut_byte = self.clusters[cut as usize].bytes.start;
        let glyph_start = self.clusters[cut as usize].glyphs.start;
        self.clusters.truncate(cut as usize);
        self.glyphs.truncate(glyph_start as usize);
        let g0 = self.glyphs.len() as u32;
        self.glyphs.extend(ell_glyphs);
        self.clusters.push(Cluster {
            bytes: cut_byte..cut_byte,
            glyphs: g0..self.glyphs.len() as u32,
            advance: ell_advance,
            style: style_idx,
            font: self.styles[style_idx as usize].font_id(),
            flags: 0,
        });
        self.lines.clear();
        self.dirty_cluster = 0;
        self.rebreak(ts);
    }

    fn shape_ellipsis(
        &mut self,
        ts: &mut TextSystem,
        style_idx: u16,
    ) -> Option<(Vec<ShapedGlyph>, f32)> {
        let style = self.styles[style_idx as usize];
        let px = style.size_lp * self.scale;
        let entry = ts.font_entry(style.font_id());
        let mut shaper = ts
            .shape
            .builder(entry.font)
            .script(Script::Common)
            .size(px)
            .build();
        shaper.add_str("\u{2026}");
        let mut out = Vec::with_capacity(1);
        let mut advance = 0.0;
        shaper.shape_with(|c| {
            for g in c.glyphs {
                out.push(ShapedGlyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                    advance: g.advance,
                    scale_x: 1.0,
                });
                advance += g.advance;
            }
        });
        (!out.is_empty()).then_some((out, advance))
    }

    /// Frees the shaping and line layout (keeps text and styles).
    pub fn release_layout(&mut self) {
        self.scale = 0.0;
        self.segments = Vec::new();
        self.clusters = Vec::new();
        self.glyphs = Vec::new();
        self.shaped_upto = 0;
        self.shaped_text_len = 0;
        self.width_px = -1.0;
        self.lines = Vec::new();
        self.dirty_cluster = u32::MAX;
        self.ellipsis_done = false;
    }

    /// Heap bytes held (by capacity): (source text + styles + runs, shaping
    /// and line layout).
    pub fn heap_bytes(&self) -> (usize, usize) {
        use std::mem::size_of;
        let src = self.text.capacity()
            + self.styles.capacity() * size_of::<TextStyle>()
            + self.runs.capacity() * size_of::<(u32, u16)>();
        let lay = self.segments.capacity() * size_of::<Segment>()
            + self.clusters.capacity() * size_of::<Cluster>()
            + self.glyphs.capacity() * size_of::<ShapedGlyph>()
            + self.lines.capacity() * size_of::<Line>();
        (src, lay)
    }

    /// Structural equality of the layout (text, shaping and lines), for tests.
    pub fn same_layout(&self, other: &Paragraph) -> bool {
        self.text == other.text
            && self.clusters == other.clusters
            && self.glyphs == other.glyphs
            && self.lines == other.lines
            && self.height_px() == other.height_px()
    }
}

fn cluster_in(inline: &Inline, c: &Cluster) -> bool {
    count_probe();
    c.bytes.start >= inline.bytes.start && c.bytes.end <= inline.bytes.end
}

#[cfg(test)]
thread_local! {
    static INLINE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_probe() {
    INLINE_PROBES.with(|n| n.set(n.get() + 1));
}

#[cfg(not(test))]
fn count_probe() {}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn inline_probes() -> usize {
    INLINE_PROBES.with(|n| n.get())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn reset_inline_probes() {
    INLINE_PROBES.with(|n| n.set(0));
}

/// Shaping features of a style: mono disables ligatures (`calt`, `liga`,
/// `clig`), `tnum` switches tabular figures on.
fn shaping_features(style: &TextStyle) -> Vec<Setting<u16>> {
    let mut features = Vec::with_capacity(4);
    if style.face == crate::text::Face::Mono {
        for tag in [b"liga", b"clig", b"calt"] {
            features.push(Setting {
                tag: swash::tag_from_bytes(tag),
                value: 0,
            });
        }
    }
    if style.tnum {
        features.push(Setting {
            tag: swash::tag_from_bytes(b"tnum"),
            value: 1,
        });
    }
    features
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_draw::palette;

    fn plain() -> TextStyle {
        TextStyle::mono(11.5, palette::TEXT)
    }

    fn laid_out(text: &mut Paragraph, width: f32) {
        let mut ts = TextSystem::without_fallback();
        text.layout(&mut ts, width, 2.0);
    }

    fn assert_places_match(para: &Paragraph) {
        let places = para.inline_places();
        assert_eq!(places.len(), para.inlines().len());
        for (index, place) in places.iter().enumerate() {
            assert_eq!(*place, para.inline_place(index), "fragment {index}");
        }
    }

    fn assert_inline_flags_match(para: &Paragraph) {
        for c in para.clusters() {
            let scan = para.inlines().iter().any(|inline| cluster_in(inline, c));
            assert_eq!(para.is_inline_cluster(c), scan, "cluster {:?}", c.bytes);
        }
    }

    #[test]
    fn empty_paragraph_has_no_fragment_places() {
        let mut para = Paragraph::new(Wrap::Chars);
        laid_out(&mut para, 200.0);
        assert!(para.inline_places().is_empty());
        assert_places_match(&para);
        assert_inline_flags_match(&para);
    }

    #[test]
    fn single_token_is_placed_at_the_start_of_its_line() {
        let mut para = Paragraph::new(Wrap::Chars);
        para.push_inline("fn", plain(), [0.0; 2], true);
        laid_out(&mut para, 200.0);
        let places = para.inline_places();
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].map(|p| (p.x, p.line)), Some((0.0, 0)));
        assert_places_match(&para);
        assert_inline_flags_match(&para);
    }

    #[test]
    fn fragment_longer_than_a_line_is_placed_on_its_first_line() {
        let mut para = Paragraph::new(Wrap::Chars);
        para.push("ab", plain());
        para.push_inline(&"c".repeat(300), plain(), [0.0; 2], false);
        para.push("de", plain());
        laid_out(&mut para, 100.0);
        assert!(para.lines().len() > 1, "the line must wrap");
        assert_places_match(&para);
        assert_inline_flags_match(&para);
    }

    #[test]
    fn touching_fragments_share_their_zero_width_pads() {
        let mut para = Paragraph::new(Wrap::Chars);
        para.push("x", plain());
        para.push_inline("ab", plain(), [2.0, 3.0], true);
        para.push_inline("cd", plain(), [0.0, 0.0], true);
        para.push("y", plain());
        laid_out(&mut para, 200.0);
        assert_places_match(&para);
        assert_inline_flags_match(&para);
    }

    #[test]
    fn many_fragments_over_wrapped_lines_match_the_reference() {
        let mut para = Paragraph::new(Wrap::Chars);
        for _ in 0..60 {
            para.push("x = ", plain());
            para.push_inline("fn", plain(), [0.0; 2], true);
            para.push(" ", plain());
        }
        laid_out(&mut para, 100.0);
        assert!(para.lines().len() > 1, "the line must wrap");
        assert_places_match(&para);
        assert_inline_flags_match(&para);
    }

    fn code() -> TextStyle {
        TextStyle::mono(11.5, palette::TEXT).line_metrics(22.0, 17.0)
    }

    fn segment_text(para: &Paragraph, index: usize) -> String {
        let text = para.text();
        para.inline_segments(index)
            .iter()
            .map(|seg| &text[seg.bytes.start as usize..seg.bytes.end as usize])
            .collect()
    }

    #[test]
    fn fitting_nowrap_code_keeps_its_hyphens() {
        let mut para = Paragraph::new(Wrap::Words);
        para.push("run ", plain());
        para.push_inline("car-wash-api", code(), [5.0; 2], true);
        para.push("longerword", plain());
        laid_out(&mut para, 1000.0);
        let span = para.inlines()[0].bytes.clone();
        let span_w = para.inline_segments(0)[0].width / 2.0;
        let max_w = span_w + 2.0;
        laid_out(&mut para, max_w);

        let segments = para.inline_segments(0);
        assert_eq!(segments.len(), 1, "the code span was torn: {segments:?}");
        assert_eq!(segments[0].line, 1, "the span must move as one");
        assert_eq!(segments[0].bytes, span);
        assert_eq!(segment_text(&para, 0), "car-wash-api");
        for line in para.lines() {
            assert!(
                line.width / 2.0 <= max_w + 0.01,
                "line wider than {max_w}: {}",
                line.width / 2.0
            );
        }
    }

    #[test]
    fn fitting_nowrap_code_stays_on_one_line() {
        let mut para = Paragraph::new(Wrap::Words);
        para.push("run ", plain());
        para.push_inline("--all-targets", code(), [5.0; 2], true);
        para.push(" now", plain());
        laid_out(&mut para, 200.0);

        let segments = para.inline_segments(0);
        assert_eq!(segments.len(), 1, "{segments:?}");
        assert_eq!(segments[0].line, 0);
        assert_eq!(segment_text(&para, 0), "--all-targets");
        assert_eq!(para.lines().len(), 1);
    }

    #[test]
    fn wide_nowrap_code_breaks_inside_on_words() {
        let code_text = "! pkill -f 'worktrees/client/target/debug/rudis'";
        let max_w = 90.0;
        let mut para = Paragraph::new(Wrap::Words);
        para.push_inline(code_text, code(), [5.0; 2], true);
        laid_out(&mut para, max_w);

        let segments = para.inline_segments(0);
        assert!(segments.len() >= 2, "the span must wrap: {segments:?}");
        assert_eq!(segment_text(&para, 0), code_text);
        for seg in &segments {
            assert!(
                seg.text_width / 2.0 <= max_w + 0.01,
                "segment text wider than {max_w}: {}",
                seg.text_width / 2.0
            );
        }
        for line in para.lines() {
            assert!(
                line.width / 2.0 <= max_w + 0.01,
                "line wider than {max_w}: {}",
                line.width / 2.0
            );
        }
    }

    #[test]
    fn wide_nowrap_path_breaks_by_clusters() {
        let path = "/home/reyan/projects/rudis/crates/rudis-text/src/text/layout.rs";
        let max_w = 90.0;
        let mut para = Paragraph::new(Wrap::Words);
        para.push_inline(path, code(), [5.0; 2], true);
        laid_out(&mut para, max_w);

        let segments = para.inline_segments(0);
        assert!(segments.len() >= 2, "the path must wrap: {segments:?}");
        assert_eq!(segment_text(&para, 0), path);
        for seg in &segments {
            assert!(
                seg.text_width / 2.0 <= max_w + 0.01,
                "segment text wider than {max_w}: {}",
                seg.text_width / 2.0
            );
        }
        for line in para.lines() {
            assert!(
                line.width / 2.0 <= max_w + 0.01,
                "line wider than {max_w}: {}",
                line.width / 2.0
            );
        }
    }
}
