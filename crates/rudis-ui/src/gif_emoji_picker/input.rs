//! Input handling for the unified GIF + Sticker + Emoji picker popover.

use std::time::Instant;

use rudis_core::ui_contract::CoreCommand;
use rudis_text::TextSystem;

use super::{GifEmojiPickerState, GifSubTab, PickerEventCtx, PickerEventOutcome, PickerTab};
use crate::chat_feed::EmojiPickerTarget;
use crate::widgets::{TextInputOutcome, rect_contains, safe_scale};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiInputEvent};

impl GifEmojiPickerState {
    /// Handles input events while the picker popover is open.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        ctx: PickerEventCtx<'_>,
        ts: &mut TextSystem,
        actions: &mut Vec<UiAction>,
    ) -> PickerEventOutcome {
        let PickerEventCtx {
            target,
            snapshot,
            reply_to,
            gif_btn_rect,
            emoji_btn_rect,
            emoji_cells,
            scale,
        } = ctx;
        let s = safe_scale(scale);
        let effective_tab = if target == EmojiPickerTarget::Composer {
            self.active_tab
        } else {
            PickerTab::Emojis
        };

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => PickerEventOutcome::Close,
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                let vp = self.layout.scroll_viewport_rect;
                let scroll_consumed = match effective_tab {
                    PickerTab::Gifs => self.gif_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s),
                    PickerTab::Stickers => {
                        self.sticker_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s)
                    }
                    PickerTab::Emojis => self.emoji_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s),
                };
                if scroll_consumed {
                    return PickerEventOutcome::Consumed;
                }

                self.hovered_tab = if self
                    .layout
                    .tab_gifs_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PickerTab::Gifs)
                } else if self
                    .layout
                    .tab_stickers_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PickerTab::Stickers)
                } else if self
                    .layout
                    .tab_emojis_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PickerTab::Emojis)
                } else {
                    None
                };

                self.hovered_subtab = if self
                    .layout
                    .subtab_categories_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(GifSubTab::Categories)
                } else if self
                    .layout
                    .subtab_trending_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(GifSubTab::Trending)
                } else if self
                    .layout
                    .subtab_favorites_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(GifSubTab::Favorites)
                } else {
                    None
                };

                self.hovered_gif_idx = None;
                self.hovered_gif_star_idx = None;
                self.hovered_category_idx = None;
                self.hovered_sticker_idx = None;
                self.hovered_emoji_idx = None;

                if rect_contains(vp, *x_dp, *y_dp) {
                    match effective_tab {
                        PickerTab::Gifs => {
                            self.hovered_category_idx = self
                                .layout
                                .gif_categories
                                .iter()
                                .position(|c| rect_contains(c.rect, *x_dp, *y_dp));
                            self.hovered_gif_star_idx = self
                                .layout
                                .gif_cards
                                .iter()
                                .position(|c| rect_contains(c.star_rect, *x_dp, *y_dp));
                            self.hovered_gif_idx = self
                                .layout
                                .gif_cards
                                .iter()
                                .position(|c| rect_contains(c.rect, *x_dp, *y_dp));
                        }
                        PickerTab::Stickers => {
                            self.hovered_sticker_idx = self
                                .layout
                                .sticker_cards
                                .iter()
                                .position(|c| rect_contains(c.rect, *x_dp, *y_dp));
                        }
                        PickerTab::Emojis => {
                            self.hovered_emoji_idx = emoji_cells
                                .iter()
                                .position(|(_, r)| rect_contains(*r, *x_dp, *y_dp));
                        }
                    }
                }

                if let Some(sr) = self.layout.search_input_rect {
                    self.search_input.handle_event(event, sr, ts, s);
                }
                PickerEventOutcome::Consumed
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                // Reset hovered indices so highlights never jump rows without MouseMove.
                self.hovered_emoji_idx = None;
                self.hovered_gif_idx = None;
                self.hovered_gif_star_idx = None;
                self.hovered_sticker_idx = None;
                self.hovered_category_idx = None;
                self.requested_promotion_keys.clear();

                if rect_contains(self.layout.scroll_viewport_rect, *x_dp, *y_dp) {
                    match effective_tab {
                        PickerTab::Gifs => self.gif_scroll.scroll_by(*delta_y_dp, s),
                        PickerTab::Stickers => self.sticker_scroll.scroll_by(*delta_y_dp, s),
                        PickerTab::Emojis => self.emoji_scroll.scroll_by(*delta_y_dp, s),
                    }
                }
                PickerEventOutcome::Consumed
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                ..
            } => {
                self.gif_scroll.handle_mouse_up();
                self.sticker_scroll.handle_mouse_up();
                self.emoji_scroll.handle_mouse_up();
                if let Some(sr) = self.layout.search_input_rect {
                    self.search_input.handle_event(event, sr, ts, s);
                }
                PickerEventOutcome::Consumed
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                // Allow clicking composer GIF / Emoji buttons directly to toggle or switch tabs,
                // but only when the click is outside the open picker card (which may overlap the
                // composer buttons on short viewports).
                let outside_card = self
                    .layout
                    .card_rect
                    .is_none_or(|r| !rect_contains(r, *x_dp, *y_dp));
                if target == EmojiPickerTarget::Composer && outside_card {
                    if rect_contains(gif_btn_rect, *x_dp, *y_dp) {
                        return PickerEventOutcome::ToggleComposerTab(PickerTab::Gifs);
                    }
                    if rect_contains(emoji_btn_rect, *x_dp, *y_dp) {
                        return PickerEventOutcome::ToggleComposerTab(PickerTab::Emojis);
                    }
                }

                // Scrollbar drag inside the picker.
                let vp = self.layout.scroll_viewport_rect;
                let scroll_down = match effective_tab {
                    PickerTab::Gifs => self.gif_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s),
                    PickerTab::Stickers => {
                        self.sticker_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s)
                    }
                    PickerTab::Emojis => self.emoji_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s),
                };
                if scroll_down {
                    return PickerEventOutcome::Consumed;
                }

                // Top tabs (Composer mode).
                if let Some(r) = self.layout.tab_gifs_rect
                    && rect_contains(r, *x_dp, *y_dp)
                {
                    if self.active_tab != PickerTab::Gifs {
                        let cmds = self.prepare_open(PickerTab::Gifs, Some(snapshot));
                        actions.extend(cmds.into_iter().map(UiAction::Core));
                    }
                    return PickerEventOutcome::Consumed;
                }
                if let Some(r) = self.layout.tab_stickers_rect
                    && rect_contains(r, *x_dp, *y_dp)
                {
                    if self.active_tab != PickerTab::Stickers {
                        let cmds = self.prepare_open(PickerTab::Stickers, Some(snapshot));
                        actions.extend(cmds.into_iter().map(UiAction::Core));
                    }
                    return PickerEventOutcome::Consumed;
                }
                if let Some(r) = self.layout.tab_emojis_rect
                    && rect_contains(r, *x_dp, *y_dp)
                {
                    if self.active_tab != PickerTab::Emojis {
                        let _ = self.prepare_open(PickerTab::Emojis, None);
                    }
                    return PickerEventOutcome::Consumed;
                }

                // Search input click.
                if let Some(sr) = self.layout.search_input_rect
                    && rect_contains(sr, *x_dp, *y_dp)
                {
                    self.search_input.handle_event(event, sr, ts, s);
                    return PickerEventOutcome::Consumed;
                } else {
                    self.search_input.set_focused(false);
                }

                match effective_tab {
                    PickerTab::Gifs => {
                        if let Some(r) = self.layout.subtab_categories_rect
                            && rect_contains(r, *x_dp, *y_dp)
                        {
                            self.gif_sub_tab = GifSubTab::Categories;
                            self.search_input.set_value("");
                            self.pending_gif_search_at = None;
                            self.last_requested_gif_page = None;
                            self.gif_scroll.set_offset_dp(0.0, s);
                            if !snapshot.gif_configured
                                || (!snapshot.gif_categories_loaded
                                    && !snapshot.gif_categories_loading)
                            {
                                actions.push(UiAction::Core(CoreCommand::LoadGifCategories));
                            }
                            return PickerEventOutcome::Consumed;
                        }
                        if let Some(r) = self.layout.subtab_trending_rect
                            && rect_contains(r, *x_dp, *y_dp)
                        {
                            let was_categories = self.gif_sub_tab == GifSubTab::Categories;
                            self.gif_sub_tab = GifSubTab::Trending;
                            self.pending_gif_search_at = None;
                            self.last_requested_gif_page = None;
                            if was_categories && !self.search_input.value().is_empty() {
                                self.search_input.set_value("");
                            }
                            self.gif_scroll.set_offset_dp(0.0, s);
                            let search_empty = self.search_input.value().trim().is_empty();
                            if !snapshot.gif_configured
                                || (search_empty
                                    && (!snapshot.gif_active_query.is_empty()
                                        || !snapshot.gif_query.is_empty()))
                                || (snapshot.gif_items.is_empty() && !snapshot.gif_loading)
                            {
                                actions.push(UiAction::Core(CoreCommand::LoadGifTrending));
                            }
                            return PickerEventOutcome::Consumed;
                        }
                        if let Some(r) = self.layout.subtab_favorites_rect
                            && rect_contains(r, *x_dp, *y_dp)
                        {
                            self.gif_sub_tab = GifSubTab::Favorites;
                            self.pending_gif_search_at = None;
                            self.last_requested_gif_page = None;
                            self.gif_scroll.set_offset_dp(0.0, s);
                            if !snapshot.gif_favorites_loaded {
                                actions.push(UiAction::Core(CoreCommand::LoadGifFavorites));
                            }
                            return PickerEventOutcome::Consumed;
                        }

                        if rect_contains(vp, *x_dp, *y_dp) {
                            // Category card click populates search and queries Klipy immediately.
                            if let Some(query) = self
                                .layout
                                .gif_categories
                                .iter()
                                .find(|c| rect_contains(c.rect, *x_dp, *y_dp))
                                .map(|c| c.query.clone())
                            {
                                self.search_input.set_value(query.as_str());
                                self.pending_gif_search_at = None;
                                self.last_requested_gif_page = None;
                                self.hovered_category_idx = None;
                                self.gif_scroll.set_offset_dp(0.0, s);
                                actions.push(UiAction::Core(CoreCommand::SearchGifs { query }));
                                return PickerEventOutcome::Consumed;
                            }
                            // GIF star button takes priority over sending.
                            for card in &self.layout.gif_cards {
                                if rect_contains(card.star_rect, *x_dp, *y_dp) {
                                    actions.push(UiAction::Core(CoreCommand::ToggleFavoriteGif {
                                        gif_key: card.gif_key.clone(),
                                        title: card.title.clone(),
                                        attachment_id: card.attachment_id,
                                        gif_url: card.gif_url.clone(),
                                        preview_url: card.preview_url.clone(),
                                        width: card.width,
                                        height: card.height,
                                    }));
                                    return PickerEventOutcome::Consumed;
                                }
                            }
                            for card in &self.layout.gif_cards {
                                if rect_contains(card.rect, *x_dp, *y_dp) {
                                    if let Some(chat_id) = snapshot.selected_chat_id {
                                        actions.push(UiAction::Core(CoreCommand::SendGif {
                                            chat_id,
                                            gif_url: if card.gif_url.is_empty() {
                                                None
                                            } else {
                                                Some(card.gif_url.clone())
                                            },
                                            attachment_id: card.attachment_id,
                                            title: if card.title.is_empty() {
                                                None
                                            } else {
                                                Some(card.title.clone())
                                            },
                                            gif_key: Some(card.gif_key.clone()),
                                            reply_to_id: reply_to,
                                        }));
                                        return PickerEventOutcome::GifSent;
                                    }
                                    return PickerEventOutcome::Consumed;
                                }
                            }
                        }
                    }
                    PickerTab::Stickers => {
                        if rect_contains(vp, *x_dp, *y_dp) {
                            for card in &self.layout.sticker_cards {
                                if rect_contains(card.rect, *x_dp, *y_dp) {
                                    if let Some(chat_id) = snapshot.selected_chat_id {
                                        actions.push(UiAction::Core(CoreCommand::SendSticker {
                                            chat_id,
                                            sticker_url: card.sticker_url.clone(),
                                            title: card.title.clone(),
                                            reply_to_id: reply_to,
                                        }));
                                        return PickerEventOutcome::StickerSent;
                                    }
                                    return PickerEventOutcome::Consumed;
                                }
                            }
                        }
                    }
                    PickerTab::Emojis => {
                        if rect_contains(vp, *x_dp, *y_dp) {
                            for &(emoji, r) in emoji_cells {
                                if rect_contains(r, *x_dp, *y_dp) {
                                    return PickerEventOutcome::EmojiPicked(emoji);
                                }
                            }
                        }
                    }
                }

                // Click outside card closes picker.
                if outside_card {
                    return PickerEventOutcome::Close;
                }
                PickerEventOutcome::Consumed
            }
            _ => {
                if let Some(sr) = self.layout.search_input_rect
                    && self.search_input.is_focused()
                {
                    let prev = self.search_input.value().to_string();
                    match self.search_input.handle_event(event, sr, ts, s) {
                        TextInputOutcome::Submitted => match effective_tab {
                            PickerTab::Gifs if self.gif_sub_tab != GifSubTab::Favorites => {
                                self.pending_gif_search_at = None;
                                self.last_requested_gif_page = None;
                                self.gif_scroll.set_offset_dp(0.0, s);
                                let query = self.search_input.value().trim().to_string();
                                if !(query.is_empty() && self.gif_sub_tab == GifSubTab::Categories)
                                {
                                    actions.push(UiAction::Core(CoreCommand::SearchGifs { query }));
                                }
                            }
                            PickerTab::Stickers => {
                                self.pending_sticker_search_at = None;
                                self.last_requested_sticker_page = None;
                                self.sticker_scroll.set_offset_dp(0.0, s);
                                let query = self.search_input.value().trim().to_string();
                                actions.push(UiAction::Core(CoreCommand::SearchStickers { query }));
                            }
                            _ => {}
                        },
                        TextInputOutcome::CopyToClipboard(t) => {
                            actions.push(UiAction::CopyToClipboard(t));
                        }
                        TextInputOutcome::RequestPaste => {
                            actions.push(UiAction::RequestPaste {
                                allow_attachments: false,
                            });
                        }
                        _ => {}
                    }
                    if self.search_input.value() != prev {
                        match effective_tab {
                            PickerTab::Gifs => {
                                self.gif_scroll.set_offset_dp(0.0, s);
                                self.last_requested_gif_page = None;
                                if self.gif_sub_tab == GifSubTab::Favorites
                                    || (self.gif_sub_tab == GifSubTab::Categories
                                        && self.search_input.value().trim().is_empty())
                                {
                                    self.pending_gif_search_at = None;
                                } else {
                                    self.pending_gif_search_at = Some(Instant::now());
                                }
                            }
                            PickerTab::Stickers => {
                                self.sticker_scroll.set_offset_dp(0.0, s);
                                self.last_requested_sticker_page = None;
                                self.pending_sticker_search_at = Some(Instant::now());
                            }
                            PickerTab::Emojis => {
                                self.emoji_scroll.set_offset_dp(0.0, s);
                            }
                        }
                    }
                }
                PickerEventOutcome::Consumed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Modifiers;
    use crate::gif_emoji_picker::{GifCardHit, StickerCardHit};
    use rudis_core::ui_contract::AppStateSnapshot;
    use rudis_draw::{Rect, TextureIds};
    use rudis_text::{BitmapEmojiRaster, EmptyFallback, TextSystem};
    use uuid::Uuid;

    fn make_text_system() -> TextSystem {
        TextSystem::new(
            Box::new(EmptyFallback),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        )
    }

    #[test]
    fn gif_and_sticker_click_without_selected_chat_consumes_without_sending() {
        let mut picker = GifEmojiPickerState::new();
        picker.active_tab = PickerTab::Gifs;
        picker.layout.card_rect = Some(Rect::new(0.0, 0.0, 420.0, 430.0));
        picker.layout.scroll_viewport_rect = Rect::new(0.0, 80.0, 420.0, 320.0);
        picker.layout.gif_cards.push(GifCardHit {
            rect: Rect::new(10.0, 90.0, 120.0, 100.0),
            star_rect: Rect::new(100.0, 92.0, 24.0, 24.0),
            gif_key: "klipy:cat".to_string(),
            title: "Cat".to_string(),
            attachment_id: None,
            gif_url: "https://example.test/cat.gif".to_string(),
            preview_url: "https://example.test/cat_preview.gif".to_string(),
            width: 200,
            height: 200,
        });
        picker.layout.sticker_cards.push(StickerCardHit {
            rect: Rect::new(10.0, 90.0, 120.0, 100.0),
            sticker_url: "https://example.test/wave.webp".to_string(),
            title: "Wave".to_string(),
        });

        let click = UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: 40.0,
            y_dp: 120.0,
            modifiers: Modifiers::default(),
        };
        let mut ts = make_text_system();

        // No selected chat: GIF click consumes without emitting SendGif.
        let snap_none = AppStateSnapshot::default();
        let mut actions = Vec::new();
        let outcome = picker.handle_event(
            &click,
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap_none,
                reply_to: Some(Uuid::new_v4()),
                gif_btn_rect: Rect::default(),
                emoji_btn_rect: Rect::default(),
                emoji_cells: &[],
                scale: 1.0,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(outcome, PickerEventOutcome::Consumed);
        assert!(actions.is_empty());

        // No selected chat: sticker click consumes without emitting SendSticker.
        picker.active_tab = PickerTab::Stickers;
        let outcome = picker.handle_event(
            &click,
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap_none,
                reply_to: Some(Uuid::new_v4()),
                gif_btn_rect: Rect::default(),
                emoji_btn_rect: Rect::default(),
                emoji_cells: &[],
                scale: 1.0,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(outcome, PickerEventOutcome::Consumed);
        assert!(actions.is_empty());

        // Selected chat present: sticker click sends and returns StickerSent.
        let chat_id = Uuid::new_v4();
        let snap_some = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        };
        let outcome = picker.handle_event(
            &click,
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap_some,
                reply_to: None,
                gif_btn_rect: Rect::default(),
                emoji_btn_rect: Rect::default(),
                emoji_cells: &[],
                scale: 1.0,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(outcome, PickerEventOutcome::StickerSent);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            actions[0],
            UiAction::Core(CoreCommand::SendSticker { chat_id: id, .. }) if id == chat_id
        ));

        // Selected chat present: GIF click sends and returns GifSent.
        picker.active_tab = PickerTab::Gifs;
        actions.clear();
        let outcome = picker.handle_event(
            &click,
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap_some,
                reply_to: None,
                gif_btn_rect: Rect::default(),
                emoji_btn_rect: Rect::default(),
                emoji_cells: &[],
                scale: 1.0,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(outcome, PickerEventOutcome::GifSent);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            actions[0],
            UiAction::Core(CoreCommand::SendGif { chat_id: id, .. }) if id == chat_id
        ));
    }
}
