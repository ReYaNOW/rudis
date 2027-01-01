//! Unified GIF + Sticker + Emoji picker popover: tabs (`Гифки` | `Стикеры` | `Эмодзи`),
//! search input with 300ms debounce for GIFs and stickers and instant Russian/English
//! filtering for emojis, categorized/trending/favorites GIF grids with two-level preview
//! cache and `★` favorites, 3-column sticker grid, `Powered by KLIPY` attribution footer,
//! and categorized 64-emoji vendored grid with `Часто используемые`.

mod input;
mod render_gif;
mod render_stickers;
mod ui_parts;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand, GifPreviewState};
use rudis_draw::{DrawList, Rect, TextureId};
use rudis_media::DecodedRgba;
use rudis_proto::{FavoriteGifDto, GifItemDto, StickerItemDto};
use uuid::Uuid;

use crate::chat_feed::EmojiPickerTarget;
pub use crate::emoji_catalog::{
    EMOJI_CATALOG, EmojiCategory, EmojiMeta, RECENT_EMOJIS_MAX, update_recent_emojis,
};
use crate::widgets::{
    ScrollArea, TextInput, apply_pointer_cursor, apply_text_cursor, rect_contains,
};
use crate::{UiCursor, Viewport};

pub(crate) use ui_parts::{draw_composer_gif_button, draw_gif_star_badge};

/// Base texture ID for GIF/sticker picker preview textures
/// (disjoint from chat feed `0x4000_0000` and call panel `0x5000_0000`).
const GIF_TEX_BASE: u32 = 0x6000_0000;
/// Debounce delay before dispatching `CoreCommand::SearchGifs` / `SearchStickers`.
const GIF_SEARCH_DEBOUNCE_MS: u64 = 300;

const COMPOSER_PICKER_W: f32 = 420.0;
const COMPOSER_PICKER_H: f32 = 430.0;
const REACTION_PICKER_W: f32 = 348.0;
const REACTION_PICKER_H: f32 = 430.0;
const TABS_BAR_H: f32 = 38.0;
const SEARCH_INPUT_H: f32 = 34.0;
const SUBTABS_H: f32 = 30.0;
const KLIPY_FOOTER_H: f32 = 24.0;
const GIF_CARD_H: f32 = 112.0;
const GIF_CATEGORY_CARD_H: f32 = 88.0;
const GIF_CARD_GAP: f32 = 8.0;
const GIF_STAR_SIZE: f32 = 24.0;
const STICKER_CARD_H: f32 = 118.0;
const STICKER_CARD_GAP: f32 = 8.0;
const STICKER_CARD_PAD: f32 = 6.0;
const LOADING_MORE_ROW_H: f32 = 28.0;

/// Active top-level tab in the composer picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerTab {
    Gifs,
    Stickers,
    Emojis,
}

/// Active sub-tab inside the GIFs tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GifSubTab {
    Categories,
    Trending,
    Favorites,
}

/// Canonical `gif_key` for a Klipy catalog item (URL-safe path segment, ≤ 64 chars).
pub fn klipy_gif_key(item: &GifItemDto) -> String {
    let trimmed = item.id.trim();
    let valid_id = !trimmed.is_empty()
        && trimmed.len() <= 58
        && trimmed != "."
        && trimmed != ".."
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'));
    if valid_id {
        format!("klipy:{trimmed}")
    } else {
        let source = if !trimmed.is_empty() {
            trimmed
        } else {
            item.gif_url.trim()
        };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in source.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!("klipy:url_{hash:016x}")
    }
}

/// Returns the preview cache key for a Klipy GIF item.
pub fn klipy_preview_key(item: &GifItemDto) -> String {
    if !item.preview_url.is_empty() {
        item.preview_url.clone()
    } else {
        item.gif_url.clone()
    }
}

/// Returns the preview cache key for a favorite GIF.
pub fn favorite_preview_key(fav: &FavoriteGifDto) -> String {
    if let Some(id) = fav.attachment_id {
        format!("att:{id}")
    } else if !fav.preview_url.is_empty() {
        fav.preview_url.clone()
    } else {
        fav.gif_url.clone()
    }
}

/// Returns the preview cache key for a Klipy sticker item.
pub fn sticker_preview_key(item: &StickerItemDto) -> String {
    if !item.preview_url.is_empty() {
        item.preview_url.clone()
    } else {
        item.sticker_url.clone()
    }
}

/// Hit-box for one GIF card and its `★` button inside the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct GifCardHit {
    pub rect: Rect,
    pub star_rect: Rect,
    pub gif_key: String,
    pub title: String,
    pub attachment_id: Option<Uuid>,
    pub gif_url: String,
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
}

/// Hit-box for one GIF category card inside the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct GifCategoryHit {
    pub rect: Rect,
    pub name: String,
    pub query: String,
}

