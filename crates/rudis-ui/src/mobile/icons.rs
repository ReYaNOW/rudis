//! Vector icon helpers for Stage 3 mobile UI screens.
//!
//! Reuses [`rudis_text::Icon`] + [`rudis_text::IconRasterizer`] for all icons
//! in the shared Rudis icon set and provides pure [`rudis_draw::DrawList`]
//! vector primitives for mobile-only glyphs (chat bubble, horizontal ellipsis,
//! fullscreen expand brackets, and logout arrow). Never relies on font glyphs
//! or Unicode emoji for UI chrome icons.

use rudis_draw::{Color, DrawList, Rect};
use rudis_text::{Icon, IconRasterizer, TextSystem};

use crate::widgets::{round_px, snap_rect};

/// Draws a shared [`rudis_text::Icon`] centered inside `bounds` at `size_dp`.
pub(crate) fn draw_icon(
    list: &mut DrawList,
    text: &mut TextSystem,
    icons: &mut IconRasterizer,
    icon: Icon,
    bounds: Rect,
    size_dp: f32,
    color: Color,
) {
    let s = list.scale().max(1.0);
    let side = size_dp.min(bounds.w).min(bounds.h).max(1.0);
    let x = round_px(bounds.x + (bounds.w - side) * 0.5, s) / s;
    let y = round_px(bounds.y + (bounds.h - side) * 0.5, s) / s;
    let rect = snap_rect(Rect::new(x, y, side, side), s);
    text.draw_icon(list, icons, icon, rect, color);
}

/// Draws a vector speech-bubble icon (used on the mobile call dock Chat button).
pub(crate) fn draw_chat_bubble_icon(
    list: &mut DrawList,
    bounds: Rect,
    size_dp: f32,
    color: Color,
    s: f32,
) {
    let side = size_dp.min(bounds.w).min(bounds.h).max(8.0);
    let cx = bounds.x + bounds.w * 0.5;
    let cy = bounds.y + bounds.h * 0.5;
    let bw = (side * 0.90).round();
    let bh = (side * 0.68).round();
    let bx = round_px(cx - bw * 0.5, s) / s;
    let by = round_px(cy - side * 0.44, s) / s;
    let stroke = (side * 0.09).clamp(1.4, 2.2);
    let body = snap_rect(Rect::new(bx, by, bw, bh), s);
    let rad = (bh * 0.28).clamp(2.5, 5.0);
    list.rounded_rect_border(body, [rad; 4], stroke, color);

    // Small bottom-left speech tail.
    let tail_x = body.x + (bw * 0.18).round();
    let tail_y = body.bottom() - stroke * 0.5;
    let t1 = snap_rect(Rect::new(tail_x, tail_y, stroke * 1.4, stroke * 1.2), s);
    let t2 = snap_rect(
        Rect::new(tail_x - stroke * 0.5, t1.bottom() - 0.5, stroke, stroke),
        s,
    );
    list.rounded_rect(t1, [stroke * 0.3; 4], color);
    list.rounded_rect(t2, [stroke * 0.3; 4], color);

    // Two subtle message lines inside the bubble.
    let line_h = (stroke * 0.85).max(1.2);
    let lx = body.x + (bw * 0.22).round();
    let l1_w = (bw * 0.56).max(3.0);
    let l2_w = (bw * 0.38).max(2.5);
    let l1 = snap_rect(Rect::new(lx, body.y + (bh * 0.32).round(), l1_w, line_h), s);
    let l2 = snap_rect(Rect::new(lx, body.y + (bh * 0.58).round(), l2_w, line_h), s);
    list.rounded_rect(l1, [line_h * 0.5; 4], color);
    list.rounded_rect(l2, [line_h * 0.5; 4], color);
}

/// Draws three horizontal circular dots (`⋯`) centered inside `bounds`.
pub(crate) fn draw_more_horiz_icon(
    list: &mut DrawList,
    bounds: Rect,
    size_dp: f32,
    color: Color,
    s: f32,
) {
    let side = size_dp.min(bounds.w).min(bounds.h).max(8.0);
    let d = (side * 0.18).clamp(2.5, 4.5);
    let gap = (side * 0.28).max(d + 2.0);
    let cx = bounds.x + bounds.w * 0.5;
    let cy = bounds.y + bounds.h * 0.5;
    let r = d * 0.5;
    for offset in [-gap, 0.0, gap] {
        let dot = snap_rect(Rect::new(cx + offset - r, cy - r, d, d), s);
        list.rounded_rect(dot, [r; 4], color);
    }
}

