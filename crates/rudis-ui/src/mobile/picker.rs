//! Mobile `GifEmojiPicker` panel (`03-chat-ime-gif.png`) living in the IME zone.
//!
//! Features:
//! - Three tabs in composer mode: `Гифки | Стикеры | Эмодзи`.
//! - `Гифки`: search (`Поиск GIF...`, 300 ms debounce), subtabs
//!   `Категории | Тренды | ★ Избранное (N)`, card grid with favorite star `★`,
//!   and `Powered by KLIPY` footer.
//! - `Стикеры`: search (`Поиск стикеров...`, 300 ms debounce), trends & search
//!   grid with infinite scroll, strictly NO categories and NO favorites/stars,
//!   and `Powered by KLIPY` footer.
//! - `Эмодзи`: local search (`Поиск эмодзи...`), «Часто используемые» +
//!   categorized vendored [`EMOJI_CATALOG`].
//! - Reaction mode (`PickerMode::Reaction`): header «Реакция», strictly only the
//!   `Эмодзи` tab is shown and switching to `Гифки` or `Стикеры` is blocked.

use std::collections::{HashMap, HashSet};

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::emoji_catalog::build_emoji_sections;
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{GestureDrag, GestureNodeId, GestureTarget, safe_mobile_scale};
use super::ime::{AutofillHint, ImeAction, ImeFieldId, ImeFieldSpec, ImeInputType, ImeLayer};
use super::{ImageCacheKey, ImageTextureCache};

/// Reserved `GestureNodeId` range for `MobilePicker`.
pub(crate) const PICKER_NODE_MIN: u64 = 30_000;
pub(crate) const PICKER_NODE_MAX: u64 = 39_999;

/// Search debounce duration for KLIPY GIF & sticker search (300 ms).
pub const PICKER_SEARCH_DEBOUNCE_NS: u64 = 300_000_000;

const NODE_TAB_GIFS: GestureNodeId = GestureNodeId(30_000);
const NODE_TAB_STICKERS: GestureNodeId = GestureNodeId(30_001);
const NODE_TAB_EMOJI: GestureNodeId = GestureNodeId(30_002);
const NODE_SEARCH_FIELD: GestureNodeId = GestureNodeId(30_003);
const NODE_SUBTAB_CATEGORIES: GestureNodeId = GestureNodeId(30_004);
const NODE_SUBTAB_TRENDS: GestureNodeId = GestureNodeId(30_005);
const NODE_SUBTAB_FAVORITES: GestureNodeId = GestureNodeId(30_006);
const NODE_DYNAMIC_BASE: u64 = 31_000;
const PICKER_SCROLL_DRAG: GestureNodeId = GestureNodeId(30_099);

/// Active operating mode of [`MobilePicker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerMode {
    #[default]
    Composer,
    Reaction {
        message_id: Uuid,
    },
}

/// Top-level tab of [`MobilePicker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerTab {
    #[default]
    Gifs,
    Stickers,
    Emoji,
}

/// Subtab inside [`PickerTab::Gifs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GifSubtab {
    Categories,
    #[default]
    Trends,
    Favorites,
}

/// Recorded layout geometry from the last render of [`MobilePicker`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobilePickerLayout {
    pub panel_rect: Rect,
    pub visible_tabs: Vec<PickerTab>,
    pub header_title: Option<String>,
    pub tab_gifs_rect: Option<Rect>,
    pub tab_stickers_rect: Option<Rect>,
    pub tab_emoji_rect: Option<Rect>,
    pub search_rect: Rect,
    pub search_placeholder: String,
    pub has_categories_subtab: bool,
    pub has_trends_subtab: bool,
    pub has_favorites_subtab: bool,
    pub subtab_categories_rect: Option<Rect>,
    pub subtab_trends_rect: Option<Rect>,
    pub subtab_favorites_rect: Option<Rect>,
    pub favorites_label: Option<String>,
    pub has_favorite_stars: bool,
    pub footer_text: Option<String>,
    pub item_rects: Vec<Rect>,
    pub star_rects: Vec<Rect>,
    pub category_rects: Vec<Rect>,
    pub emoji_rects: Vec<(&'static str, Rect)>,
}

/// Outcome of handling a tap inside [`MobilePicker`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PickerTapOutcome {
    pub commands: Vec<CoreCommand>,
    pub append_composer_text: Option<String>,
    pub set_picker_search_text: Option<String>,
    pub close_picker: bool,
    pub focus_field: Option<Option<ImeFieldId>>,
}

#[derive(Clone, Debug)]
enum PickerHitAction {
    SetTab(PickerTab),
    SetGifSubtab(GifSubtab),
    FocusSearch,
    PickCategory(String),
    SendGif {
        gif_key: String,
        gif_url: Option<String>,
        attachment_id: Option<Uuid>,
        title: String,
    },
    ToggleFavoriteGif {
        gif_key: String,
        title: String,
        attachment_id: Option<Uuid>,
        gif_url: String,
        preview_url: String,
        width: u32,
        height: u32,
    },
    SendSticker {
        sticker_url: String,
        title: String,
    },
    PickEmoji(&'static str),
}

/// Arguments for [`MobilePicker::render`].
pub(crate) struct PickerRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub images: &'a mut ImageTextureCache,
    pub snapshot: &'a AppStateSnapshot,
    pub panel_rect_px: Rect,
    pub search_text: &'a str,
    pub focused_field: Option<ImeFieldId>,
    pub native_ime_overlay: bool,
    pub scale: f32,
}