/// Hit-box for one sticker card inside the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct StickerCardHit {
    pub rect: Rect,
    pub sticker_url: String,
    pub title: String,
}

/// Recorded hit-boxes for the unified GIF + Sticker + Emoji picker popover.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GifEmojiPickerLayout {
    pub card_rect: Option<Rect>,
    pub tab_gifs_rect: Option<Rect>,
    pub tab_stickers_rect: Option<Rect>,
    pub tab_emojis_rect: Option<Rect>,
    pub search_input_rect: Option<Rect>,
    pub subtab_categories_rect: Option<Rect>,
    pub subtab_trending_rect: Option<Rect>,
    pub subtab_favorites_rect: Option<Rect>,
    pub klipy_footer_rect: Option<Rect>,
    pub scroll_viewport_rect: Rect,
    pub gif_cards: Vec<GifCardHit>,
    pub gif_categories: Vec<GifCategoryHit>,
    pub sticker_cards: Vec<StickerCardHit>,
}

struct PickerGifAnim {
    frame_idx: usize,
    elapsed_ms: f32,
    uploaded_frame_idx: Option<usize>,
    frame_delays: Vec<u32>,
}

pub(super) enum PreviewDrawResult {
    Ready {
        tex_id: TextureId,
        width: u32,
        height: u32,
    },
    Loading,
    Placeholder,
}

/// Context passed to [`GifEmojiPickerState::handle_event`].
pub struct PickerEventCtx<'a> {
    pub target: EmojiPickerTarget,
    pub snapshot: &'a AppStateSnapshot,
    pub reply_to: Option<Uuid>,
    pub gif_btn_rect: Rect,
    pub emoji_btn_rect: Rect,
    pub emoji_cells: &'a [(&'static str, Rect)],
    pub scale: f32,
}

/// Context passed to [`GifEmojiPickerState::render`].
pub struct PickerRenderCtx<'a> {
    pub snapshot: &'a AppStateSnapshot,
    pub target: EmojiPickerTarget,
    pub anchor: Rect,
    pub viewport: Viewport,
}

/// Outcome returned by [`GifEmojiPickerState::handle_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerEventOutcome {
    /// Event consumed inside the picker; keep picker open.
    Consumed,
    /// User picked an emoji (picker should close).
    EmojiPicked(&'static str),
    /// User picked a GIF card (`SendGif` already pushed to actions; picker should close).
    GifSent,
    /// User picked a sticker card (`SendSticker` already pushed to actions; picker should close).
    StickerSent,
    /// User pressed Escape or clicked outside the picker (picker should close).
    Close,
    /// User clicked the composer GIF or Emoji toggle button while picker was open.
    ToggleComposerTab(PickerTab),
}

/// State for the unified GIF + Sticker + Emoji picker popover.
pub struct GifEmojiPickerState {
    pub active_tab: PickerTab,
    pub gif_sub_tab: GifSubTab,
    pub search_input: TextInput,
    pub gif_scroll: ScrollArea,
    pub sticker_scroll: ScrollArea,
    pub emoji_scroll: ScrollArea,
    pub pending_gif_search_at: Option<Instant>,
    pub pending_sticker_search_at: Option<Instant>,
    hovered_gif_idx: Option<usize>,
    hovered_gif_star_idx: Option<usize>,
    hovered_category_idx: Option<usize>,
    hovered_sticker_idx: Option<usize>,
    hovered_emoji_idx: Option<usize>,
    hovered_tab: Option<PickerTab>,
    hovered_subtab: Option<GifSubTab>,
    next_gif_tex_id: u32,
    gif_textures: HashMap<String, (TextureId, usize)>,
    gif_anims: HashMap<String, PickerGifAnim>,
    visible_animated_keys: HashSet<String>,
    requested_preview_keys: HashMap<String, bool>,
    requested_promotion_keys: HashSet<String>,
    last_requested_gif_page: Option<u32>,
    last_requested_sticker_page: Option<u32>,
    pending_free_textures: Vec<TextureId>,
    pending_commands: Vec<CoreCommand>,
    pub layout: GifEmojiPickerLayout,
}

impl Default for GifEmojiPickerState {
    fn default() -> Self {
        Self::new()
    }
}

impl GifEmojiPickerState {
    pub fn new() -> Self {
        Self {
            active_tab: PickerTab::Emojis,
            gif_sub_tab: GifSubTab::Trending,
            search_input: TextInput::single_line("Поиск эмодзи...")
                .with_font_size(13.0)
                .with_padding(10.0, 6.0),
            gif_scroll: ScrollArea::new(),
            sticker_scroll: ScrollArea::new(),
            emoji_scroll: ScrollArea::new(),
            pending_gif_search_at: None,
            pending_sticker_search_at: None,
            hovered_gif_idx: None,
            hovered_gif_star_idx: None,
            hovered_category_idx: None,
            hovered_sticker_idx: None,
            hovered_emoji_idx: None,
            hovered_tab: None,
            hovered_subtab: None,
            next_gif_tex_id: GIF_TEX_BASE,
            gif_textures: HashMap::new(),
            gif_anims: HashMap::new(),
            visible_animated_keys: HashSet::new(),
            requested_preview_keys: HashMap::new(),
            requested_promotion_keys: HashSet::new(),
            last_requested_gif_page: None,
            last_requested_sticker_page: None,
            pending_free_textures: Vec::new(),
            pending_commands: Vec::new(),
            layout: GifEmojiPickerLayout::default(),
        }
    }

