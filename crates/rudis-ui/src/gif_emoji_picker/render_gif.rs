//! Popover shell, GIF categories grid, and GIF trending/search/favorites grid rendering.

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::FavoriteGifDto;
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use super::ui_parts::{
    draw_centered_message, draw_gif_placeholder, draw_gif_star_badge, draw_klipy_footer,
    draw_subtab_pill, draw_top_tab, measure_subtab_width,
};
use super::{
    COMPOSER_PICKER_H, COMPOSER_PICKER_W, GIF_CARD_GAP, GIF_CARD_H, GIF_CATEGORY_CARD_H,
    GIF_STAR_SIZE, GifCardHit, GifCategoryHit, GifEmojiPickerLayout, GifEmojiPickerState,
    GifSubTab, KLIPY_FOOTER_H, LOADING_MORE_ROW_H, PickerRenderCtx, PickerTab, PreviewDrawResult,
    REACTION_PICKER_H, REACTION_PICKER_W, SEARCH_INPUT_H, SUBTABS_H, TABS_BAR_H,
    favorite_preview_key, klipy_gif_key, klipy_preview_key,
};
use crate::chat_feed::EmojiPickerTarget;
use crate::emoji_catalog::{EmojiGridRenderCtx, render_emoji_grid};
use crate::widgets::{draw_card_with_fill, round_px, safe_scale, snap_dp, snap_rect};

struct GifGridItem {
    gif_key: String,
    preview_key: String,
    preview_url_req: Option<String>,
    attachment_id: Option<Uuid>,
    title: String,
    gif_url: String,
    preview_url: String,
    width: u32,
    height: u32,
}

