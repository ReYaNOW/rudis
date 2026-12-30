//! Mouse text selection across rendered message blocks in the chat feed.

use std::ops::Range;

use rudis_draw::Rect;
use rudis_text::Paragraph;
use uuid::Uuid;

use crate::widgets::rect_contains;

/// A single laid-out text or code block rendered in the chat feed.
#[derive(Clone, Debug)]
pub struct RenderedTextBlock {
    pub msg_id: Uuid,
    pub block_idx: usize,
    pub order: usize,
    pub text: String,
    pub rect: Rect,
    pub origin_x: f32,
    pub origin_y: f32,
    pub scale: f32,
    pub paragraph: Paragraph,
}

impl PartialEq for RenderedTextBlock {
    fn eq(&self, other: &Self) -> bool {
        self.msg_id == other.msg_id
            && self.block_idx == other.block_idx
            && self.order == other.order
            && self.text == other.text
            && self.rect == other.rect
            && self.origin_x == other.origin_x
            && self.origin_y == other.origin_y
            && self.scale == other.scale
    }
}

/// Endpoint of a text selection inside a rendered message block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextAnchor {
    pub msg_id: Uuid,
    pub block_idx: usize,
    pub byte_offset: usize,
}

/// Active mouse text selection across one or more rendered blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatTextSelection {
    pub anchor: TextAnchor,
    pub focus: TextAnchor,
    pub dragging: bool,
}

impl ChatTextSelection {
    /// Returns `true` when anchor and focus point to the exact same position.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    /// Orders `(anchor, focus)` in visual top-to-bottom, left-to-right order
    /// according to `blocks`. Returns `None` if either endpoint is not present
    /// in `blocks`.
    pub fn ordered(&self, blocks: &[RenderedTextBlock]) -> Option<(TextAnchor, TextAnchor)> {
        let anchor_order = find_block_order(blocks, self.anchor.msg_id, self.anchor.block_idx)?;
        let focus_order = find_block_order(blocks, self.focus.msg_id, self.focus.block_idx)?;
        if (anchor_order, self.anchor.byte_offset) <= (focus_order, self.focus.byte_offset) {
            Some((self.anchor, self.focus))
        } else {
            Some((self.focus, self.anchor))
        }
    }

    /// Returns the UTF-8 byte range selected within `block`, if any.
    pub fn selection_range_for_block(
        &self,
        block: &RenderedTextBlock,
        blocks: &[RenderedTextBlock],
    ) -> Option<Range<u32>> {
        if self.is_empty() || block.text.is_empty() {
            return None;
        }
        if self.anchor.msg_id == self.focus.msg_id && self.anchor.block_idx == self.focus.block_idx
        {
            if block.msg_id != self.anchor.msg_id || block.block_idx != self.anchor.block_idx {
                return None;
            }
            let lo = clamp_char_boundary(
                &block.text,
                self.anchor.byte_offset.min(self.focus.byte_offset),
            );
            let hi = clamp_char_boundary(
                &block.text,
                self.anchor.byte_offset.max(self.focus.byte_offset),
            );
            return byte_range_u32(lo, hi);
        }

        let (start, end) = self.ordered(blocks)?;
        let start_order = find_block_order(blocks, start.msg_id, start.block_idx)?;
        let end_order = find_block_order(blocks, end.msg_id, end.block_idx)?;
        let block_order = find_block_order(blocks, block.msg_id, block.block_idx)?;
        if block_order < start_order || block_order > end_order {
            return None;
        }

        let lo = if block_order == start_order {
            clamp_char_boundary(&block.text, start.byte_offset)
        } else {
            0
        };
        let hi = if block_order == end_order {
            clamp_char_boundary(&block.text, end.byte_offset)
        } else {
            block.text.len()
        };
        byte_range_u32(lo, hi)
    }

    /// Extracts the selected text across one or more blocks, joining separate
    /// blocks with `\n`. Returns `None` if the selection is empty or invalid.
    pub fn extract_text(&self, blocks: &[RenderedTextBlock]) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let (start, end) = self.ordered(blocks)?;
        let start_order = find_block_order(blocks, start.msg_id, start.block_idx)?;
        let end_order = find_block_order(blocks, end.msg_id, end.block_idx)?;

        let mut covered: Vec<&RenderedTextBlock> = blocks
            .iter()
            .filter(|b| b.order >= start_order && b.order <= end_order)
            .collect();
        covered.sort_by_key(|b| b.order);