    pub fn is_search_focused(&self) -> bool {
        self.search_input.is_focused()
    }

    /// Configures picker state when opening on `tab`. Returns any initial
    /// commands (`LoadGifTrending`, `LoadGifCategories`, `LoadGifFavorites`,
    /// `LoadStickerTrending`) to dispatch.
    pub fn prepare_open(
        &mut self,
        tab: PickerTab,
        snapshot: Option<&AppStateSnapshot>,
    ) -> Vec<CoreCommand> {
        self.active_tab = tab;
        self.search_input = TextInput::single_line(match tab {
            PickerTab::Gifs => "Поиск GIF...",
            PickerTab::Stickers => "Поиск стикеров...",
            PickerTab::Emojis => "Поиск эмодзи...",
        })
        .with_font_size(13.0)
        .with_padding(10.0, 6.0);
        self.pending_gif_search_at = None;
        self.pending_sticker_search_at = None;
        self.hovered_gif_idx = None;
        self.hovered_gif_star_idx = None;
        self.hovered_category_idx = None;
        self.hovered_sticker_idx = None;
        self.hovered_emoji_idx = None;
        self.hovered_tab = None;
        self.hovered_subtab = None;
        self.last_requested_gif_page = None;
        self.last_requested_sticker_page = None;
        self.requested_promotion_keys.clear();
        self.gif_scroll.set_offset_dp(0.0, 1.0);
        self.sticker_scroll.set_offset_dp(0.0, 1.0);
        self.emoji_scroll.set_offset_dp(0.0, 1.0);

        let mut cmds = Vec::new();
        if let Some(snap) = snapshot {
            match tab {
                PickerTab::Gifs => Self::push_initial_gif_loads(snap, &mut cmds),
                PickerTab::Stickers => Self::push_initial_sticker_loads(snap, &mut cmds),
                PickerTab::Emojis => {}
            }
        }
        cmds
    }

    fn push_initial_gif_loads(snapshot: &AppStateSnapshot, cmds: &mut Vec<CoreCommand>) {
        if !snapshot.gif_configured
            || !snapshot.gif_query.is_empty()
            || !snapshot.gif_active_query.is_empty()
            || (snapshot.gif_items.is_empty() && !snapshot.gif_loading)
        {
            cmds.push(CoreCommand::LoadGifTrending);
        }
        if !snapshot.gif_configured
            || (!snapshot.gif_categories_loaded && !snapshot.gif_categories_loading)
        {
            cmds.push(CoreCommand::LoadGifCategories);
        }
        if !snapshot.gif_favorites_loaded {
            cmds.push(CoreCommand::LoadGifFavorites);
        }
    }

    fn push_initial_sticker_loads(snapshot: &AppStateSnapshot, cmds: &mut Vec<CoreCommand>) {
        if !snapshot.sticker_configured
            || !snapshot.sticker_active_query.is_empty()
            || (snapshot.sticker_items.is_empty() && !snapshot.sticker_loading)
        {
            cmds.push(CoreCommand::LoadStickerTrending);
        }
    }

    pub fn on_close(&mut self) {
        self.search_input.set_focused(false);
        self.pending_gif_search_at = None;
        self.pending_sticker_search_at = None;
        self.hovered_gif_idx = None;
        self.hovered_gif_star_idx = None;
        self.hovered_category_idx = None;
        self.hovered_sticker_idx = None;
        self.hovered_emoji_idx = None;
        self.hovered_tab = None;
        self.hovered_subtab = None;
        self.last_requested_gif_page = None;
        self.last_requested_sticker_page = None;
        self.visible_animated_keys.clear();
        self.requested_promotion_keys.clear();
    }

    pub fn reset_session(&mut self) {
        self.on_close();
        self.active_tab = PickerTab::Emojis;
        self.gif_sub_tab = GifSubTab::Trending;
        self.search_input.set_value("");
        self.gif_scroll.set_offset_dp(0.0, 1.0);
        self.sticker_scroll.set_offset_dp(0.0, 1.0);
        self.emoji_scroll.set_offset_dp(0.0, 1.0);
        self.gif_anims.clear();
        self.requested_preview_keys.clear();
        self.requested_promotion_keys.clear();
        self.pending_commands.clear();
        for (_, (tid, _)) in self.gif_textures.drain() {
            self.pending_free_textures.push(tid);
        }
    }