/// Draws four fullscreen corner brackets (`⛶`) centered inside `bounds`.
pub(crate) fn draw_expand_icon(
    list: &mut DrawList,
    bounds: Rect,
    size_dp: f32,
    color: Color,
    s: f32,
) {
    let side = size_dp.min(bounds.w).min(bounds.h).max(8.0);
    let x0 = round_px(bounds.x + (bounds.w - side) * 0.5, s) / s;
    let y0 = round_px(bounds.y + (bounds.h - side) * 0.5, s) / s;
    let x1 = x0 + side;
    let y1 = y0 + side;
    let arm = (side * 0.34).round().max(3.0);
    let t = (side * 0.11).clamp(1.4, 2.2);
    let rad = [t * 0.4; 4];

    // Top-left
    list.rounded_rect(snap_rect(Rect::new(x0, y0, arm, t), s), rad, color);
    list.rounded_rect(snap_rect(Rect::new(x0, y0, t, arm), s), rad, color);
    // Top-right
    list.rounded_rect(snap_rect(Rect::new(x1 - arm, y0, arm, t), s), rad, color);
    list.rounded_rect(snap_rect(Rect::new(x1 - t, y0, t, arm), s), rad, color);
    // Bottom-left
    list.rounded_rect(snap_rect(Rect::new(x0, y1 - t, arm, t), s), rad, color);
    list.rounded_rect(snap_rect(Rect::new(x0, y1 - arm, t, arm), s), rad, color);
    // Bottom-right
    list.rounded_rect(
        snap_rect(Rect::new(x1 - arm, y1 - t, arm, t), s),
        rad,
        color,
    );
    list.rounded_rect(
        snap_rect(Rect::new(x1 - t, y1 - arm, t, arm), s),
        rad,
        color,
    );
}

/// Draws a logout icon (door frame on the left + right-pointing arrow).
pub(crate) fn draw_logout_icon(
    list: &mut DrawList,
    bounds: Rect,
    size_dp: f32,
    color: Color,
    s: f32,
) {
    let side = size_dp.min(bounds.w).min(bounds.h).max(10.0);
    let x0 = round_px(bounds.x + (bounds.w - side) * 0.5, s) / s;
    let y0 = round_px(bounds.y + (bounds.h - side) * 0.5, s) / s;
    let t = (side * 0.10).clamp(1.4, 2.2);
    let rad = [t * 0.4; 4];

    // Left door frame (`[`)
    let door_w = (side * 0.45).round();
    list.rounded_rect(snap_rect(Rect::new(x0, y0, t, side), s), rad, color);
    list.rounded_rect(snap_rect(Rect::new(x0, y0, door_w, t), s), rad, color);
    list.rounded_rect(
        snap_rect(Rect::new(x0, y0 + side - t, door_w, t), s),
        rad,
        color,
    );

    // Right-pointing arrow shaft
    let cy = y0 + side * 0.5;
    let shaft_x = x0 + (side * 0.36).round();
    let shaft_w = (side * 0.56).round();
    list.rounded_rect(
        snap_rect(Rect::new(shaft_x, cy - t * 0.5, shaft_w, t), s),
        rad,
        color,
    );

    // Arrowhead (stepped right-pointing chevron)
    let tip_x = x0 + side - t;
    let step = (side * 0.14).round().max(1.5);
    list.rounded_rect(
        snap_rect(Rect::new(tip_x, cy - t * 0.5, t, t), s),
        rad,
        color,
    );
    list.rounded_rect(
        snap_rect(Rect::new(tip_x - step, cy - step - t * 0.5, t, t), s),
        rad,
        color,
    );
    list.rounded_rect(
        snap_rect(Rect::new(tip_x - step, cy + step - t * 0.5, t, t), s),
        rad,
        color,
    );
    list.rounded_rect(
        snap_rect(
            Rect::new(tip_x - step * 2.0, cy - step * 2.0 - t * 0.5, t, t),
            s,
        ),
        rad,
        color,
    );
    list.rounded_rect(
        snap_rect(
            Rect::new(tip_x - step * 2.0, cy + step * 2.0 - t * 0.5, t, t),
            s,
        ),
        rad,
        color,
    );
}