        let mut out = String::new();
        for block in covered {
            let Some(range) = self.selection_range_for_block(block, blocks) else {
                continue;
            };
            let lo = range.start as usize;
            let hi = range.end as usize;
            if let Some(slice) = block.text.get(lo..hi)
                && !slice.is_empty()
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(slice);
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }
}

/// Hit-tests `(x_dp, y_dp)` against rendered text blocks, returning an anchor
/// only when the pointer is directly inside a block's bounding rectangle.
pub fn hit_test_blocks(blocks: &[RenderedTextBlock], x_dp: f32, y_dp: f32) -> Option<TextAnchor> {
    if !x_dp.is_finite() || !y_dp.is_finite() {
        return None;
    }
    let block = blocks.iter().find(|b| rect_contains(b.rect, x_dp, y_dp))?;
    Some(hit_test_block(block, x_dp, y_dp))
}

/// Hit-tests `(x_dp, y_dp)` during drag selection: if the pointer leaves a
/// block's rectangle, clamps to the vertically nearest visible block so
/// multi-message drag selection stays smooth.
pub fn hit_test_blocks_clamped(
    blocks: &[RenderedTextBlock],
    x_dp: f32,
    y_dp: f32,
) -> Option<TextAnchor> {
    if !x_dp.is_finite() || !y_dp.is_finite() || blocks.is_empty() {
        return None;
    }
    if let Some(hit) = hit_test_blocks(blocks, x_dp, y_dp) {
        return Some(hit);
    }

    let mut best: Option<(&RenderedTextBlock, f32, f32)> = None;
    for block in blocks {
        let dy = axis_distance(y_dp, block.rect.y, block.rect.bottom());
        let dx = axis_distance(x_dp, block.rect.x, block.rect.right());
        let replace = match best {
            None => true,
            Some((best_block, best_dy, best_dx)) => {
                dy < best_dy
                    || (dy == best_dy && dx < best_dx)
                    || (dy == best_dy && dx == best_dx && block.order < best_block.order)
            }
        };
        if replace {
            best = Some((block, dy, dx));
        }
    }
    best.map(|(block, _, _)| hit_test_block(block, x_dp, y_dp))
}

fn hit_test_block(block: &RenderedTextBlock, x_dp: f32, y_dp: f32) -> TextAnchor {
    let s = if block.scale.is_finite() && block.scale > 0.0 {
        block.scale
    } else {
        1.0
    };
    let rel_x_px = (x_dp - block.origin_x) * s;
    let rel_y_px = (y_dp - block.origin_y) * s;
    let raw_byte = block.paragraph.hit_test(rel_x_px, rel_y_px);
    let byte_offset = clamp_char_boundary(&block.text, raw_byte);
    TextAnchor {
        msg_id: block.msg_id,
        block_idx: block.block_idx,
        byte_offset,
    }
}

fn find_block_order(blocks: &[RenderedTextBlock], msg_id: Uuid, block_idx: usize) -> Option<usize> {
    blocks
        .iter()
        .find(|b| b.msg_id == msg_id && b.block_idx == block_idx)
        .map(|b| b.order)
}

fn axis_distance(pos: f32, min: f32, max: f32) -> f32 {
    if pos < min {
        min - pos
    } else if pos > max {
        pos - max
    } else {
        0.0
    }
}

fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut idx = byte.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn byte_range_u32(lo: usize, hi: usize) -> Option<Range<u32>> {
    if lo >= hi {
        return None;
    }
    let start = u32::try_from(lo).ok()?;
    let end = u32::try_from(hi).ok()?;
    Some(start..end)
}

#[cfg(test)]
mod tests {
    use rudis_draw::palette;
    use rudis_text::{TextStyle, Wrap};

    use super::*;

    fn make_block(
        msg_id: Uuid,
        block_idx: usize,
        order: usize,
        text: &str,
        y: f32,
    ) -> RenderedTextBlock {
        let mut paragraph = Paragraph::new(Wrap::Words);
        paragraph.push(text, TextStyle::sans(15.0, palette::TEXT));
        RenderedTextBlock {
            msg_id,
            block_idx,
            order,
            text: text.to_string(),
            rect: Rect::new(60.0, y, 300.0, 22.0),
            origin_x: 60.0,
            origin_y: y,
            scale: 1.0,
            paragraph,
        }
    }