    pub fn drain_pending_commands(&mut self) -> Vec<CoreCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    pub fn flush_pending_texture_frees(&mut self, list: &mut DrawList) {
        for tid in self.pending_free_textures.drain(..) {
            list.free_texture(tid);
        }
    }

    pub fn prune_evicted_textures(&mut self, snapshot: &AppStateSnapshot) {
        self.gif_textures.retain(|key, (tid, _)| {
            if snapshot
                .gif_previews
                .get(key)
                .is_some_and(GifPreviewState::is_ready)
            {
                true
            } else {
                self.pending_free_textures.push(*tid);
                false
            }
        });
        self.gif_anims.retain(|key, _| {
            snapshot
                .gif_previews
                .get(key)
                .is_some_and(GifPreviewState::is_animated_ready)
        });
        self.requested_preview_keys.retain(|key, seen| {
            if snapshot.gif_previews.contains_key(key) {
                *seen = true;
                true
            } else {
                !*seen
            }
        });
        self.requested_promotion_keys.retain(|key| {
            matches!(
                snapshot.gif_previews.get(key),
                Some(GifPreviewState::ReadyStatic {
                    is_animated: true,
                    ..
                })
            )
        });
    }

    pub fn settle_animations(&mut self) {
        self.gif_scroll.settle();
        self.sticker_scroll.settle();
        self.emoji_scroll.settle();
        self.search_input.settle_animations();
    }