/// Stateful controller for the mobile `GifEmojiPicker`.
#[derive(Clone, Debug, Default)]
pub struct MobilePicker {
    mode: PickerMode,
    tab: PickerTab,
    gif_subtab: GifSubtab,
    scroll_y_px: f32,
    max_scroll_px: i32,
    pending_search: Option<(PickerTab, String, u64)>,
    hits: Vec<(GestureNodeId, Rect, PickerHitAction)>,
    layout: MobilePickerLayout,
}

impl MobilePicker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_composer(&mut self, tab: PickerTab) {
        self.mode = PickerMode::Composer;
        self.tab = tab;
        self.scroll_y_px = 0.0;
        self.pending_search = None;
    }

    pub fn open_reaction(&mut self, message_id: Uuid) {
        self.mode = PickerMode::Reaction { message_id };
        self.tab = PickerTab::Emoji;
        self.scroll_y_px = 0.0;
        self.pending_search = None;
    }

    pub fn reset(&mut self) {
        self.mode = PickerMode::Composer;
        self.tab = PickerTab::Gifs;
        self.gif_subtab = GifSubtab::Trends;
        self.scroll_y_px = 0.0;
        self.max_scroll_px = 0;
        self.pending_search = None;
        self.hits.clear();
        self.layout = MobilePickerLayout::default();
    }

    #[must_use]
    pub fn mode(&self) -> PickerMode {
        self.mode
    }

    #[must_use]
    pub fn tab(&self) -> PickerTab {
        match self.mode {
            PickerMode::Reaction { .. } => PickerTab::Emoji,
            PickerMode::Composer => self.tab,
        }
    }

    #[must_use]
    pub fn gif_subtab(&self) -> GifSubtab {
        self.gif_subtab
    }

    #[must_use]
    pub fn layout(&self) -> &MobilePickerLayout {
        &self.layout
    }

    /// Attempts to switch tabs. In [`PickerMode::Reaction`], non-Emoji tabs are
    /// ignored so GIFs and stickers are never reachable when picking a reaction.
    pub fn set_tab(&mut self, tab: PickerTab) {
        if matches!(self.mode, PickerMode::Reaction { .. }) && tab != PickerTab::Emoji {
            self.tab = PickerTab::Emoji;
            return;
        }
        if self.tab != tab {
            self.tab = tab;
            self.scroll_y_px = 0.0;
            self.pending_search = None;
        }
    }

    pub fn set_gif_subtab(&mut self, subtab: GifSubtab) {
        self.gif_subtab = subtab;
        self.scroll_y_px = 0.0;
    }

    #[must_use]
    pub fn scroll_y_px(&self) -> f32 {
        self.scroll_y_px
    }

    #[must_use]
    pub fn max_scroll_px(&self) -> i32 {
        self.max_scroll_px
    }

    pub fn set_scroll_y_px(&mut self, y_px: f32) {
        if y_px.is_finite() {
            self.scroll_y_px = y_px.clamp(0.0, self.max_scroll_px.max(0) as f32).round();
        }
    }

    pub fn scroll_by_px(&mut self, dy_px: f32) {
        if dy_px.is_finite() {
            self.scroll_y_px = (self.scroll_y_px + dy_px)
                .clamp(0.0, self.max_scroll_px.max(0) as f32)
                .round();
        }
    }

    /// Schedules a 300 ms debounced remote search when `PickerSearch` is edited
    /// on the `Гифки` or `Стикеры` tab. Emoji search is instant & local.
    pub fn on_search_edited(&mut self, query: &str, now_ns: u64) {
        let tab = self.tab();
        match tab {
            PickerTab::Gifs | PickerTab::Stickers => {
                if tab == PickerTab::Gifs && !query.trim().is_empty() {
                    self.gif_subtab = GifSubtab::Trends;
                }
                self.scroll_y_px = 0.0;
                self.pending_search = Some((
                    tab,
                    query.trim().to_owned(),
                    now_ns.saturating_add(PICKER_SEARCH_DEBOUNCE_NS),
                ));
            }
            PickerTab::Emoji => {
                self.scroll_y_px = 0.0;
                self.pending_search = None;
            }
        }
    }

    /// Returns the pending search debounce deadline, if any.
    #[must_use]
    pub fn next_deadline_ns(&self) -> Option<u64> {
        self.pending_search.as_ref().map(|(_, _, dl)| *dl)
    }

    /// Fires the debounced GIF/Sticker search command once 300 ms has elapsed.
    pub fn tick(&mut self, now_ns: u64) -> Option<CoreCommand> {
        let deadline = self.pending_search.as_ref().map(|(_, _, dl)| *dl)?;
        if now_ns < deadline {
            return None;
        }
        let (tab, query, _) = self.pending_search.take()?;
        match tab {
            PickerTab::Gifs => {
                if query.is_empty() {
                    Some(CoreCommand::LoadGifTrending)
                } else {
                    Some(CoreCommand::SearchGifs { query })
                }
            }
            PickerTab::Stickers => {
                if query.is_empty() {
                    Some(CoreCommand::LoadStickerTrending)
                } else {
                    Some(CoreCommand::SearchStickers { query })
                }
            }
            PickerTab::Emoji => None,
        }
    }

    /// Immediately flushes any pending debounced search command (used on IME submit).
    pub fn flush_pending_search(&mut self) -> Option<CoreCommand> {
        self.tick(u64::MAX)
    }

    /// Hit-tests `(x_px, y_px)` inside the picker panel.
    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32) -> Option<GestureTarget> {
        let s = safe_mobile_scale(scale);
        let x = x_px / s;
        let y = y_px / s;
        if !rect_contains(self.layout.panel_rect, x, y) {
            return None;
        }
        for (id, rect, _) in self.hits.iter().rev() {
            if rect_contains(*rect, x, y) {
                return Some(GestureTarget {
                    tap: Some(*id),
                    drag: GestureDrag::Scroll(PICKER_SCROLL_DRAG),
                    ..GestureTarget::default()
                });
            }
        }
        Some(GestureTarget {
            drag: GestureDrag::Scroll(PICKER_SCROLL_DRAG),
            ..GestureTarget::default()
        })
    }

    /// Handles a tap on a picker control or item.
    pub fn handle_tap(
        &mut self,
        node_id: GestureNodeId,
        chat_id: Uuid,
        reply_to_id: Option<Uuid>,
    ) -> PickerTapOutcome {
        let Some(action) = self
            .hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return PickerTapOutcome::default();
        };
        let mut out = PickerTapOutcome::default();
        match action {
            PickerHitAction::SetTab(tab) => {
                self.set_tab(tab);
                out.set_picker_search_text = Some(String::new());
                match self.tab() {
                    PickerTab::Gifs => out.commands.push(CoreCommand::LoadGifTrending),
                    PickerTab::Stickers => out.commands.push(CoreCommand::LoadStickerTrending),
                    PickerTab::Emoji => {}
                }
            }
            PickerHitAction::SetGifSubtab(subtab) => {
                self.set_gif_subtab(subtab);
                match subtab {
                    GifSubtab::Categories => out.commands.push(CoreCommand::LoadGifCategories),
                    GifSubtab::Favorites => out.commands.push(CoreCommand::LoadGifFavorites),
                    GifSubtab::Trends => out.commands.push(CoreCommand::LoadGifTrending),
                }
            }
            PickerHitAction::FocusSearch => {
                out.focus_field = Some(Some(ImeFieldId::PickerSearch));
            }
            PickerHitAction::PickCategory(query) => {
                self.gif_subtab = GifSubtab::Trends;
                self.scroll_y_px = 0.0;
                self.pending_search = None;
                out.set_picker_search_text = Some(query.clone());
                out.commands.push(CoreCommand::SearchGifs { query });
            }
            PickerHitAction::SendGif {
                gif_key,
                gif_url,
                attachment_id,
                title,
            } => {
                out.commands.push(CoreCommand::SendGif {
                    chat_id,
                    gif_url,
                    attachment_id,
                    title: Some(title),
                    gif_key: Some(gif_key),
                    reply_to_id,
                });
                out.close_picker = true;
            }
            PickerHitAction::ToggleFavoriteGif {
                gif_key,
                title,
                attachment_id,
                gif_url,
                preview_url,
                width,
                height,
            } => {
                out.commands.push(CoreCommand::ToggleFavoriteGif {
                    gif_key,
                    title,
                    attachment_id,
                    gif_url,
                    preview_url,
                    width,
                    height,
                });
            }
            PickerHitAction::SendSticker { sticker_url, title } => {
                out.commands.push(CoreCommand::SendSticker {
                    chat_id,
                    sticker_url,
                    title,
                    reply_to_id,
                });
                out.close_picker = true;
            }
            PickerHitAction::PickEmoji(emoji) => match self.mode {
                PickerMode::Composer => {
                    out.append_composer_text = Some(emoji.to_owned());
                }
                PickerMode::Reaction { message_id } => {
                    out.commands.push(CoreCommand::ToggleReaction {
                        chat_id,
                        message_id,
                        emoji: emoji.to_owned(),
                    });
                    out.close_picker = true;
                }
            },
        }
        out
    }

    /// Collects the layer-scoped [`ImeFieldSpec`] for `PickerSearch`.
    #[must_use]
    pub fn collect_ime_fields(
        &self,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        let r = self.layout.search_rect;
        if r.w <= 0.0 || r.h <= 0.0 {
            return Vec::new();
        }
        let s = safe_mobile_scale(scale);
        let rect_px = Rect::new(
            (r.x * s).round(),
            (r.y * s).round(),
            (r.w * s).round(),
            (r.h * s).round(),
        );
        let h_px = rect_px.h.round() as i32;
        vec![ImeFieldSpec {
            id: ImeFieldId::PickerSearch,
            layer: ImeLayer::Picker,
            rect_px,
            text: ime_texts
                .get(&ImeFieldId::PickerSearch)
                .cloned()
                .unwrap_or_default(),
            placeholder: self.layout.search_placeholder.clone(),
            input_type: ImeInputType::Search,
            ime_action: ImeAction::Search,
            autofill_hint: AutofillHint::None,
            focused: focused == Some(ImeFieldId::PickerSearch),
            multiline: false,
            min_height_px: h_px,
            max_height_px: h_px,
        }]
    }

    /// Renders the picker inside `panel_rect_px` and returns any lazy preview /
    /// infinite-scroll commands needed.
    pub(crate) fn render(&mut self, args: PickerRenderArgs<'_>) -> Vec<CoreCommand> {
        self.hits.clear();
        let mut commands = Vec::new();
        let s = safe_mobile_scale(args.scale);
        let panel = snap_rect(
            Rect::new(
                args.panel_rect_px.x / s,
                args.panel_rect_px.y / s,
                args.panel_rect_px.w / s,
                args.panel_rect_px.h / s,
            ),
            s,
        );
        args.list.rounded_rect(panel, [0.0; 4], palette::BG_PANEL);
        args.list.rounded_rect(
            Rect::new(panel.x, panel.y, panel.w, 1.0),
            [0.0; 4],
            palette::BORDER,
        );

        let active_tab = self.tab();
        let mut layout = MobilePickerLayout {
            panel_rect: panel,
            ..MobilePickerLayout::default()
        };

        let mut draw_ctx = PickerDrawCtx {
            list: args.list,
            text: args.text,
            images: args.images,
            snapshot: args.snapshot,
            s,
        };

        let mut cy = self.render_header(&mut draw_ctx, panel, active_tab, &mut layout);

        let search_placeholder = match active_tab {
            PickerTab::Gifs => "Поиск GIF...",
            PickerTab::Stickers => "Поиск стикеров...",
            PickerTab::Emoji => "Поиск эмодзи...",
        };
        let search_rect = snap_rect(
            Rect::new(panel.x + 12.0, cy, (panel.w - 24.0).max(80.0), 38.0),
            s,
        );
        draw_search_box(
            draw_ctx.list,
            draw_ctx.text,
            SearchBoxArgs {
                rect: search_rect,
                value: args.search_text,
                placeholder: search_placeholder,
                focused: args.focused_field == Some(ImeFieldId::PickerSearch),
                native_ime_overlay: args.native_ime_overlay,
                scale: s,
            },
        );
        self.hits
            .push((NODE_SEARCH_FIELD, search_rect, PickerHitAction::FocusSearch));
        layout.search_rect = search_rect;
        layout.search_placeholder = search_placeholder.to_owned();
        cy = (search_rect.bottom() + 8.0).round();

        if active_tab == PickerTab::Gifs {
            cy = self.render_gif_subtabs(&mut draw_ctx, panel, cy, &mut layout);
        }

        let footer_h = if active_tab == PickerTab::Emoji {
            8.0
        } else {
            24.0
        };
        let content_h = (panel.bottom() - cy - footer_h).max(40.0).round();
        let content_vp = snap_rect(
            Rect::new(panel.x + 12.0, cy, (panel.w - 24.0).max(80.0), content_h),
            s,
        );

        let chrome_hits_len = self.hits.len();
        draw_ctx.list.push_clip(content_vp);
        match active_tab {
            PickerTab::Gifs => {
                self.render_gif_content(&mut draw_ctx, content_vp, &mut layout, &mut commands);
            }
            PickerTab::Stickers => {
                self.render_sticker_content(&mut draw_ctx, content_vp, &mut layout, &mut commands);
            }
            PickerTab::Emoji => {
                self.render_emoji_content(&mut draw_ctx, args.search_text, content_vp, &mut layout);
            }
        }
        draw_ctx.list.pop_clip();

        // Clip scrolled content hits to content_vp and place header/search/subtabs hits last
        // so scrolled grid cells never intercept taps on header/search/subtabs.
        let mut clipped_body = Vec::with_capacity(self.hits.len());
        for (id, rect, action) in self.hits.drain(chrome_hits_len..) {
            if let Some(clipped) = intersect_rect(rect, content_vp) {
                clipped_body.push((id, clipped, action));
            }
        }
        let chrome_hits: Vec<_> = self.hits.drain(..).collect();
        self.hits = clipped_body;
        self.hits.extend(chrome_hits);

        if active_tab != PickerTab::Emoji {
            let footer_text = "Powered by KLIPY".to_owned();
            let fr = snap_rect(
                Rect::new(
                    panel.x,
                    (panel.bottom() - footer_h).round(),
                    panel.w,
                    footer_h,
                ),
                s,
            );
            draw_centered_text(
                draw_ctx.list,
                draw_ctx.text,
                fr,
                &footer_text,
                11.5,
                palette::TEXT_MUTED,
                s,
            );
            layout.footer_text = Some(footer_text);
        }

        self.layout = layout;
        commands
    }

    fn render_header(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        panel: Rect,
        active_tab: PickerTab,
        layout: &mut MobilePickerLayout,
    ) -> f32 {
        let s = ctx.s;
        let header_h = 40.0;
        let hy = (panel.y + 4.0).round();
        if matches!(self.mode, PickerMode::Reaction { .. }) {
            let title = "Реакция".to_owned();
            let r = snap_rect(
                Rect::new(panel.x + 12.0, hy, (panel.w - 24.0).max(80.0), header_h),
                s,
            );
            draw_left_text(ctx.list, ctx.text, r, &title, 15.0, palette::TEXT, s);
            layout.header_title = Some(title);
            layout.visible_tabs = vec![PickerTab::Emoji];
            layout.tab_emoji_rect = Some(r);
            return (hy + header_h + 4.0).round();
        }

        layout.visible_tabs = vec![PickerTab::Gifs, PickerTab::Stickers, PickerTab::Emoji];
        let tab_w = ((panel.w - 24.0) / 3.0).round();
        let tabs = [
            (PickerTab::Gifs, "Гифки", NODE_TAB_GIFS),
            (PickerTab::Stickers, "Стикеры", NODE_TAB_STICKERS),
            (PickerTab::Emoji, "Эмодзи", NODE_TAB_EMOJI),
        ];
        for (idx, (tab, label, node)) in tabs.into_iter().enumerate() {
            let r = snap_rect(
                Rect::new(panel.x + 12.0 + idx as f32 * tab_w, hy, tab_w, header_h),
                s,
            );
            let active = active_tab == tab;
            let color = if active {
                palette::TEXT
            } else {
                palette::TEXT_MUTED
            };
            draw_centered_text(ctx.list, ctx.text, r, label, 13.5, color, s);
            if active {
                let underline =
                    snap_rect(Rect::new(r.x + 8.0, r.bottom() - 2.0, r.w - 16.0, 2.0), s);
                ctx.list.rounded_rect(underline, [1.0; 4], palette::ACCENT);
            }
            self.hits.push((node, r, PickerHitAction::SetTab(tab)));
            match tab {
                PickerTab::Gifs => layout.tab_gifs_rect = Some(r),
                PickerTab::Stickers => layout.tab_stickers_rect = Some(r),
                PickerTab::Emoji => layout.tab_emoji_rect = Some(r),
            }
        }
        (hy + header_h + 6.0).round()
    }

    fn render_gif_subtabs(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        panel: Rect,
        cy: f32,
        layout: &mut MobilePickerLayout,
    ) -> f32 {
        let s = ctx.s;
        let favorites_count = ctx.snapshot.gif_favorites.len();
        let fav_label = if favorites_count > 0 {
            format!("★ Избранное ({favorites_count})")
        } else {
            "★ Избранное".to_owned()
        };
        let pill_h = 30.0;
        let gap = 8.0;
        let cat_r = snap_rect(Rect::new(panel.x + 12.0, cy, 96.0, pill_h), s);
        let tr_r = snap_rect(Rect::new(cat_r.right() + gap, cy, 84.0, pill_h), s);
        let fav_w = ((panel.right() - 12.0) - (tr_r.right() + gap)).clamp(108.0, 168.0);
        let fav_r = snap_rect(Rect::new(tr_r.right() + gap, cy, fav_w, pill_h), s);

        let items = [
            (
                GifSubtab::Categories,
                "Категории",
                cat_r,
                NODE_SUBTAB_CATEGORIES,
            ),
            (GifSubtab::Trends, "Тренды", tr_r, NODE_SUBTAB_TRENDS),
            (
                GifSubtab::Favorites,
                fav_label.as_str(),
                fav_r,
                NODE_SUBTAB_FAVORITES,
            ),
        ];
        for (subtab, label, rect, node) in items {
            let active = self.gif_subtab == subtab;
            let bg = if active {
                palette::ACCENT.with_alpha(0.32)
            } else {
                palette::SURFACE
            };
            ctx.list.rounded_rect(rect, [15.0; 4], bg);
            if active {
                ctx.list
                    .rounded_rect_border(rect, [15.0; 4], 1.0, palette::ACCENT);
            }
            let color = if active {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            draw_centered_text(ctx.list, ctx.text, rect, label, 12.5, color, s);
            self.hits
                .push((node, rect, PickerHitAction::SetGifSubtab(subtab)));
        }
        layout.has_categories_subtab = true;
        layout.has_trends_subtab = true;
        layout.has_favorites_subtab = true;
        layout.subtab_categories_rect = Some(cat_r);
        layout.subtab_trends_rect = Some(tr_r);
        layout.subtab_favorites_rect = Some(fav_r);
        layout.favorites_label = Some(fav_label);
        (cy + pill_h + 8.0).round()
    }

    fn render_gif_content(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        vp: Rect,
        layout: &mut MobilePickerLayout,
        commands: &mut Vec<CoreCommand>,
    ) {
        let s = ctx.s;
        let scroll_dp = self.scroll_y_px.round() / s;
        let grid = GridMetrics::new(vp, 3, 8.0, 92.0, scroll_dp, s);
        let mut next_node = NODE_DYNAMIC_BASE;

        if self.gif_subtab == GifSubtab::Categories {
            let cat_grid = GridMetrics::new(vp, 3, 8.0, 64.0, scroll_dp, s);
            let rows = ctx.snapshot.gif_categories.len().div_ceil(cat_grid.cols);
            self.max_scroll_px = ((rows as f32 * (cat_grid.cell_h + cat_grid.gap) - vp.h).max(0.0)
                * s)
                .round() as i32;
            for (idx, cat) in ctx.snapshot.gif_categories.iter().enumerate() {
                let r = cat_grid.cell_rect(idx);
                if r.bottom() < vp.y || r.y > vp.bottom() {
                    continue;
                }
                ctx.list.rounded_rect(r, [10.0; 4], palette::SURFACE);
                draw_centered_text(ctx.list, ctx.text, r, &cat.name, 12.5, palette::TEXT, s);
                layout.category_rects.push(r);
                self.hits.push((
                    GestureNodeId(next_node),
                    r,
                    PickerHitAction::PickCategory(cat.query.clone()),
                ));
                next_node += 1;
            }
            return;
        }

        if self.gif_subtab == GifSubtab::Favorites {
            self.render_gif_favorites(ctx, vp, &grid, layout, &mut next_node);
            return;
        }

        let fav_keys: HashSet<&str> = ctx
            .snapshot
            .gif_favorites
            .iter()
            .map(|f| f.gif_key.as_str())
            .collect();
        let rows = ctx.snapshot.gif_items.len().div_ceil(grid.cols);
        self.max_scroll_px =
            ((rows as f32 * (grid.cell_h + grid.gap) - vp.h).max(0.0) * s).round() as i32;

        for (idx, item) in ctx.snapshot.gif_items.iter().enumerate() {
            let r = grid.cell_rect(idx);
            if r.bottom() < vp.y || r.y > vp.bottom() {
                continue;
            }
            let is_fav = fav_keys.contains(item.id.as_str());
            draw_gif_card(ctx, r, &item.id, &item.title, is_fav);
            if !ctx.snapshot.gif_previews.contains_key(&item.id) && !item.preview_url.is_empty() {
                commands.push(CoreCommand::RequestGifPreview {
                    key: item.id.clone(),
                    url: Some(item.preview_url.clone()),
                    attachment_id: None,
                });
            }
            let star_r = star_button_rect(r, s);
            layout.item_rects.push(r);
            layout.star_rects.push(star_r);
            layout.has_favorite_stars = true;
            self.hits.push((
                GestureNodeId(next_node),
                r,
                PickerHitAction::SendGif {
                    gif_key: item.id.clone(),
                    gif_url: Some(item.gif_url.clone()),
                    attachment_id: None,
                    title: item.title.clone(),
                },
            ));
            next_node += 1;
            self.hits.push((
                GestureNodeId(next_node),
                star_r,
                PickerHitAction::ToggleFavoriteGif {
                    gif_key: item.id.clone(),
                    title: item.title.clone(),
                    attachment_id: None,
                    gif_url: item.gif_url.clone(),
                    preview_url: item.preview_url.clone(),
                    width: item.width,
                    height: item.height,
                },
            ));
            next_node += 1;
        }
        if ctx.snapshot.gif_has_next
            && !ctx.snapshot.gif_loading_more
            && self.max_scroll_px > 0
            && self.scroll_y_px >= (self.max_scroll_px as f32 - 80.0 * s)
        {
            commands.push(CoreCommand::LoadMoreGifs);
        }
    }

    fn render_gif_favorites(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        vp: Rect,
        grid: &GridMetrics,
        layout: &mut MobilePickerLayout,
        next_node: &mut u64,
    ) {
        let s = ctx.s;
        let rows = ctx.snapshot.gif_favorites.len().div_ceil(grid.cols);
        self.max_scroll_px =
            ((rows as f32 * (grid.cell_h + grid.gap) - vp.h).max(0.0) * s).round() as i32;
        for (idx, fav) in ctx.snapshot.gif_favorites.iter().enumerate() {
            let r = grid.cell_rect(idx);
            if r.bottom() < vp.y || r.y > vp.bottom() {
                continue;
            }
            draw_gif_card(ctx, r, &fav.gif_key, &fav.title, true);
            let star_r = star_button_rect(r, s);
            layout.item_rects.push(r);
            layout.star_rects.push(star_r);
            layout.has_favorite_stars = true;
            self.hits.push((
                GestureNodeId(*next_node),
                r,
                PickerHitAction::SendGif {
                    gif_key: fav.gif_key.clone(),
                    gif_url: Some(fav.gif_url.clone()),
                    attachment_id: fav.attachment_id,
                    title: fav.title.clone(),
                },
            ));
            *next_node += 1;
            self.hits.push((
                GestureNodeId(*next_node),
                star_r,
                PickerHitAction::ToggleFavoriteGif {
                    gif_key: fav.gif_key.clone(),
                    title: fav.title.clone(),
                    attachment_id: fav.attachment_id,
                    gif_url: fav.gif_url.clone(),
                    preview_url: fav.preview_url.clone(),
                    width: fav.width,
                    height: fav.height,
                },
            ));
            *next_node += 1;
        }
    }

    fn render_sticker_content(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        vp: Rect,
        layout: &mut MobilePickerLayout,
        commands: &mut Vec<CoreCommand>,
    ) {
        let s = ctx.s;
        let scroll_dp = self.scroll_y_px.round() / s;
        let grid = GridMetrics::new(vp, 3, 8.0, 92.0, scroll_dp, s);
        let rows = ctx.snapshot.sticker_items.len().div_ceil(grid.cols);
        self.max_scroll_px =
            ((rows as f32 * (grid.cell_h + grid.gap) - vp.h).max(0.0) * s).round() as i32;
        let mut next_node = NODE_DYNAMIC_BASE;

        for (idx, item) in ctx.snapshot.sticker_items.iter().enumerate() {
            let r = grid.cell_rect(idx);
            if r.bottom() < vp.y || r.y > vp.bottom() {
                continue;
            }
            ctx.list.rounded_rect(r, [10.0; 4], palette::SURFACE);
            if let Some(preview) = ctx.snapshot.gif_previews.get(&item.id)
                && let Some(decoded) = preview.decoded()
                && let Some(tid) = ctx.images.get_or_upload(
                    ImageCacheKey::Gif {
                        id: item.id.clone(),
                        frame_index: 0,
                    },
                    decoded.w,
                    decoded.h,
                    &decoded.rgba,
                    ctx.list,
                )
            {
                ctx.list.image(r, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
            } else {
                draw_centered_text(
                    ctx.list,
                    ctx.text,
                    r,
                    &item.title,
                    12.0,
                    palette::TEXT_SECONDARY,
                    s,
                );
                if !ctx.snapshot.gif_previews.contains_key(&item.id) && !item.preview_url.is_empty()
                {
                    commands.push(CoreCommand::RequestGifPreview {
                        key: item.id.clone(),
                        url: Some(item.preview_url.clone()),
                        attachment_id: None,
                    });
                }
            }
            layout.item_rects.push(r);
            self.hits.push((
                GestureNodeId(next_node),
                r,
                PickerHitAction::SendSticker {
                    sticker_url: item.sticker_url.clone(),
                    title: item.title.clone(),
                },
            ));
            next_node += 1;
        }

        if ctx.snapshot.sticker_has_next
            && !ctx.snapshot.sticker_loading_more
            && self.max_scroll_px > 0
            && self.scroll_y_px >= (self.max_scroll_px as f32 - 80.0 * s)
        {
            commands.push(CoreCommand::LoadMoreStickers);
        }
    }

    fn render_emoji_content(
        &mut self,
        ctx: &mut PickerDrawCtx<'_>,
        search_text: &str,
        vp: Rect,
        layout: &mut MobilePickerLayout,
    ) {
        let s = ctx.s;
        let query_lower = search_text.trim().to_lowercase();
        let sections = build_emoji_sections(&ctx.snapshot.settings.recent_emojis, &query_lower);
        let scroll_dp = self.scroll_y_px.round() / s;
        let cols = 7usize;
        let cell_w = (vp.w / cols as f32).max(32.0).round();
        let cell_h = 38.0;
        let header_h = 22.0;
        let mut cy = vp.y - scroll_dp;
        let mut next_node = NODE_DYNAMIC_BASE;

        for (title, emojis) in sections {
            let hr = snap_rect(Rect::new(vp.x, cy, vp.w, header_h), s);
            if hr.bottom() >= vp.y && hr.y <= vp.bottom() {
                draw_left_text(ctx.list, ctx.text, hr, title, 12.0, palette::TEXT_MUTED, s);
            }
            cy += header_h;
            for (idx, emoji) in emojis.iter().enumerate() {
                let col = idx % cols;
                let row = idx / cols;
                let r = snap_rect(
                    Rect::new(
                        vp.x + col as f32 * cell_w,
                        cy + row as f32 * cell_h,
                        cell_w,
                        cell_h,
                    ),
                    s,
                );
                if r.bottom() >= vp.y && r.y <= vp.bottom() {
                    draw_centered_text(ctx.list, ctx.text, r, emoji, 20.0, palette::TEXT, s);
                    layout.emoji_rects.push((*emoji, r));
                    self.hits.push((
                        GestureNodeId(next_node),
                        r,
                        PickerHitAction::PickEmoji(emoji),
                    ));
                    next_node += 1;
                }
            }
            let rows = emojis.len().div_ceil(cols);
            cy += rows as f32 * cell_h + 6.0;
        }
        let total_h = (cy + scroll_dp - vp.y).max(0.0);
        self.max_scroll_px = ((total_h - vp.h).max(0.0) * s).round() as i32;
    }
}

fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

struct PickerDrawCtx<'a> {
    list: &'a mut DrawList,
    text: &'a mut TextSystem,
    images: &'a mut ImageTextureCache,
    snapshot: &'a AppStateSnapshot,
    s: f32,
}