    #[test]
    fn ordered_handles_forward_and_backward_selection() {
        let msg_a = Uuid::from_u128(1);
        let msg_b = Uuid::from_u128(2);
        let blocks = vec![
            make_block(msg_a, 0, 0, "Первый блок", 10.0),
            make_block(msg_b, 0, 1, "Второй блок", 50.0),
        ];

        let a = TextAnchor {
            msg_id: msg_a,
            block_idx: 0,
            byte_offset: 2,
        };
        let b = TextAnchor {
            msg_id: msg_b,
            block_idx: 0,
            byte_offset: 4,
        };

        let fwd = ChatTextSelection {
            anchor: a,
            focus: b,
            dragging: false,
        };
        let bwd = ChatTextSelection {
            anchor: b,
            focus: a,
            dragging: false,
        };

        assert_eq!(fwd.ordered(&blocks), Some((a, b)));
        assert_eq!(bwd.ordered(&blocks), Some((a, b)));

        // Within the same block, backward byte offsets also normalize.
        let same_start = TextAnchor {
            msg_id: msg_a,
            block_idx: 0,
            byte_offset: 0,
        };
        let same_end = TextAnchor {
            msg_id: msg_a,
            block_idx: 0,
            byte_offset: 12,
        };
        let same_bwd = ChatTextSelection {
            anchor: same_end,
            focus: same_start,
            dragging: false,
        };
        assert_eq!(same_bwd.ordered(&blocks), Some((same_start, same_end)));
    }

    #[test]
    fn extract_text_cyrillic_single_block_and_clamps_non_boundary() {
        let msg_id = Uuid::from_u128(10);
        let text = "Привет, мир!";
        let blocks = vec![make_block(msg_id, 0, 0, text, 10.0)];

        // "Привет" is 12 bytes, ", " is 2 bytes, "мир" is 6 bytes (bytes 14..20).
        let sel = ChatTextSelection {
            anchor: TextAnchor {
                msg_id,
                block_idx: 0,
                byte_offset: 14,
            },
            focus: TextAnchor {
                msg_id,
                block_idx: 0,
                byte_offset: 20,
            },
            dragging: false,
        };
        assert_eq!(sel.extract_text(&blocks), Some("мир".to_string()));
        assert_eq!(
            sel.selection_range_for_block(&blocks[0], &blocks),
            Some(14..20)
        );

        // Mid-character byte offsets must not panic and must clamp safely.
        let unaligned = ChatTextSelection {
            anchor: TextAnchor {
                msg_id,
                block_idx: 0,
                byte_offset: 1,
            },
            focus: TextAnchor {
                msg_id,
                block_idx: 0,
                byte_offset: 13,
            },
            dragging: false,
        };
        assert_eq!(unaligned.extract_text(&blocks), Some("Привет,".to_string()));
    }

    #[test]
    fn extract_text_across_two_messages_joins_with_newline() {
        let msg1 = Uuid::from_u128(100);
        let msg2 = Uuid::from_u128(200);
        let blocks = vec![
            make_block(msg1, 0, 0, "Привет мир", 10.0),
            make_block(msg2, 0, 1, "Hello world", 50.0),
        ];

        // Reverse drag from msg2 byte 5 ("Hello") back to msg1 byte 13 ("мир").
        let sel = ChatTextSelection {
            anchor: TextAnchor {
                msg_id: msg2,
                block_idx: 0,
                byte_offset: 5,
            },
            focus: TextAnchor {
                msg_id: msg1,
                block_idx: 0,
                byte_offset: 13,
            },
            dragging: false,
        };
        assert_eq!(sel.extract_text(&blocks), Some("мир\nHello".to_string()));
        assert_eq!(
            sel.selection_range_for_block(&blocks[0], &blocks),
            Some(13..19)
        );
        assert_eq!(
            sel.selection_range_for_block(&blocks[1], &blocks),
            Some(0..5)
        );
    }

    #[test]
    fn empty_selection_returns_none() {
        let msg_id = Uuid::from_u128(42);
        let blocks = vec![make_block(msg_id, 0, 0, "Текст", 10.0)];
        let anchor = TextAnchor {
            msg_id,
            block_idx: 0,
            byte_offset: 4,
        };
        let empty = ChatTextSelection {
            anchor,
            focus: anchor,
            dragging: false,
        };
        assert!(empty.is_empty());
        assert_eq!(empty.selection_range_for_block(&blocks[0], &blocks), None);
        assert_eq!(empty.extract_text(&blocks), None);
    }
}
