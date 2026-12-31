//! Stage 0 welcome card renderer for headless smoke verification.

use rudis_draw::{DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::widgets::{draw_card, draw_card_with_fill, round_px, safe_scale, snap_rect};

/// Records the Stage 0 Rudis welcome card into `list` using `rudis-ui` widgets
/// and pixel-snapped baselines.
pub fn draw_welcome_card(
    width: u32,
    height: u32,
    scale: f32,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    list: &mut DrawList,
) {
    let s = safe_scale(scale);
    icons.set_scale(s);
    list.begin(width, height, s, Some(palette::BG));
    ts.begin_frame(list);

    let view_w = width as f32 / s;
    let view_h = height as f32 / s;
    let card_w = 400.0f32.min((view_w - 32.0).max(160.0));
    let card_h = 200.0f32.min((view_h - 32.0).max(120.0));
    let cx = round_px((view_w - card_w) * 0.5, s) / s;
    let cy = round_px((view_h - card_h) * 0.5, s) / s;

    let card = snap_rect(Rect::new(cx, cy, card_w, card_h), s);
    draw_card(list, card, 16.0, s);

    let pad = 24.0;
    let badge = snap_rect(Rect::new(card.x + pad, card.y + pad, 40.0, 40.0), s);
    list.rounded_rect(badge, [12.0; 4], palette::ACCENT);
    ts.draw_icon(
        list,
        icons,
        Icon::Send,
        snap_rect(Rect::new(badge.x + 10.0, badge.y + 10.0, 20.0, 20.0), s),
        palette::TEXT,
    );

    let text_x = badge.right() + 14.0;
    let header_w = (card.right() - pad - text_x).max(60.0);
    let mut title = Paragraph::new(Wrap::Words);
    title.push("Rudis — Stage 0", TextStyle::sans_bold(20.0, palette::TEXT));
    title.layout(ts, header_w, s);
    ts.draw_paragraph(
        list,
        &title,
        round_px(text_x, s) / s,
        round_px(card.y + pad - 2.0, s) / s,
    );

    let mut subtitle = Paragraph::new(Wrap::Words);
    subtitle.push(
        "Чистый фундамент UI и графики",
        TextStyle::sans(13.0, palette::TEXT_SECONDARY),
    );
    subtitle.layout(ts, header_w, s);
    ts.draw_paragraph(
        list,
        &subtitle,
        round_px(text_x, s) / s,
        round_px(card.y + pad + 26.0, s) / s,
    );

    let body_w = (card.w - pad * 2.0).max(80.0);
    let mut body = Paragraph::new(Wrap::Words);
    body.push(
        "Привет, Rudis! Rendering rounded cards, Cyrillic & ASCII typography, and vector icons on OpenGL.",
        TextStyle::sans(13.5, palette::TEXT),
    );
    body.layout(ts, body_w, s);
    ts.draw_paragraph(
        list,
        &body,
        round_px(card.x + pad, s) / s,
        round_px(card.y + 84.0, s) / s,
    );

    let footer_y = card.bottom() - pad - 28.0;
    let pill = snap_rect(Rect::new(card.x + pad, footer_y, 188.0, 28.0), s);
    draw_card_with_fill(list, pill, 8.0, palette::CODE_BG, palette::BORDER, s);

    let mut tag = Paragraph::new(Wrap::Words);
    tag.push(
        "rudis-gl · GLES/Core",
        TextStyle::mono(11.5, palette::SYN_KEYWORD),
    );
    tag.layout(ts, pill.w - 16.0, s);
    let tag_y = round_px(footer_y + ((pill.h - tag.height_dp()) * 0.5).max(0.0), s) / s;
    ts.draw_paragraph(list, &tag, round_px(pill.x + 12.0, s) / s, tag_y);

    let footer_icons = [
        (Icon::Mic, palette::SUCCESS),
        (Icon::Video, palette::TEXT),
        (Icon::Settings, palette::TEXT_SECONDARY),
    ];
    let btn = 28.0;
    let gap = 8.0;
    let group_w = footer_icons.len() as f32 * btn + (footer_icons.len() - 1) as f32 * gap;
    let start_x = card.right() - pad - group_w;
    for (idx, (icon, color)) in footer_icons.into_iter().enumerate() {
        let bx = start_x + idx as f32 * (btn + gap);
        let box_rect = snap_rect(Rect::new(bx, footer_y, btn, btn), s);
        draw_card_with_fill(list, box_rect, 8.0, palette::CODE_BG, palette::BORDER, s);
        ts.draw_icon(
            list,
            icons,
            icon,
            snap_rect(Rect::new(box_rect.x + 6.0, box_rect.y + 6.0, 16.0, 16.0), s),
            color,
        );
    }
}