struct GridMetrics {
    vp: Rect,
    cols: usize,
    cell_w: f32,
    cell_h: f32,
    gap: f32,
    scroll_dp: f32,
    s: f32,
}

impl GridMetrics {
    fn new(vp: Rect, cols: usize, gap: f32, cell_h: f32, scroll_dp: f32, s: f32) -> Self {
        let cell_w = ((vp.w - gap * (cols as f32 - 1.0)) / cols as f32)
            .max(48.0)
            .round();
        Self {
            vp,
            cols,
            cell_w,
            cell_h,
            gap,
            scroll_dp,
            s,
        }
    }

    fn cell_rect(&self, idx: usize) -> Rect {
        let col = idx % self.cols;
        let row = idx / self.cols;
        snap_rect(
            Rect::new(
                self.vp.x + col as f32 * (self.cell_w + self.gap),
                self.vp.y + row as f32 * (self.cell_h + self.gap) - self.scroll_dp,
                self.cell_w,
                self.cell_h,
            ),
            self.s,
        )
    }
}

fn star_button_rect(card: Rect, s: f32) -> Rect {
    snap_rect(Rect::new(card.right() - 28.0, card.y + 4.0, 24.0, 24.0), s)
}

fn draw_gif_card(
    ctx: &mut PickerDrawCtx<'_>,
    rect: Rect,
    gif_key: &str,
    title: &str,
    is_favorite: bool,
) {
    let s = ctx.s;
    ctx.list.rounded_rect(rect, [10.0; 4], palette::SURFACE);
    if let Some(preview) = ctx.snapshot.gif_previews.get(gif_key)
        && let Some(decoded) = preview.decoded()
        && let Some(tid) = ctx.images.get_or_upload(
            ImageCacheKey::Gif {
                id: gif_key.to_owned(),
                frame_index: 0,
            },
            decoded.w,
            decoded.h,
            &decoded.rgba,
            ctx.list,
        )
    {
        ctx.list.image(rect, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
    } else if !title.is_empty() {
        draw_centered_text(
            ctx.list,
            ctx.text,
            rect,
            title,
            12.0,
            palette::TEXT_SECONDARY,
            s,
        );
    }
    let star_r = star_button_rect(rect, s);
    ctx.list
        .rounded_rect(star_r, [12.0; 4], palette::CODE_BG.with_alpha(0.7));
    let (glyph, color) = if is_favorite {
        ("★", palette::WARNING)
    } else {
        ("☆", palette::TEXT_MUTED)
    };
    draw_centered_text(ctx.list, ctx.text, star_r, glyph, 13.0, color, s);
}

struct SearchBoxArgs<'a> {
    rect: Rect,
    value: &'a str,
    placeholder: &'a str,
    focused: bool,
    native_ime_overlay: bool,
    scale: f32,
}

