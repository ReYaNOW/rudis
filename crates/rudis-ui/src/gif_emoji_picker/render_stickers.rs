//! 3-column sticker grid rendering with aspect-fit previews and infinite scroll.

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};

use super::ui_parts::{draw_centered_message, draw_gif_placeholder};
use super::{
    GifEmojiPickerState, LOADING_MORE_ROW_H, PreviewDrawResult, STICKER_CARD_GAP, STICKER_CARD_H,
    STICKER_CARD_PAD, StickerCardHit, sticker_preview_key,
};
use crate::widgets::round_px;

const STICKER_CARD_BG: Color = Color::hex(0x373947);
const STICKER_CARD_HOVER_BG: Color = Color::hex(0x414454);

impl GifEmojiPickerState {
    pub(super) fn render_sticker_grid(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        vp: Rect,
        s: f32,
    ) {
        if !snapshot.sticker_configured {
            draw_centered_message(
                list,
                ts,
                vp,
                "Каталог стикеров не настроен на сервере\nДобавьте переменную RUDIS_KLIPY_API_KEY",
                palette::TEXT_MUTED,
                s,
            );
            self.sticker_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }
        if snapshot.sticker_loading && snapshot.sticker_items.is_empty() {
            draw_centered_message(
                list,
                ts,
                vp,
                "Загрузка стикеров…",
                palette::TEXT_SECONDARY,
                s,
            );
            self.sticker_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }
        if let Some(err) = snapshot.sticker_error.as_deref()
            && snapshot.sticker_items.is_empty()
        {
            draw_centered_message(list, ts, vp, err, palette::ERROR, s);
            self.sticker_scroll.set_bounds(vp.h, vp.h, s);
            self.last_requested_sticker_page = None;
            return;
        }
        if snapshot.sticker_items.is_empty() {
            draw_centered_message(list, ts, vp, "Ничего не найдено", palette::TEXT_MUTED, s);
            self.sticker_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }

        let cols = 3usize;
        let rows = snapshot.sticker_items.len().div_ceil(cols);
        let card_h_px = round_px(STICKER_CARD_H, s);
        let gap_px = round_px(STICKER_CARD_GAP, s);
        let pad_px = round_px(STICKER_CARD_PAD, s);
        let bottom_pad_px = round_px(4.0, s);
        let loading_more = snapshot.sticker_loading_more;
        let loading_more_h_px = if loading_more {
            round_px(LOADING_MORE_ROW_H, s)
        } else {
            0.0
        };
        let clip_margin_px = round_px(4.0, s);

        let cards_h_px = (rows as f32 * (card_h_px + gap_px) - gap_px).max(0.0);
        let total_h_px = cards_h_px + bottom_pad_px + loading_more_h_px;
        self.sticker_scroll.set_bounds(vp.h, total_h_px / s, s);
        let scroll_off_px = self.sticker_scroll.offset_px(s);

        // Infinite scroll trigger for stickers.
        if snapshot.sticker_configured
            && snapshot.sticker_has_next
            && !snapshot.sticker_loading
            && !snapshot.sticker_loading_more
        {
            let row_step_dp = (card_h_px + gap_px) / s;
            let trigger_threshold_dp = 2.0 * row_step_dp;
            let remaining_dp =
                self.sticker_scroll.max_scroll_dp() - self.sticker_scroll.offset_dp(s);
            if remaining_dp >= trigger_threshold_dp {
                if snapshot.sticker_error.is_some()
                    && self.last_requested_sticker_page == Some(snapshot.sticker_next_page)
                {
                    self.last_requested_sticker_page = None;
                }
            } else if self.last_requested_sticker_page != Some(snapshot.sticker_next_page) {
                self.last_requested_sticker_page = Some(snapshot.sticker_next_page);
                self.pending_commands.push(CoreCommand::LoadMoreStickers);
            }
        }

        let vp_x_px = round_px(vp.x, s);
        let vp_y_px = round_px(vp.y, s);
        let vp_w_px = round_px(vp.w, s);
        let vp_h_px = round_px(vp.h, s);
        let vp_bottom_px = vp_y_px + vp_h_px;

        let scrollbar_pad_px = if total_h_px > vp_h_px {
            round_px(10.0, s)
        } else {
            0.0
        };
        let grid_w_px = (vp_w_px - scrollbar_pad_px).max(round_px(80.0, s));
        let card_w_px = ((grid_w_px - gap_px * (cols - 1) as f32) / cols as f32)
            .floor()
            .max(round_px(40.0, s));
        let card_w_dp = card_w_px / s;
        let card_h_dp = card_h_px / s;
        let inner_w_px = (card_w_px - pad_px * 2.0).max(1.0);
        let inner_h_px = (card_h_px - pad_px * 2.0).max(1.0);
        let cy_px = vp_y_px - scroll_off_px;

        list.push_clip(vp);
        for (idx, item) in snapshot.sticker_items.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let rx_px = vp_x_px + col as f32 * (card_w_px + gap_px);
            let y1 = cy_px + row as f32 * (card_h_px + gap_px);
            if y1 + card_h_px < vp_y_px - clip_margin_px || y1 > vp_bottom_px + clip_margin_px {
                continue;
            }
            let card_r = Rect::new(rx_px / s, y1 / s, card_w_dp, card_h_dp);
            let hit_idx = self.layout.sticker_cards.len();
            let hovered = self.hovered_sticker_idx == Some(hit_idx);

            let bg = if hovered {
                STICKER_CARD_HOVER_BG
            } else {
                STICKER_CARD_BG
            };
            list.rounded_rect(card_r, [8.0; 4], bg);

            let preview_key = sticker_preview_key(item);
            let url_req = if preview_key.is_empty() {
                None
            } else {
                Some(preview_key.clone())
            };
            match self.resolve_preview(list, snapshot, &preview_key, url_req, None) {
                PreviewDrawResult::Ready {
                    tex_id,
                    width,
                    height,
                } => {
                    let src_w = if width > 0 { width } else { item.width.max(1) } as f32;
                    let src_h = if height > 0 {
                        height
                    } else {
                        item.height.max(1)
                    } as f32;
                    let fit_scale = (inner_w_px / src_w).min(inner_h_px / src_h);
                    let fit_w_px = (src_w * fit_scale).round().clamp(1.0, inner_w_px);
                    let fit_h_px = (src_h * fit_scale).round().clamp(1.0, inner_h_px);
                    let fit_x_px = rx_px + pad_px + ((inner_w_px - fit_w_px) * 0.5).round();
                    let fit_y_px = y1 + pad_px + ((inner_h_px - fit_h_px) * 0.5).round();
                    let draw_r = Rect::new(fit_x_px / s, fit_y_px / s, fit_w_px / s, fit_h_px / s);
                    list.image(draw_r, tex_id, [0.0, 0.0, 1.0, 1.0], 4.0, 1.0);
                }
                PreviewDrawResult::Loading => {
                    draw_gif_placeholder(list, ts, card_r, "…", s);
                }
                PreviewDrawResult::Placeholder => {
                    draw_gif_placeholder(list, ts, card_r, "Стикер", s);
                }
            }

            if hovered {
                list.rounded_rect_border(card_r, [8.0; 4], 1.5, palette::ACCENT_FOCUS);
            } else {
                list.rounded_rect_border(card_r, [8.0; 4], 1.0, palette::BORDER.with_alpha(0.65));
            }

            self.layout.sticker_cards.push(StickerCardHit {
                rect: card_r,
                sticker_url: item.sticker_url.clone(),
                title: item.title.clone(),
            });
        }

        if loading_more {
            let load_y_px = cy_px + cards_h_px + bottom_pad_px;
            if load_y_px + loading_more_h_px >= vp_y_px - clip_margin_px
                && load_y_px <= vp_bottom_px + clip_margin_px
            {
                let mut lp = Paragraph::new(Wrap::Words);
                lp.push("Загрузка…", TextStyle::sans(12.0, palette::TEXT_MUTED));
                lp.layout(ts, grid_w_px / s, s);
                let lx_px = vp_x_px + ((grid_w_px - lp.max_line_width_px()) * 0.5).round();
                let ly_px = load_y_px + ((loading_more_h_px - lp.height_px() as f32) * 0.5).round();
                ts.draw_paragraph(list, &lp, lx_px / s, ly_px / s);
            }
        }

        self.sticker_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }
}