impl GifEmojiPickerState {
    /// Renders the unified GIF + Sticker + Emoji picker popover.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        ctx: PickerRenderCtx<'_>,
        emoji_picker_rect_out: &mut Option<Rect>,
        emoji_cells_out: &mut Vec<(&'static str, Rect)>,
    ) {
        let PickerRenderCtx {
            snapshot,
            target,
            anchor,
            viewport,
        } = ctx;
        let s = safe_scale(viewport.scale);
        self.visible_animated_keys.clear();
        self.prune_evicted_textures(snapshot);
        self.flush_pending_texture_frees(list);

        let is_composer = target == EmojiPickerTarget::Composer;
        let pw = if is_composer {
            COMPOSER_PICKER_W
        } else {
            REACTION_PICKER_W
        };
        let ph = if is_composer {
            COMPOSER_PICKER_H
        } else {
            REACTION_PICKER_H
        };

        let vw = viewport.width_dp();
        let vh = viewport.height_dp();
        let px = (anchor.right() - pw).clamp(12.0, (vw - pw - 12.0).max(12.0));
        let py = (anchor.y - ph - 8.0).clamp(12.0, (vh - ph - 12.0).max(12.0));
        let card = snap_rect(Rect::new(px, py, pw, ph), s);
        draw_card_with_fill(list, card, 12.0, palette::SURFACE, palette::BORDER, s);

        self.layout = GifEmojiPickerLayout {
            card_rect: Some(card),
            ..GifEmojiPickerLayout::default()
        };
        *emoji_picker_rect_out = Some(card);
        emoji_cells_out.clear();

        let pad = 12.0;
        let mut cy = card.y;

        if is_composer {
            // Top tabs bar: Гифки | Стикеры | Эмодзи.
            let card_x_px = round_px(card.x, s);
            let card_w_px = round_px(card.w, s);
            let cy_px = round_px(cy, s);
            let tabs_h_px = round_px(TABS_BAR_H, s);
            let tab_w_px = (card_w_px / 3.0).floor();
            let tab_gifs = Rect::new(card_x_px / s, cy_px / s, tab_w_px / s, tabs_h_px / s);
            let tab_stickers = Rect::new(
                (card_x_px + tab_w_px) / s,
                cy_px / s,
                tab_w_px / s,
                tabs_h_px / s,
            );
            let tab_emojis = Rect::new(
                (card_x_px + tab_w_px * 2.0) / s,
                cy_px / s,
                (card_w_px - tab_w_px * 2.0).max(0.0) / s,
                tabs_h_px / s,
            );
            self.layout.tab_gifs_rect = Some(tab_gifs);
            self.layout.tab_stickers_rect = Some(tab_stickers);
            self.layout.tab_emojis_rect = Some(tab_emojis);

            draw_top_tab(
                list,
                ts,
                tab_gifs,
                "Гифки",
                self.active_tab == PickerTab::Gifs,
                self.hovered_tab == Some(PickerTab::Gifs),
                s,
            );
            draw_top_tab(
                list,
                ts,
                tab_stickers,
                "Стикеры",
                self.active_tab == PickerTab::Stickers,
                self.hovered_tab == Some(PickerTab::Stickers),
                s,
            );
            draw_top_tab(
                list,
                ts,
                tab_emojis,
                "Эмодзи",
                self.active_tab == PickerTab::Emojis,
                self.hovered_tab == Some(PickerTab::Emojis),
                s,
            );
            list.rect(
                snap_rect(Rect::new(card.x, cy + TABS_BAR_H - 1.0, card.w, 1.0), s),
                palette::BORDER,
            );
            cy = snap_dp(cy + TABS_BAR_H + 8.0, s);
        } else {
            // Compact reaction header.
            let mut tp = Paragraph::new(Wrap::Words);
            tp.push(
                "Реакция",
                TextStyle::sans_bold(12.5, palette::TEXT_SECONDARY),
            );
            tp.layout(ts, card.w - pad * 2.0, s);
            ts.draw_paragraph(list, &tp, snap_dp(card.x + pad, s), snap_dp(cy + 10.0, s));
            cy = snap_dp(cy + 32.0, s);
        }

        // Search bar.
        let search_r = snap_rect(
            Rect::new(
                card.x + pad,
                cy,
                (card.w - pad * 2.0).max(80.0),
                SEARCH_INPUT_H,
            ),
            s,
        );
        self.layout.search_input_rect = Some(search_r);
        self.search_input.render(list, ts, search_r, s);
        cy = snap_dp(search_r.bottom() + 8.0, s);

        let effective_tab = if is_composer {
            self.active_tab
        } else {
            PickerTab::Emojis
        };

        match effective_tab {
            PickerTab::Gifs => {
                let deduped_favorites =
                    rudis_core::dedup_favorite_gifs(snapshot.gif_favorites.clone());
                let fav_label = if deduped_favorites.is_empty() {
                    "Избранное".to_string()
                } else {
                    format!("Избранное ({})", deduped_favorites.len())
                };
                let cat_w = measure_subtab_width(ts, "Категории", s);
                let tr_w = measure_subtab_width(ts, "Тренды", s);
                let fv_w = measure_subtab_width(ts, &fav_label, s);
                let cat_r = snap_rect(Rect::new(card.x + pad, cy, cat_w, SUBTABS_H - 4.0), s);
                let tr_r = snap_rect(Rect::new(cat_r.right() + 6.0, cy, tr_w, SUBTABS_H - 4.0), s);
                let fv_r = snap_rect(Rect::new(tr_r.right() + 6.0, cy, fv_w, SUBTABS_H - 4.0), s);
                self.layout.subtab_categories_rect = Some(cat_r);
                self.layout.subtab_trending_rect = Some(tr_r);
                self.layout.subtab_favorites_rect = Some(fv_r);

                draw_subtab_pill(
                    list,
                    ts,
                    cat_r,
                    "Категории",
                    self.gif_sub_tab == GifSubTab::Categories,
                    self.hovered_subtab == Some(GifSubTab::Categories),
                    s,
                );
                draw_subtab_pill(
                    list,
                    ts,
                    tr_r,
                    "Тренды",
                    self.gif_sub_tab == GifSubTab::Trending,
                    self.hovered_subtab == Some(GifSubTab::Trending),
                    s,
                );
                draw_subtab_pill(
                    list,
                    ts,
                    fv_r,
                    &fav_label,
                    self.gif_sub_tab == GifSubTab::Favorites,
                    self.hovered_subtab == Some(GifSubTab::Favorites),
                    s,
                );
                cy = snap_dp(cy + SUBTABS_H + 4.0, s);

                let footer_r = snap_rect(
                    Rect::new(
                        card.x,
                        card.bottom() - KLIPY_FOOTER_H,
                        card.w,
                        KLIPY_FOOTER_H,
                    ),
                    s,
                );
                self.layout.klipy_footer_rect = Some(footer_r);

                let vp = snap_rect(
                    Rect::new(
                        card.x + pad,
                        cy,
                        (card.w - pad * 2.0).max(80.0),
                        (footer_r.y - 4.0 - cy).max(40.0),
                    ),
                    s,
                );
                self.layout.scroll_viewport_rect = vp;

                if self.gif_sub_tab == GifSubTab::Categories
                    && self.search_input.value().trim().is_empty()
                {
                    self.render_gif_categories_grid(list, ts, snapshot, vp, s);
                } else {
                    self.render_gif_grid(list, ts, snapshot, &deduped_favorites, vp, s);
                }
                draw_klipy_footer(list, ts, footer_r, s);
            }
            PickerTab::Stickers => {
                let footer_r = snap_rect(
                    Rect::new(
                        card.x,
                        card.bottom() - KLIPY_FOOTER_H,
                        card.w,
                        KLIPY_FOOTER_H,
                    ),
                    s,
                );
                self.layout.klipy_footer_rect = Some(footer_r);

                let vp = snap_rect(
                    Rect::new(
                        card.x + pad,
                        cy,
                        (card.w - pad * 2.0).max(80.0),
                        (footer_r.y - 4.0 - cy).max(40.0),
                    ),
                    s,
                );
                self.layout.scroll_viewport_rect = vp;
                self.render_sticker_grid(list, ts, snapshot, vp, s);
                draw_klipy_footer(list, ts, footer_r, s);
            }
            PickerTab::Emojis => {
                let vp = snap_rect(
                    Rect::new(
                        card.x + pad,
                        cy,
                        (card.w - pad * 2.0).max(80.0),
                        (card.bottom() - 10.0 - cy).max(40.0),
                    ),
                    s,
                );
                self.layout.scroll_viewport_rect = vp;
                let query = self.search_input.value().to_string();
                render_emoji_grid(
                    EmojiGridRenderCtx {
                        emoji_scroll: &mut self.emoji_scroll,
                        hovered_emoji_idx: self.hovered_emoji_idx,
                        search_query: &query,
                        snapshot,
                        vp,
                        scale: s,
                    },
                    list,
                    ts,
                    emoji_cells_out,
                );
            }
        }
    }