    /// Advances picker scroll, search debounce, and animated GIF/sticker preview frames.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        let gif_scroll_active = self.gif_scroll.tick(dt_secs);
        let sticker_scroll_active = self.sticker_scroll.tick(dt_secs);
        let emoji_scroll_active = self.emoji_scroll.tick(dt_secs);
        let search_active = self.search_input.tick_animations(dt_secs);
        let mut search_dispatched = false;
        if let Some(at) = self.pending_gif_search_at {
            if self.active_tab != PickerTab::Gifs || self.gif_sub_tab == GifSubTab::Favorites {
                self.pending_gif_search_at = None;
            } else if at.elapsed() >= Duration::from_millis(GIF_SEARCH_DEBOUNCE_MS) {
                self.pending_gif_search_at = None;
                self.last_requested_gif_page = None;
                let query = self.search_input.value().trim().to_string();
                if !(query.is_empty() && self.gif_sub_tab == GifSubTab::Categories) {
                    self.pending_commands
                        .push(CoreCommand::SearchGifs { query });
                    search_dispatched = true;
                }
            }
        }
        if let Some(at) = self.pending_sticker_search_at {
            if self.active_tab != PickerTab::Stickers {
                self.pending_sticker_search_at = None;
            } else if at.elapsed() >= Duration::from_millis(GIF_SEARCH_DEBOUNCE_MS) {
                self.pending_sticker_search_at = None;
                self.last_requested_sticker_page = None;
                let query = self.search_input.value().trim().to_string();
                self.pending_commands
                    .push(CoreCommand::SearchStickers { query });
                search_dispatched = true;
            }
        }
        let mut gif_frame_changed = false;
        if dt_secs.is_finite() && dt_secs > 0.0 && !self.visible_animated_keys.is_empty() {
            let dt_ms = (dt_secs * 1000.0).min(500.0);
            const MAX_STEPS_PER_TICK: usize = 8;
            for key in &self.visible_animated_keys {
                let Some(anim) = self.gif_anims.get_mut(key) else {
                    continue;
                };
                let frame_count = anim.frame_delays.len();
                if frame_count <= 1 {
                    continue;
                }
                anim.elapsed_ms += dt_ms;
                let mut steps = 0usize;
                while steps < MAX_STEPS_PER_TICK {
                    let delay = anim
                        .frame_delays
                        .get(anim.frame_idx)
                        .copied()
                        .unwrap_or(100)
                        .max(10) as f32;
                    if anim.elapsed_ms < delay {
                        break;
                    }
                    anim.elapsed_ms -= delay;
                    anim.frame_idx = (anim.frame_idx + 1) % frame_count;
                    gif_frame_changed = true;
                    steps += 1;
                }
                if steps == MAX_STEPS_PER_TICK {
                    anim.elapsed_ms = 0.0;
                }
            }
        }
        gif_scroll_active
            || sticker_scroll_active
            || emoji_scroll_active
            || search_active
            || gif_frame_changed
            || search_dispatched
    }

    pub fn has_smooth_animations(&self) -> bool {
        self.gif_scroll.is_animating()
            || self.sticker_scroll.is_animating()
            || self.emoji_scroll.is_animating()
            || self.search_input.is_animating()
    }

    pub fn has_active_animations(&self) -> bool {
        self.has_smooth_animations()
            || !self.visible_animated_keys.is_empty()
            || self.pending_gif_search_at.is_some()
            || self.pending_sticker_search_at.is_some()
    }

    pub fn next_animation_wake(&self) -> Option<Duration> {
        if self.has_smooth_animations() {
            return Some(Duration::from_millis(4));
        }
        let mut min_wake: Option<Duration> = None;
        let debounce = Duration::from_millis(GIF_SEARCH_DEBOUNCE_MS);
        for at in [self.pending_gif_search_at, self.pending_sticker_search_at]
            .into_iter()
            .flatten()
        {
            let rem = debounce
                .saturating_sub(at.elapsed())
                .max(Duration::from_millis(4));
            min_wake = Some(match min_wake {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        }
        for key in &self.visible_animated_keys {
            let Some(anim) = self.gif_anims.get(key) else {
                continue;
            };
            if anim.frame_delays.len() <= 1 {
                continue;
            }
            let delay = anim
                .frame_delays
                .get(anim.frame_idx)
                .copied()
                .unwrap_or(100)
                .max(10) as f32;
            let rem_ms = (delay - anim.elapsed_ms).max(0.0).ceil().clamp(4.0, 1000.0) as u64;
            let rem = Duration::from_millis(rem_ms);
            min_wake = Some(match min_wake {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        }
        min_wake
    }

    pub fn desired_cursor(
        &self,
        emoji_cells: &[(&'static str, Rect)],
        pointer: Option<(f32, f32)>,
    ) -> UiCursor {
        if self.gif_scroll.is_hovered()
            || self.gif_scroll.is_dragging()
            || self.sticker_scroll.is_hovered()
            || self.sticker_scroll.is_dragging()
            || self.emoji_scroll.is_hovered()
            || self.emoji_scroll.is_dragging()
        {
            return UiCursor::Pointer;
        }
        let mut cursor = UiCursor::Default;
        if let Some(r) = self.layout.search_input_rect {
            apply_text_cursor(r, pointer, &mut cursor);
        }
        for r in [
            self.layout.tab_gifs_rect,
            self.layout.tab_stickers_rect,
            self.layout.tab_emojis_rect,
            self.layout.subtab_categories_rect,
            self.layout.subtab_trending_rect,
            self.layout.subtab_favorites_rect,
        ]
        .into_iter()
        .flatten()
        {
            apply_pointer_cursor(r, pointer, false, &mut cursor);
        }
        if pointer.is_some_and(|(x, y)| rect_contains(self.layout.scroll_viewport_rect, x, y)) {
            for card in &self.layout.gif_cards {
                apply_pointer_cursor(card.rect, pointer, false, &mut cursor);
            }
            for cat in &self.layout.gif_categories {
                apply_pointer_cursor(cat.rect, pointer, false, &mut cursor);
            }
            for sticker in &self.layout.sticker_cards {
                apply_pointer_cursor(sticker.rect, pointer, false, &mut cursor);
            }
            for (_, r) in emoji_cells {
                apply_pointer_cursor(*r, pointer, false, &mut cursor);
            }
        }
        cursor
    }

    pub(super) fn resolve_preview(
        &mut self,
        list: &mut DrawList,
        snapshot: &AppStateSnapshot,
        key: &str,
        url_req: Option<String>,
        attachment_id: Option<Uuid>,
    ) -> PreviewDrawResult {
        match snapshot.gif_previews.get(key) {
            Some(GifPreviewState::ReadyAnimated(decoded)) => {
                if decoded.is_animated() {
                    self.visible_animated_keys.insert(key.to_string());
                }
                let tex_id = self.ensure_gif_texture(list, key, decoded);
                PreviewDrawResult::Ready {
                    tex_id,
                    width: decoded.w,
                    height: decoded.h,
                }
            }
            Some(GifPreviewState::ReadyStatic {
                first_frame,
                is_animated,
            }) => {
                let tex_id = self.ensure_gif_texture(list, key, first_frame);
                if *is_animated && !self.requested_promotion_keys.contains(key) {
                    self.requested_promotion_keys.insert(key.to_string());
                    self.pending_commands
                        .push(CoreCommand::PromoteGifPreviewAnimation {
                            key: key.to_string(),
                        });
                }
                PreviewDrawResult::Ready {
                    tex_id,
                    width: first_frame.w,
                    height: first_frame.h,
                }
            }
            None | Some(GifPreviewState::Idle) => {
                if !key.is_empty()
                    && (url_req.is_some() || attachment_id.is_some())
                    && !self.requested_preview_keys.contains_key(key)
                {
                    self.requested_preview_keys.insert(key.to_string(), false);
                    self.pending_commands.push(CoreCommand::RequestGifPreview {
                        key: key.to_string(),
                        url: url_req,
                        attachment_id,
                    });
                }
                PreviewDrawResult::Placeholder
            }
            Some(GifPreviewState::Loading) => PreviewDrawResult::Loading,
            Some(GifPreviewState::Failed(_)) => PreviewDrawResult::Placeholder,
        }
    }

    fn alloc_gif_tex_id(&mut self) -> TextureId {
        let id = TextureId(self.next_gif_tex_id);
        self.next_gif_tex_id = self.next_gif_tex_id.saturating_add(1);
        id
    }

    fn ensure_gif_texture(
        &mut self,
        list: &mut DrawList,
        key: &str,
        decoded: &Arc<DecodedRgba>,
    ) -> TextureId {
        let ptr_key = Arc::as_ptr(decoded) as usize;
        if decoded.is_animated() {
            let (tid, ptr_changed) = match self.gif_textures.get(key).copied() {
                Some((tid, seen_ptr)) => {
                    let changed = seen_ptr != ptr_key;
                    if changed {
                        self.gif_textures.insert(key.to_string(), (tid, ptr_key));
                    }
                    (tid, changed)
                }
                None => {
                    let tid = self.alloc_gif_tex_id();
                    self.gif_textures.insert(key.to_string(), (tid, ptr_key));
                    (tid, true)
                }
            };
            let anim = self
                .gif_anims
                .entry(key.to_string())
                .or_insert_with(|| PickerGifAnim {
                    frame_idx: 0,
                    elapsed_ms: 0.0,
                    uploaded_frame_idx: None,
                    frame_delays: decoded.frames.iter().map(|f| f.delay_ms.max(10)).collect(),
                });
            if ptr_changed {
                anim.frame_delays = decoded.frames.iter().map(|f| f.delay_ms.max(10)).collect();
                if anim.frame_idx >= decoded.frames.len() {
                    anim.frame_idx = 0;
                }
                anim.uploaded_frame_idx = None;
            }
            let frame_idx = anim.frame_idx.min(decoded.frames.len().saturating_sub(1));
            if anim.uploaded_frame_idx != Some(frame_idx)
                && let Some(frame) = decoded.frames.get(frame_idx)
            {
                list.upload_texture(tid, decoded.w, decoded.h, &frame.rgba);
                anim.uploaded_frame_idx = Some(frame_idx);
            }
            return tid;
        }
        if let Some(&(tid, seen_ptr)) = self.gif_textures.get(key) {
            if seen_ptr == ptr_key {
                return tid;
            }
            list.upload_texture(tid, decoded.w, decoded.h, &decoded.rgba);
            self.gif_textures.insert(key.to_string(), (tid, ptr_key));
            return tid;
        }
        let tid = self.alloc_gif_tex_id();
        list.upload_texture(tid, decoded.w, decoded.h, &decoded.rgba);
        self.gif_textures.insert(key.to_string(), (tid, ptr_key));
        tid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ElementState, Modifiers, MouseButtonKind, UiAction, UiInputEvent};
    use rudis_draw::TextureIds;
    use rudis_proto::GifCategoryDto;
    use rudis_text::{BitmapEmojiRaster, EmptyFallback, TextSystem};

    fn make_text_system() -> TextSystem {
        TextSystem::new(
            Box::new(EmptyFallback),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        )
    }

    #[test]
    fn category_click_overlapping_gif_button_searches_instead_of_toggling() {
        let scale = 1.333_f32;
        let vp = Viewport::new(2560, 1440, scale);
        let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);
        let snap = AppStateSnapshot {
            gif_configured: true,
            gif_categories_loaded: true,
            gif_categories: vec![GifCategoryDto {
                name: "Cats".to_string(),
                query: "cats".to_string(),
                preview_url: String::new(),
            }],
            ..AppStateSnapshot::default()
        };

        let mut picker = GifEmojiPickerState::new();
        let _ = picker.prepare_open(PickerTab::Gifs, Some(&snap));
        picker.gif_sub_tab = GifSubTab::Categories;

        let mut ts = make_text_system();
        let mut list = DrawList::new();
        let mut picker_rect = None;
        let mut emoji_cells = Vec::new();

        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );

        let card_rect = picker.layout.card_rect.expect("picker card rect");
        let cat = picker
            .layout
            .gif_categories
            .first()
            .expect("rendered category card")
            .clone();
        let overlapping_gif_btn = Rect::new(cat.rect.x + 4.0, cat.rect.y + 4.0, 34.0, 34.0);
        let click_x = cat.rect.x + 12.0;
        let click_y = cat.rect.y + 12.0;

        let mut actions = Vec::new();
        let outcome = picker.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: click_x,
                y_dp: click_y,
                modifiers: Modifiers::default(),
            },
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap,
                reply_to: None,
                gif_btn_rect: overlapping_gif_btn,
                emoji_btn_rect: Rect::default(),
                emoji_cells: &emoji_cells,
                scale,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(outcome, PickerEventOutcome::Consumed);
        assert_eq!(picker.search_input.value(), "cats");
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::SearchGifs { query }) if query == "cats")),
            "expected CoreCommand::SearchGifs(\"cats\"), got {actions:?}"
        );

        // Clicking the composer GIF button outside the open card must still toggle the tab.
        let outside_gif_btn = Rect::new(
            card_rect.right() + 20.0,
            card_rect.bottom() + 20.0,
            34.0,
            34.0,
        );
        actions.clear();
        let toggle_outcome = picker.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: outside_gif_btn.x + 10.0,
                y_dp: outside_gif_btn.y + 10.0,
                modifiers: Modifiers::default(),
            },
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap,
                reply_to: None,
                gif_btn_rect: outside_gif_btn,
                emoji_btn_rect: Rect::default(),
                emoji_cells: &emoji_cells,
                scale,
            },
            &mut ts,
            &mut actions,
        );
        assert_eq!(
            toggle_outcome,
            PickerEventOutcome::ToggleComposerTab(PickerTab::Gifs)
        );
    }

    #[test]
    fn render_gif_grid_hides_stale_items_while_loading_new_query() {
        let scale = 1.333_f32;
        let vp = Viewport::new(2560, 1440, scale);
        let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);
        let mut snap = AppStateSnapshot {
            gif_configured: true,
            gif_loading: true,
            gif_query: String::new(),
            gif_items: vec![GifItemDto {
                id: "trend-1".to_string(),
                title: "Trending".to_string(),
                gif_url: "https://media.klipy.example/trend-1.gif".to_string(),
                preview_url: "https://media.klipy.example/trend-1-preview.gif".to_string(),
                width: 320,
                height: 240,
            }],
            ..AppStateSnapshot::default()
        };

        let mut picker = GifEmojiPickerState::new();
        let _ = picker.prepare_open(PickerTab::Gifs, Some(&snap));
        picker.gif_sub_tab = GifSubTab::Categories;
        picker.search_input.set_value("cats");

        let mut ts = make_text_system();
        let mut list = DrawList::new();
        let mut picker_rect = None;
        let mut emoji_cells = Vec::new();

        // While loading with a mismatched snapshot query, stale Trending GIF cards must not appear.
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert!(
            picker.layout.gif_cards.is_empty(),
            "stale Trending GIF cards must not be populated while loading a new query"
        );

        // Even before CoreWorker flips gif_loading=true, a mismatched query without pending debounce
        // must not draw stale Trending cards.
        snap.gif_loading = false;
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert!(
            picker.layout.gif_cards.is_empty(),
            "stale Trending GIF cards must not be populated before SearchGifs snapshot arrives"
        );

        // Once the snapshot matches the search query and finishes loading, cards render normally.
        snap.gif_query = "cats".to_string();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(picker.layout.gif_cards.len(), 1);
    }

    #[test]
    fn gif_load_more_error_does_not_spam_and_retries_after_scroll_away() {
        let scale = 1.333_f32;
        let vp = Viewport::new(2560, 1440, scale);
        let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);
        let items: Vec<GifItemDto> = (0..20)
            .map(|i| GifItemDto {
                id: format!("gif-{i}"),
                title: format!("GIF {i}"),
                gif_url: format!("https://media.klipy.example/gif-{i}.gif"),
                preview_url: format!("https://media.klipy.example/gif-{i}-preview.gif"),
                width: 320,
                height: 240,
            })
            .collect();
        let mut snap = AppStateSnapshot {
            gif_configured: true,
            gif_has_next: true,
            gif_next_page: 2,
            gif_items: items,
            ..AppStateSnapshot::default()
        };

        let mut picker = GifEmojiPickerState::new();
        let _ = picker.prepare_open(PickerTab::Gifs, Some(&snap));
        picker.gif_sub_tab = GifSubTab::Trending;

        let mut ts = make_text_system();
        let mut list = DrawList::new();
        let mut picker_rect = None;
        let mut emoji_cells = Vec::new();

        let render_once = |picker: &mut GifEmojiPickerState,
                           snap: &AppStateSnapshot,
                           list: &mut DrawList,
                           ts: &mut TextSystem,
                           picker_rect: &mut Option<Rect>,
                           emoji_cells: &mut Vec<(&'static str, Rect)>| {
            list.begin(vp.width_px, vp.height_px, vp.scale, None);
            ts.begin_frame(list);
            picker.render(
                list,
                ts,
                PickerRenderCtx {
                    snapshot: snap,
                    target: EmojiPickerTarget::Composer,
                    anchor,
                    viewport: vp,
                },
                picker_rect,
                emoji_cells,
            );
        };

        let drain_load_more_gifs = |p: &mut GifEmojiPickerState| -> usize {
            p.drain_pending_commands()
                .into_iter()
                .filter(|cmd| matches!(cmd, CoreCommand::LoadMoreGifs))
                .count()
        };

        // Initial render at top establishes scroll bounds without requesting page 2.
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert!(picker.gif_scroll.max_scroll_dp() > 2.0 * (GIF_CARD_H + GIF_CARD_GAP));
        assert_eq!(drain_load_more_gifs(&mut picker), 0);

        // Scroll to bottom -> requests LoadMoreGifs once.
        let max_scroll = picker.gif_scroll.max_scroll_dp();
        picker.gif_scroll.set_offset_dp(max_scroll, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_gifs(&mut picker), 1);

        // LoadMoreGifs fails: gif_error is set while gif_next_page remains 2.
        // Staying at bottom across frames must NOT spam retries at 240 FPS.
        snap.gif_error = Some("network timeout".to_string());
        for _ in 0..5 {
            render_once(
                &mut picker,
                &snap,
                &mut list,
                &mut ts,
                &mut picker_rect,
                &mut emoji_cells,
            );
            assert_eq!(
                drain_load_more_gifs(&mut picker),
                0,
                "must not spam LoadMoreGifs on every frame while sitting at bottom after error"
            );
        }

        // Scroll away from bottom -> clears last_requested_gif_page without issuing a request.
        picker.gif_scroll.set_offset_dp(0.0, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_gifs(&mut picker), 0);
        assert_eq!(picker.last_requested_gif_page, None);

        // Scroll back to bottom -> retries LoadMoreGifs once, then stops again.
        picker.gif_scroll.set_offset_dp(max_scroll, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_gifs(&mut picker), 1);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_gifs(&mut picker), 0);
    }

    #[test]
    fn sticker_load_more_error_does_not_spam_and_retries_after_scroll_away() {
        let scale = 1.333_f32;
        let vp = Viewport::new(2560, 1440, scale);
        let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);
        let items: Vec<StickerItemDto> = (0..30)
            .map(|i| StickerItemDto {
                id: format!("st-{i}"),
                title: format!("Sticker {i}"),
                sticker_url: format!("https://media.klipy.example/st-{i}.webp"),
                preview_url: format!("https://media.klipy.example/st-{i}-preview.webp"),
                width: 256,
                height: 256,
            })
            .collect();
        let mut snap = AppStateSnapshot {
            sticker_configured: true,
            sticker_has_next: true,
            sticker_next_page: 2,
            sticker_items: items,
            ..AppStateSnapshot::default()
        };

        let mut picker = GifEmojiPickerState::new();
        let _ = picker.prepare_open(PickerTab::Stickers, Some(&snap));

        let mut ts = make_text_system();
        let mut list = DrawList::new();
        let mut picker_rect = None;
        let mut emoji_cells = Vec::new();

        let render_once = |picker: &mut GifEmojiPickerState,
                           snap: &AppStateSnapshot,
                           list: &mut DrawList,
                           ts: &mut TextSystem,
                           picker_rect: &mut Option<Rect>,
                           emoji_cells: &mut Vec<(&'static str, Rect)>| {
            list.begin(vp.width_px, vp.height_px, vp.scale, None);
            ts.begin_frame(list);
            picker.render(
                list,
                ts,
                PickerRenderCtx {
                    snapshot: snap,
                    target: EmojiPickerTarget::Composer,
                    anchor,
                    viewport: vp,
                },
                picker_rect,
                emoji_cells,
            );
        };

        let drain_load_more_stickers = |p: &mut GifEmojiPickerState| -> usize {
            p.drain_pending_commands()
                .into_iter()
                .filter(|cmd| matches!(cmd, CoreCommand::LoadMoreStickers))
                .count()
        };

        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert!(picker.sticker_scroll.max_scroll_dp() > 2.0 * (STICKER_CARD_H + STICKER_CARD_GAP));
        assert_eq!(drain_load_more_stickers(&mut picker), 0);

        let max_scroll = picker.sticker_scroll.max_scroll_dp();
        picker.sticker_scroll.set_offset_dp(max_scroll, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_stickers(&mut picker), 1);

        snap.sticker_error = Some("network timeout".to_string());
        for _ in 0..5 {
            render_once(
                &mut picker,
                &snap,
                &mut list,
                &mut ts,
                &mut picker_rect,
                &mut emoji_cells,
            );
            assert_eq!(
                drain_load_more_stickers(&mut picker),
                0,
                "must not spam LoadMoreStickers on every frame while sitting at bottom after error"
            );
        }

        picker.sticker_scroll.set_offset_dp(0.0, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_stickers(&mut picker), 0);
        assert_eq!(picker.last_requested_sticker_page, None);

        picker.sticker_scroll.set_offset_dp(max_scroll, scale);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_stickers(&mut picker), 1);
        render_once(
            &mut picker,
            &snap,
            &mut list,
            &mut ts,
            &mut picker_rect,
            &mut emoji_cells,
        );
        assert_eq!(drain_load_more_stickers(&mut picker), 0);
    }
}
