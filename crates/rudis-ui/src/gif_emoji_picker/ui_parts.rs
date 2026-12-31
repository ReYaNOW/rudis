//! Reusable chrome primitives for the GIF + Sticker + Emoji picker:
//! top tabs, subtab pills, KLIPY attribution footer, placeholders, star badge,
//! and composer `GIF` button.

use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};

use crate::widgets::{round_px, snap_rect};

pub(super) fn measure_subtab_width(ts: &mut TextSystem, label: &str, s: f32) -> f32 {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(label, TextStyle::sans_bold(12.0, palette::TEXT));
    p.layout(ts, 240.0, s);
    (p.max_line_width_px() / s + 20.0).ceil().max(64.0)
}

pub(super) fn draw_gif_placeholder(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    label: &str,
    s: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(label, TextStyle::sans_bold(12.0, palette::TEXT_MUTED));
    p.layout(ts, rect.w, s);
    let tx = round_px(rect.x + (rect.w - p.max_line_width_px() / s) * 0.5, s) / s;
    let ty = round_px(rect.y + (rect.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, tx, ty);
}

pub(super) fn draw_centered_message(
    list: &mut DrawList,
    ts: &mut TextSystem,
    vp: Rect,
    msg: &str,
    color: Color,
    s: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(msg, TextStyle::sans(12.5, color));
    p.layout(ts, (vp.w - 24.0).max(80.0), s);
    let tx = round_px(vp.x + (vp.w - p.max_line_width_px() / s) * 0.5, s) / s;
    let ty = round_px(vp.y + (vp.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, tx, ty);
}

pub(super) fn draw_top_tab(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    s: f32,
) {
    if hovered && !active {
        list.rect(rect, Color::hex(0x3B3E4D).with_alpha(0.55));
    }
    let color = if active || hovered {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let style = if active {
        TextStyle::sans_bold(13.0, color)
    } else {
        TextStyle::sans(13.0, color)
    };
    let mut p = Paragraph::new(Wrap::Words);
    p.push(label, style);
    p.layout(ts, rect.w, s);
    let tx = round_px(rect.x + (rect.w - p.max_line_width_px() / s) * 0.5, s) / s;
    let ty = round_px(rect.y + (rect.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, tx, ty);

    if active {
        let underline = snap_rect(
            Rect::new(
                rect.x + 14.0,
                rect.bottom() - 2.0,
                (rect.w - 28.0).max(20.0),
                2.0,
            ),
            s,
        );
        list.rect(underline, palette::ACCENT);
    }
}

pub(super) fn draw_subtab_pill(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    s: f32,
) {
    let (fill, text_color) = if active {
        (palette::ACCENT.with_alpha(0.24), palette::TEXT)
    } else if hovered {
        (Color::hex(0x3B3E4D), palette::TEXT)
    } else {
        (palette::CODE_BG, palette::TEXT_SECONDARY)
    };
    list.rounded_rect(rect, [6.0; 4], fill);
    if active {
        list.rounded_rect_border(rect, [6.0; 4], 1.0, palette::ACCENT);
    }
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        label,
        if active {
            TextStyle::sans_bold(12.0, text_color)
        } else {
            TextStyle::sans(12.0, text_color)
        },
    );
    p.layout(ts, rect.w, s);
    let tx = round_px(rect.x + (rect.w - p.max_line_width_px() / s) * 0.5, s) / s;
    let ty = round_px(rect.y + (rect.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, tx, ty);
}

/// Draws the compact `24dp` attribution footer (`Powered by` + rounded `KLIPY` badge).
pub(super) fn draw_klipy_footer(list: &mut DrawList, ts: &mut TextSystem, footer_r: Rect, s: f32) {
    // 1dp top border separator inside the popover card.
    list.rect(
        snap_rect(
            Rect::new(
                footer_r.x + 1.0,
                footer_r.y,
                (footer_r.w - 2.0).max(0.0),
                1.0,
            ),
            s,
        ),
        palette::BORDER,
    );

    let mut powered_p = Paragraph::new(Wrap::Words);
    powered_p.push("Powered by", TextStyle::sans(10.5, palette::TEXT_MUTED));
    powered_p.layout(ts, 160.0, s);
    let powered_w = powered_p.max_line_width_px() / s;
    let powered_h = powered_p.height_px() as f32 / s;

    let mut klipy_p = Paragraph::new(Wrap::Words);
    klipy_p.push("KLIPY", TextStyle::sans_bold(10.0, palette::TEXT));
    klipy_p.layout(ts, 100.0, s);
    let klipy_text_w = klipy_p.max_line_width_px() / s;
    let klipy_text_h = klipy_p.height_px() as f32 / s;

    let pill_w = (klipy_text_w + 12.0).ceil().max(42.0);
    let pill_h = 16.0;
    let gap = 6.0;
    let total_w = powered_w + gap + pill_w;
    let start_x = (footer_r.right() - 12.0 - total_w).max(footer_r.x + 8.0);
    let inner_y = footer_r.y + 1.0;
    let inner_h = (footer_r.h - 2.0).max(pill_h);

    let powered_x = round_px(start_x, s) / s;
    let powered_y = round_px(inner_y + (inner_h - powered_h) * 0.5, s) / s;
    ts.draw_paragraph(list, &powered_p, powered_x, powered_y);

    let pill_r = snap_rect(
        Rect::new(
            start_x + powered_w + gap,
            inner_y + (inner_h - pill_h) * 0.5,
            pill_w,
            pill_h,
        ),
        s,
    );
    list.rounded_rect(pill_r, [5.0; 4], palette::ACCENT.with_alpha(0.26));
    list.rounded_rect_border(pill_r, [5.0; 4], 1.0, palette::ACCENT.with_alpha(0.70));

    let kx = round_px(pill_r.x + (pill_r.w - klipy_text_w) * 0.5, s) / s;
    let ky = round_px(pill_r.y + (pill_r.h - klipy_text_h) * 0.5, s) / s;
    ts.draw_paragraph(list, &klipy_p, kx, ky);
}

/// Draws a compact dark semi-transparent `★` favorite badge on a GIF card or chat GIF attachment.
pub(crate) fn draw_gif_star_badge(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    is_favorite: bool,
    card_hovered: bool,
    star_hovered: bool,
    s: f32,
) {
    let bg_alpha = if star_hovered {
        0.88
    } else if is_favorite || card_hovered {
        0.74
    } else {
        0.48
    };
    list.rounded_rect(rect, [6.0; 4], Color::hex(0x111318).with_alpha(bg_alpha));
    if star_hovered {
        list.rounded_rect_border(rect, [6.0; 4], 1.0, Color::hex(0xF5C451).with_alpha(0.85));
    }

    let star_color = if is_favorite {
        Color::hex(0xF5C451)
    } else if star_hovered {
        Color::hex(0xFFFFFF).with_alpha(0.98)
    } else if card_hovered {
        Color::hex(0xFFFFFF).with_alpha(0.82)
    } else {
        Color::hex(0xFFFFFF).with_alpha(0.55)
    };
    let mut sp = Paragraph::new(Wrap::Words);
    sp.push("★", TextStyle::sans_bold(14.0, star_color));
    sp.layout(ts, rect.w, s);
    let sx = round_px(rect.x + (rect.w - sp.max_line_width_px() / s) * 0.5, s) / s;
    let sy = round_px(rect.y + (rect.h - sp.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &sp, sx, sy);
}

/// Draws the compact `34dp × 34dp` Discord-style `GIF` button in the composer bar.
pub(crate) fn draw_composer_gif_button(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    active: bool,
    hovered: bool,
    s: f32,
) {
    if active || hovered {
        list.rounded_rect(rect, [8.0; 4], Color::hex(0x3B3E4D));
    }
    let badge_w = 28.0;
    let badge_h = 20.0;
    let badge = snap_rect(
        Rect::new(
            rect.x + (rect.w - badge_w) * 0.5,
            rect.y + (rect.h - badge_h) * 0.5,
            badge_w,
            badge_h,
        ),
        s,
    );
    if active {
        list.rounded_rect(badge, [4.0; 4], palette::ACCENT.with_alpha(0.22));
    }
    let fg = if active || hovered {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let border = if active { palette::ACCENT } else { fg };
    list.rounded_rect_border(badge, [4.0; 4], 1.2, border);

    let mut gp = Paragraph::new(Wrap::Words);
    gp.push("GIF", TextStyle::sans_bold(10.5, fg));
    gp.layout(ts, badge.w, s);
    let gx = round_px(badge.x + (badge.w - gp.max_line_width_px() / s) * 0.5, s) / s;
    let gy = round_px(badge.y + (badge.h - gp.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &gp, gx, gy);
}