    fn render_gif_categories_grid(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        vp: Rect,
        s: f32,
    ) {
        if !snapshot.gif_configured {
            draw_centered_message(
                list,
                ts,
                vp,
                "Каталог GIF не настроен на сервере\nДобавьте переменную RUDIS_KLIPY_API_KEY",
                palette::TEXT_MUTED,
                s,
            );
            self.gif_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }
        if snapshot.gif_categories_loading && snapshot.gif_categories.is_empty() {
            draw_centered_message(
                list,
                ts,
                vp,
                "Загрузка категорий…",
                palette::TEXT_SECONDARY,
                s,
            );
            self.gif_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }
        if let Some(err) = snapshot.gif_categories_error.as_deref()
            && snapshot.gif_categories.is_empty()
        {
            draw_centered_message(list, ts, vp, err, palette::ERROR, s);
            self.gif_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }
        if snapshot.gif_categories.is_empty() {
            draw_centered_message(list, ts, vp, "Категории не найдены", palette::TEXT_MUTED, s);
            self.gif_scroll.set_bounds(vp.h, vp.h, s);
            return;
        }

        let cols = 2usize;
        let rows = snapshot.gif_categories.len().div_ceil(cols);
        let card_h_px = round_px(GIF_CATEGORY_CARD_H, s);
        let gap_px = round_px(GIF_CARD_GAP, s);
        let bottom_pad_px = round_px(4.0, s);
        let clip_margin_px = round_px(4.0, s);
        let total_h_px = (rows as f32 * (card_h_px + gap_px) - gap_px).max(0.0) + bottom_pad_px;
        self.gif_scroll.set_bounds(vp.h, total_h_px / s, s);
        let scroll_off_px = self.gif_scroll.offset_px(s);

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
        let card_w_px = ((grid_w_px - gap_px) * 0.5).floor().max(round_px(40.0, s));
        let card_w_dp = card_w_px / s;
        let card_h_dp = card_h_px / s;
        let cy_px = vp_y_px - scroll_off_px;

        list.push_clip(vp);
        for (idx, cat) in snapshot.gif_categories.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let rx_px = vp_x_px + col as f32 * (card_w_px + gap_px);
            let y1 = cy_px + row as f32 * (card_h_px + gap_px);
            if y1 + card_h_px < vp_y_px - clip_margin_px || y1 > vp_bottom_px + clip_margin_px {
                continue;
            }
            let card_r = Rect::new(rx_px / s, y1 / s, card_w_dp, card_h_dp);
            let hit_idx = self.layout.gif_categories.len();
            let hovered = self.hovered_category_idx == Some(hit_idx);

            list.rounded_rect(card_r, [8.0; 4], palette::CODE_BG);

            if !cat.preview_url.is_empty() {
                match self.resolve_preview(
                    list,
                    snapshot,
                    &cat.preview_url,
                    Some(cat.preview_url.clone()),
                    None,
                ) {
                    PreviewDrawResult::Ready { tex_id, .. } => {
                        list.image(card_r, tex_id, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
                    }
                    PreviewDrawResult::Loading | PreviewDrawResult::Placeholder => {}
                }
            }

            // Dark translucent scrim so white category title stays legible over any image.
            let scrim_alpha = if hovered { 0.44 } else { 0.56 };
            list.rounded_rect(
                card_r,
                [8.0; 4],
                Color::hex(0x0E1016).with_alpha(scrim_alpha),
            );

            let mut label = Paragraph::new(Wrap::Words);
            label.push(&cat.name, TextStyle::sans_bold(13.0, palette::TEXT));
            label.layout(ts, (card_w_dp - 16.0).max(24.0), s);
            let tx_px = rx_px + ((card_w_px - label.max_line_width_px()) * 0.5).round();
            let ty_px = y1 + ((card_h_px - label.height_px() as f32) * 0.5).round();
            ts.draw_paragraph(list, &label, tx_px / s, ty_px / s);

            let border_color = if hovered {
                palette::ACCENT_FOCUS
            } else {
                palette::BORDER
            };
            list.rounded_rect_border(
                card_r,
                [8.0; 4],
                if hovered { 1.5 } else { 1.0 },
                border_color,
            );

            self.layout.gif_categories.push(GifCategoryHit {
                rect: card_r,
                name: cat.name.clone(),
                query: cat.query.clone(),
            });
        }
        self.gif_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }

    fn render_gif_grid(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        deduped_favorites: &[FavoriteGifDto],
        vp: Rect,
        s: f32,
    ) {
        let search_trimmed = self.search_input.value().trim();
        let query_lower = search_trimmed.to_lowercase();
        let is_favorites = self.gif_sub_tab == GifSubTab::Favorites;
        let entries: Vec<GifGridItem> = if !is_favorites {
            if !snapshot.gif_configured {
                draw_centered_message(
                    list,
                    ts,
                    vp,
                    "Каталог GIF не настроен на сервере\nДобавьте переменную RUDIS_KLIPY_API_KEY",
                    palette::TEXT_MUTED,
                    s,
                );
                self.gif_scroll.set_bounds(vp.h, vp.h, s);
                return;
            }
            let query_mismatch = snapshot.gif_query != search_trimmed;
            if (snapshot.gif_loading && (snapshot.gif_items.is_empty() || query_mismatch))
                || (query_mismatch && self.pending_gif_search_at.is_none())
            {
                draw_centered_message(list, ts, vp, "Загрузка GIF…", palette::TEXT_SECONDARY, s);
                self.gif_scroll.set_bounds(vp.h, vp.h, s);
                return;
            }
            if let Some(err) = snapshot.gif_error.as_deref()
                && snapshot.gif_items.is_empty()
            {
                draw_centered_message(list, ts, vp, err, palette::ERROR, s);
                self.gif_scroll.set_bounds(vp.h, vp.h, s);
                self.last_requested_gif_page = None;
                return;
            }
            if snapshot.gif_items.is_empty() {
                draw_centered_message(list, ts, vp, "Ничего не найдено", palette::TEXT_MUTED, s);
                self.gif_scroll.set_bounds(vp.h, vp.h, s);
                return;
            }
            snapshot
                .gif_items
                .iter()
                .map(|item| {
                    let preview_key = klipy_preview_key(item);
                    let gif_key = klipy_gif_key(item);
                    GifGridItem {
                        gif_key,
                        preview_key: preview_key.clone(),
                        preview_url_req: if preview_key.is_empty() {
                            None
                        } else {
                            Some(preview_key)
                        },
                        attachment_id: None,
                        title: item.title.clone(),
                        gif_url: item.gif_url.clone(),
                        preview_url: item.preview_url.clone(),
                        width: item.width,
                        height: item.height,
                    }
                })
                .collect()
        } else {
            let filtered: Vec<&FavoriteGifDto> = deduped_favorites
                .iter()
                .filter(|fav| {
                    query_lower.is_empty()
                        || fav.title.to_lowercase().contains(&query_lower)
                        || fav.gif_key.to_lowercase().contains(&query_lower)
                })
                .collect();
            if filtered.is_empty() {
                let msg = if !snapshot.gif_favorites_loaded && deduped_favorites.is_empty() {
                    "Загрузка избранного…"
                } else if !query_lower.is_empty() && !deduped_favorites.is_empty() {
                    "В избранном ничего не найдено"
                } else {
                    "Нет избранных GIF\nНажмите ★ на любой GIF в пикере или чате"
                };
                draw_centered_message(list, ts, vp, msg, palette::TEXT_MUTED, s);
                self.gif_scroll.set_bounds(vp.h, vp.h, s);
                return;
            }
            filtered
                .into_iter()
                .map(|fav| {
                    let preview_key = favorite_preview_key(fav);
                    let preview_url_req = if fav.attachment_id.is_some() {
                        None
                    } else if !preview_key.is_empty() {
                        Some(preview_key.clone())
                    } else {
                        None
                    };
                    GifGridItem {
                        gif_key: fav.gif_key.clone(),
                        preview_key,
                        preview_url_req,
                        attachment_id: fav.attachment_id,
                        title: fav.title.clone(),
                        gif_url: fav.gif_url.clone(),
                        preview_url: fav.preview_url.clone(),
                        width: fav.width,
                        height: fav.height,
                    }
                })
                .collect()
        };

        let cols = 2usize;
        let rows = entries.len().div_ceil(cols);
        let card_h_px = round_px(GIF_CARD_H, s);
        let gap_px = round_px(GIF_CARD_GAP, s);
        let bottom_pad_px = round_px(4.0, s);
        let loading_more = !is_favorites && snapshot.gif_loading_more;
        let loading_more_h_px = if loading_more {
            round_px(LOADING_MORE_ROW_H, s)
        } else {
            0.0
        };
        let clip_margin_px = round_px(4.0, s);

        let cards_h_px = (rows as f32 * (card_h_px + gap_px) - gap_px).max(0.0);
        let total_h_px = cards_h_px + bottom_pad_px + loading_more_h_px;
        self.gif_scroll.set_bounds(vp.h, total_h_px / s, s);
        let scroll_off_px = self.gif_scroll.offset_px(s);

        // Infinite scroll trigger on Trending and search results.
        if !is_favorites
            && snapshot.gif_configured
            && snapshot.gif_has_next
            && !snapshot.gif_loading
            && !snapshot.gif_loading_more
        {
            let trigger_threshold_dp = 2.0 * (GIF_CARD_H + GIF_CARD_GAP);
            let remaining_dp = self.gif_scroll.max_scroll_dp() - self.gif_scroll.offset_dp(s);
            if remaining_dp >= trigger_threshold_dp {
                if snapshot.gif_error.is_some()
                    && self.last_requested_gif_page == Some(snapshot.gif_next_page)
                {
                    self.last_requested_gif_page = None;
                }
            } else if self.last_requested_gif_page != Some(snapshot.gif_next_page) {
                self.last_requested_gif_page = Some(snapshot.gif_next_page);
                self.pending_commands.push(CoreCommand::LoadMoreGifs);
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
        let card_w_px = ((grid_w_px - gap_px) * 0.5).floor().max(round_px(40.0, s));
        let card_w_dp = card_w_px / s;
        let card_h_dp = card_h_px / s;
        let star_sz_px = round_px(GIF_STAR_SIZE, s);
        let star_pad_px = round_px(6.0, s);
        let cy_px = vp_y_px - scroll_off_px;

        list.push_clip(vp);
        for (idx, item) in entries.into_iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let rx_px = vp_x_px + col as f32 * (card_w_px + gap_px);
            let y1 = cy_px + row as f32 * (card_h_px + gap_px);
            if y1 + card_h_px < vp_y_px - clip_margin_px || y1 > vp_bottom_px + clip_margin_px {
                continue;
            }
            let card_r = Rect::new(rx_px / s, y1 / s, card_w_dp, card_h_dp);
            let hit_idx = self.layout.gif_cards.len();
            let card_hovered = self.hovered_gif_idx == Some(hit_idx);
            let star_hovered = self.hovered_gif_star_idx == Some(hit_idx);

            list.rounded_rect(card_r, [8.0; 4], palette::CODE_BG);

            match self.resolve_preview(
                list,
                snapshot,
                &item.preview_key,
                item.preview_url_req,
                item.attachment_id,
            ) {
                PreviewDrawResult::Ready { tex_id, .. } => {
                    list.image(card_r, tex_id, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
                }
                PreviewDrawResult::Loading => {
                    draw_gif_placeholder(list, ts, card_r, "…", s);
                }
                PreviewDrawResult::Placeholder => {
                    draw_gif_placeholder(list, ts, card_r, "GIF", s);
                }
            }

            let border_color = if card_hovered {
                palette::ACCENT_FOCUS
            } else {
                palette::BORDER
            };
            list.rounded_rect_border(
                card_r,
                [8.0; 4],
                if card_hovered { 1.5 } else { 1.0 },
                border_color,
            );

            // Star button in top-right corner of the GIF card.
            let item_url_norm = rudis_core::normalize_gif_url_key(&item.gif_url);
            let is_fav = deduped_favorites.iter().any(|f| {
                f.gif_key == item.gif_key
                    || (item_url_norm.is_some()
                        && rudis_core::normalize_gif_url_key(&f.gif_url) == item_url_norm)
                    || (item.attachment_id.is_some() && f.attachment_id == item.attachment_id)
            });
            let star_r = Rect::new(
                (rx_px + card_w_px - star_sz_px - star_pad_px) / s,
                (y1 + star_pad_px) / s,
                star_sz_px / s,
                star_sz_px / s,
            );
            draw_gif_star_badge(list, ts, star_r, is_fav, card_hovered, star_hovered, s);

            self.layout.gif_cards.push(GifCardHit {
                rect: card_r,
                star_rect: star_r,
                gif_key: item.gif_key,
                title: item.title,
                attachment_id: item.attachment_id,
                gif_url: item.gif_url,
                preview_url: item.preview_url,
                width: item.width,
                height: item.height,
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

        self.gif_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }
}