fn draw_search_box(list: &mut DrawList, ts: &mut TextSystem, args: SearchBoxArgs<'_>) {
    let rect = args.rect;
    list.rounded_rect(rect, [10.0; 4], palette::BG);
    let border = if args.focused {
        palette::ACCENT_FOCUS
    } else {
        palette::BORDER
    };
    list.rounded_rect_border(rect, [10.0; 4], 1.0, border);
    if args.native_ime_overlay {
        return;
    }
    let (shown, color) = if args.value.is_empty() {
        (args.placeholder, palette::TEXT_MUTED)
    } else {
        (args.value, palette::TEXT)
    };
    let text_r = Rect::new(rect.x + 12.0, rect.y, (rect.w - 24.0).max(20.0), rect.h);
    draw_left_text(list, ts, text_r, shown, 13.5, color, args.scale);
}

fn draw_centered_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    size: f32,
    color: rudis_draw::Color,
    scale: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, TextStyle::sans(size, color));
    p.layout(ts, rect.w.max(16.0), scale);
    let tw = p.max_line_width_px() / scale;
    let th = p.height_px() as f32 / scale;
    let x = round_px(rect.x + (rect.w - tw) * 0.5, scale) / scale;
    let y = round_px(rect.y + (rect.h - th) * 0.5, scale) / scale;
    ts.draw_paragraph(list, &p, x, y);
}

fn draw_left_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    size: f32,
    color: rudis_draw::Color,
    scale: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, TextStyle::sans(size, color));
    p.layout(ts, rect.w.max(16.0), scale);
    let th = p.height_px() as f32 / scale;
    let x = round_px(rect.x, scale) / scale;
    let y = round_px(rect.y + (rect.h - th) * 0.5, scale) / scale;
    ts.draw_paragraph(list, &p, x, y);
}
