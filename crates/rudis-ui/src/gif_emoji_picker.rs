//! Unified GIF + Emoji picker popover: tabs (`Гифки` | `Эмодзи`), search input
//! with 300ms debounce for GIFs and instant Russian/English filtering for emojis,
//! trending/favorites GIF grid with animated preview textures and `★` favorites,
//! and categorized 64-emoji vendored grid with `Часто используемые`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand, GifPreviewState};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_media::DecodedRgba;
use rudis_proto::{FavoriteGifDto, GifItemDto};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::chat_feed::EmojiPickerTarget;
pub use crate::emoji_catalog::{
    EMOJI_CATALOG, EmojiCategory, EmojiMeta, RECENT_EMOJIS_MAX, update_recent_emojis,
};
use crate::emoji_catalog::{EmojiGridRenderCtx, render_emoji_grid};
use crate::widgets::{
    ScrollArea, TextInput, TextInputOutcome, apply_pointer_cursor, apply_text_cursor,
    draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

/// Base texture ID for GIF picker preview textures
/// (disjoint from chat feed `0x4000_0000` and call panel `0x5000_0000`).
const GIF_TEX_BASE: u32 = 0x6000_0000;
/// Debounce delay before dispatching `CoreCommand::SearchGifs`.
const GIF_SEARCH_DEBOUNCE_MS: u64 = 300;

const COMPOSER_PICKER_W: f32 = 420.0;
const COMPOSER_PICKER_H: f32 = 430.0;
const REACTION_PICKER_W: f32 = 348.0;
const REACTION_PICKER_H: f32 = 430.0;
const TABS_BAR_H: f32 = 38.0;
const SEARCH_INPUT_H: f32 = 34.0;
const SUBTABS_H: f32 = 30.0;
const GIF_CARD_H: f32 = 112.0;
const GIF_CARD_GAP: f32 = 8.0;
const GIF_STAR_SIZE: f32 = 24.0;

/// Active top-level tab in the composer picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerTab {
    Gifs,
    Emojis,
}

/// Active sub-tab inside the GIFs tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GifSubTab {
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

/// Returns the preview cache key for a Klipy item.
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

/// Recorded hit-boxes for the unified GIF + Emoji picker popover.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GifEmojiPickerLayout {
    pub card_rect: Option<Rect>,
    pub tab_gifs_rect: Option<Rect>,
    pub tab_emojis_rect: Option<Rect>,
    pub search_input_rect: Option<Rect>,
    pub subtab_trending_rect: Option<Rect>,
    pub subtab_favorites_rect: Option<Rect>,
    pub scroll_viewport_rect: Rect,
    pub gif_cards: Vec<GifCardHit>,
}

struct PickerGifAnim {
    frame_idx: usize,
    elapsed_ms: f32,
    uploaded_frame_idx: Option<usize>,
    frame_delays: Vec<u32>,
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
    /// User picked a GIF card (SendGif already pushed to actions; picker should close).
    GifSent,
    /// User pressed Escape or clicked outside the picker (picker should close).
    Close,
    /// User clicked the composer GIF or Emoji toggle button while picker was open.
    ToggleComposerTab(PickerTab),
}

/// State for the unified GIF + Emoji picker popover.
pub struct GifEmojiPickerState {
    pub active_tab: PickerTab,
    pub gif_sub_tab: GifSubTab,
    pub search_input: TextInput,
    pub gif_scroll: ScrollArea,
    pub emoji_scroll: ScrollArea,
    pub pending_gif_search_at: Option<Instant>,
    hovered_gif_idx: Option<usize>,
    hovered_gif_star_idx: Option<usize>,
    hovered_emoji_idx: Option<usize>,
    hovered_tab: Option<PickerTab>,
    hovered_subtab: Option<GifSubTab>,
    next_gif_tex_id: u32,
    gif_textures: HashMap<String, (TextureId, usize)>,
    gif_anims: HashMap<String, PickerGifAnim>,
    visible_animated_keys: HashSet<String>,
    requested_preview_keys: HashMap<String, bool>,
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
            emoji_scroll: ScrollArea::new(),
            pending_gif_search_at: None,
            hovered_gif_idx: None,
            hovered_gif_star_idx: None,
            hovered_emoji_idx: None,
            hovered_tab: None,
            hovered_subtab: None,
            next_gif_tex_id: GIF_TEX_BASE,
            gif_textures: HashMap::new(),
            gif_anims: HashMap::new(),
            visible_animated_keys: HashSet::new(),
            requested_preview_keys: HashMap::new(),
            pending_free_textures: Vec::new(),
            pending_commands: Vec::new(),
            layout: GifEmojiPickerLayout::default(),
        }
    }

    pub fn is_search_focused(&self) -> bool {
        self.search_input.is_focused()
    }

    /// Configures picker state when opening on `tab`. Returns any initial
    /// commands (`LoadGifTrending`, `LoadGifFavorites`) to dispatch.
    pub fn prepare_open(
        &mut self,
        tab: PickerTab,
        snapshot: Option<&AppStateSnapshot>,
    ) -> Vec<CoreCommand> {
        self.active_tab = tab;
        self.search_input = TextInput::single_line(match tab {
            PickerTab::Gifs => "Поиск GIF...",
            PickerTab::Emojis => "Поиск эмодзи...",
        })
        .with_font_size(13.0)
        .with_padding(10.0, 6.0);
        self.pending_gif_search_at = None;
        self.hovered_gif_idx = None;
        self.hovered_gif_star_idx = None;
        self.hovered_emoji_idx = None;
        self.hovered_tab = None;
        self.hovered_subtab = None;
        self.gif_scroll.set_offset_dp(0.0, 1.0);
        self.emoji_scroll.set_offset_dp(0.0, 1.0);

        let mut cmds = Vec::new();
        if tab == PickerTab::Gifs
            && let Some(snap) = snapshot
        {
            Self::push_initial_gif_loads(snap, &mut cmds);
        }
        cmds
    }

    fn push_initial_gif_loads(snapshot: &AppStateSnapshot, cmds: &mut Vec<CoreCommand>) {
        if (!snapshot.gif_query.is_empty()
            || (snapshot.gif_items.is_empty() && !snapshot.gif_loading))
            && snapshot.gif_configured
        {
            cmds.push(CoreCommand::LoadGifTrending);
        }
        if !snapshot.gif_favorites_loaded {
            cmds.push(CoreCommand::LoadGifFavorites);
        }
    }

    pub fn on_close(&mut self) {
        self.search_input.set_focused(false);
        self.pending_gif_search_at = None;
        self.hovered_gif_idx = None;
        self.hovered_gif_star_idx = None;
        self.hovered_emoji_idx = None;
        self.hovered_tab = None;
        self.hovered_subtab = None;
        self.visible_animated_keys.clear();
    }

    pub fn reset_session(&mut self) {
        self.on_close();
        self.active_tab = PickerTab::Emojis;
        self.gif_sub_tab = GifSubTab::Trending;
        self.search_input.set_value("");
        self.gif_scroll.set_offset_dp(0.0, 1.0);
        self.emoji_scroll.set_offset_dp(0.0, 1.0);
        self.gif_anims.clear();
        self.requested_preview_keys.clear();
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
            if matches!(
                snapshot.gif_previews.get(key),
                Some(GifPreviewState::Ready(_))
            ) {
                true
            } else {
                self.pending_free_textures.push(*tid);
                false
            }
        });
        self.gif_anims.retain(|key, _| {
            matches!(
                snapshot.gif_previews.get(key),
                Some(GifPreviewState::Ready(_))
            )
        });
        self.requested_preview_keys.retain(|key, seen| {
            if snapshot.gif_previews.contains_key(key) {
                *seen = true;
                true
            } else {
                !*seen
            }
        });
    }

    pub fn settle_animations(&mut self) {
        self.gif_scroll.settle();
        self.emoji_scroll.settle();
        self.search_input.settle_animations();
    }

    /// Advances picker scroll, search debounce, and animated GIF preview frames.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        let gif_scroll_active = self.gif_scroll.tick(dt_secs);
        let emoji_scroll_active = self.emoji_scroll.tick(dt_secs);
        let search_active = self.search_input.tick_animations(dt_secs);
        let mut search_dispatched = false;
        if let Some(at) = self.pending_gif_search_at {
            if self.gif_sub_tab == GifSubTab::Favorites {
                self.pending_gif_search_at = None;
            } else if at.elapsed() >= Duration::from_millis(GIF_SEARCH_DEBOUNCE_MS) {
                self.pending_gif_search_at = None;
                let query = self.search_input.value().trim().to_string();
                self.pending_commands
                    .push(CoreCommand::SearchGifs { query });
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
            || emoji_scroll_active
            || search_active
            || gif_frame_changed
            || search_dispatched
    }

    pub fn has_smooth_animations(&self) -> bool {
        self.gif_scroll.is_animating()
            || self.emoji_scroll.is_animating()
            || self.search_input.is_animating()
    }

    pub fn has_active_animations(&self) -> bool {
        self.has_smooth_animations()
            || !self.visible_animated_keys.is_empty()
            || self.pending_gif_search_at.is_some()
    }

    pub fn next_animation_wake(&self) -> Option<Duration> {
        if self.gif_scroll.is_animating()
            || self.emoji_scroll.is_animating()
            || self.search_input.is_animating()
        {
            return Some(Duration::from_millis(4));
        }
        let mut min_wake: Option<Duration> = None;
        if let Some(at) = self.pending_gif_search_at {
            let debounce = Duration::from_millis(GIF_SEARCH_DEBOUNCE_MS);
            let rem = debounce
                .saturating_sub(at.elapsed())
                .max(Duration::from_millis(4));
            min_wake = Some(rem);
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
            self.layout.tab_emojis_rect,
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
            for (_, r) in emoji_cells {
                apply_pointer_cursor(*r, pointer, false, &mut cursor);
            }
        }
        cursor
    }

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
        let is_gifs_tab =
            target == EmojiPickerTarget::Composer && self.active_tab == PickerTab::Gifs;

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => PickerEventOutcome::Close,
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                let vp = self.layout.scroll_viewport_rect;
                if is_gifs_tab {
                    if self.gif_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s) {
                        return PickerEventOutcome::Consumed;
                    }
                } else if self.emoji_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s) {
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
                    .tab_emojis_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PickerTab::Emojis)
                } else {
                    None
                };

                self.hovered_subtab = if self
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

                if rect_contains(vp, *x_dp, *y_dp) {
                    if is_gifs_tab {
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
                        self.hovered_emoji_idx = None;
                    } else {
                        self.hovered_emoji_idx = emoji_cells
                            .iter()
                            .position(|(_, r)| rect_contains(*r, *x_dp, *y_dp));
                        self.hovered_gif_idx = None;
                        self.hovered_gif_star_idx = None;
                    }
                } else {
                    self.hovered_gif_idx = None;
                    self.hovered_gif_star_idx = None;
                    self.hovered_emoji_idx = None;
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
                if rect_contains(self.layout.scroll_viewport_rect, *x_dp, *y_dp) {
                    if is_gifs_tab {
                        self.gif_scroll.scroll_by(*delta_y_dp, s);
                    } else {
                        self.emoji_scroll.scroll_by(*delta_y_dp, s);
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
                // Allow clicking composer GIF / Emoji buttons directly to toggle or switch tabs.
                if target == EmojiPickerTarget::Composer {
                    if rect_contains(gif_btn_rect, *x_dp, *y_dp) {
                        return PickerEventOutcome::ToggleComposerTab(PickerTab::Gifs);
                    }
                    if rect_contains(emoji_btn_rect, *x_dp, *y_dp) {
                        return PickerEventOutcome::ToggleComposerTab(PickerTab::Emojis);
                    }
                }

                // Scrollbar drag inside the picker.
                let vp = self.layout.scroll_viewport_rect;
                if is_gifs_tab {
                    if self.gif_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s) {
                        return PickerEventOutcome::Consumed;
                    }
                } else if self.emoji_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s) {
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

                // GIF subtabs.
                if is_gifs_tab {
                    if let Some(r) = self.layout.subtab_trending_rect
                        && rect_contains(r, *x_dp, *y_dp)
                    {
                        self.gif_sub_tab = GifSubTab::Trending;
                        self.gif_scroll.set_offset_dp(0.0, s);
                        if snapshot.gif_items.is_empty()
                            && !snapshot.gif_loading
                            && snapshot.gif_configured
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
                        self.gif_scroll.set_offset_dp(0.0, s);
                        if !snapshot.gif_favorites_loaded {
                            actions.push(UiAction::Core(CoreCommand::LoadGifFavorites));
                        }
                        return PickerEventOutcome::Consumed;
                    }

                    // GIF cards (star button takes priority over sending).
                    if rect_contains(vp, *x_dp, *y_dp) {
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
                                        reply_to_id: reply_to,
                                    }));
                                }
                                return PickerEventOutcome::GifSent;
                            }
                        }
                    }
                } else if rect_contains(vp, *x_dp, *y_dp) {
                    // Emoji cells.
                    for &(emoji, r) in emoji_cells {
                        if rect_contains(r, *x_dp, *y_dp) {
                            return PickerEventOutcome::EmojiPicked(emoji);
                        }
                    }
                }

                // Click outside card closes picker.
                if self
                    .layout
                    .card_rect
                    .is_none_or(|r| !rect_contains(r, *x_dp, *y_dp))
                {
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
                        TextInputOutcome::Submitted
                            if is_gifs_tab && self.gif_sub_tab != GifSubTab::Favorites =>
                        {
                            self.pending_gif_search_at = None;
                            self.gif_scroll.set_offset_dp(0.0, s);
                            let query = self.search_input.value().trim().to_string();
                            actions.push(UiAction::Core(CoreCommand::SearchGifs { query }));
                        }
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
                        if is_gifs_tab {
                            self.gif_scroll.set_offset_dp(0.0, s);
                            if self.gif_sub_tab != GifSubTab::Favorites {
                                self.pending_gif_search_at = Some(Instant::now());
                            } else {
                                self.pending_gif_search_at = None;
                            }
                        } else {
                            self.emoji_scroll.set_offset_dp(0.0, s);
                        }
                    }
                }
                PickerEventOutcome::Consumed
            }
        }
    }

    /// Renders the unified GIF + Emoji picker popover.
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
            // Top tabs bar: Гифки | Эмодзи.
            let half_w = card.w * 0.5;
            let tab_gifs = snap_rect(Rect::new(card.x, cy, half_w, TABS_BAR_H), s);
            let tab_emojis = snap_rect(
                Rect::new(
                    tab_gifs.right(),
                    cy,
                    card.right() - tab_gifs.right(),
                    TABS_BAR_H,
                ),
                s,
            );
            self.layout.tab_gifs_rect = Some(tab_gifs);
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

        let show_gifs = is_composer && self.active_tab == PickerTab::Gifs;
        if show_gifs {
            // Subtabs: Тренды | Избранное (N).
            let fav_label = if snapshot.gif_favorites.is_empty() {
                "Избранное".to_string()
            } else {
                format!("Избранное ({})", snapshot.gif_favorites.len())
            };
            let tr_w = self.measure_subtab_width(ts, "Тренды", s);
            let fv_w = self.measure_subtab_width(ts, &fav_label, s);
            let tr_r = snap_rect(Rect::new(card.x + pad, cy, tr_w, SUBTABS_H - 4.0), s);
            let fv_r = snap_rect(Rect::new(tr_r.right() + 6.0, cy, fv_w, SUBTABS_H - 4.0), s);
            self.layout.subtab_trending_rect = Some(tr_r);
            self.layout.subtab_favorites_rect = Some(fv_r);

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

            let vp = snap_rect(
                Rect::new(
                    card.x + pad,
                    cy,
                    (card.w - pad * 2.0).max(80.0),
                    (card.bottom() - pad - cy).max(40.0),
                ),
                s,
            );
            self.layout.scroll_viewport_rect = vp;
            self.render_gif_grid(list, ts, snapshot, vp, s);
        } else {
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

    fn measure_subtab_width(&self, ts: &mut TextSystem, label: &str, s: f32) -> f32 {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(label, TextStyle::sans_bold(12.0, palette::TEXT));
        p.layout(ts, 240.0, s);
        (p.max_line_width_px() / s + 20.0).ceil().max(64.0)
    }

    fn render_gif_grid(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        vp: Rect,
        s: f32,
    ) {
        let query_lower = self.search_input.value().trim().to_lowercase();
        let entries: Vec<GifGridItem> = match self.gif_sub_tab {
            GifSubTab::Trending => {
                if !snapshot.gif_configured {
                    self.draw_centered_message(
                        list,
                        ts,
                        vp,
                        "Каталог GIF не настроен на сервере\nДобавьте переменную KLIPY_API_KEY",
                        palette::TEXT_MUTED,
                        s,
                    );
                    self.gif_scroll.set_bounds(vp.h, vp.h, s);
                    return;
                }
                if snapshot.gif_loading && snapshot.gif_items.is_empty() {
                    self.draw_centered_message(
                        list,
                        ts,
                        vp,
                        "Загрузка GIF…",
                        palette::TEXT_SECONDARY,
                        s,
                    );
                    self.gif_scroll.set_bounds(vp.h, vp.h, s);
                    return;
                }
                if let Some(err) = snapshot.gif_error.as_deref()
                    && snapshot.gif_items.is_empty()
                {
                    self.draw_centered_message(list, ts, vp, err, palette::ERROR, s);
                    self.gif_scroll.set_bounds(vp.h, vp.h, s);
                    return;
                }
                if snapshot.gif_items.is_empty() {
                    self.draw_centered_message(
                        list,
                        ts,
                        vp,
                        "Ничего не найдено",
                        palette::TEXT_MUTED,
                        s,
                    );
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
            }
            GifSubTab::Favorites => {
                let filtered: Vec<&FavoriteGifDto> = snapshot
                    .gif_favorites
                    .iter()
                    .filter(|fav| {
                        query_lower.is_empty()
                            || fav.title.to_lowercase().contains(&query_lower)
                            || fav.gif_key.to_lowercase().contains(&query_lower)
                    })
                    .collect();
                if filtered.is_empty() {
                    let msg = if !snapshot.gif_favorites_loaded && snapshot.gif_favorites.is_empty()
                    {
                        "Загрузка избранного…"
                    } else if !query_lower.is_empty() && !snapshot.gif_favorites.is_empty() {
                        "В избранном ничего не найдено"
                    } else {
                        "Нет избранных GIF\nНажмите ★ на любой GIF в пикере или чате"
                    };
                    self.draw_centered_message(list, ts, vp, msg, palette::TEXT_MUTED, s);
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
            }
        };

        let cols = 2usize;
        let rows = entries.len().div_ceil(cols);
        let content_h = (rows as f32 * (GIF_CARD_H + GIF_CARD_GAP) - GIF_CARD_GAP).max(0.0) + 4.0;
        self.gif_scroll.set_bounds(vp.h, content_h, s);
        let scroll_off = self.gif_scroll.offset_dp(s);

        let scrollbar_pad = if content_h > vp.h { 10.0 } else { 0.0 };
        let grid_w = (vp.w - scrollbar_pad).max(80.0);
        let card_w = ((grid_w - GIF_CARD_GAP) * 0.5).floor().max(40.0);

        list.push_clip(vp);
        for (idx, item) in entries.into_iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let cx = vp.x + col as f32 * (card_w + GIF_CARD_GAP);
            let cy = vp.y + row as f32 * (GIF_CARD_H + GIF_CARD_GAP) - scroll_off;
            if cy + GIF_CARD_H < vp.y - 4.0 || cy > vp.bottom() + 4.0 {
                continue;
            }
            let card_r = snap_rect(Rect::new(cx, cy, card_w, GIF_CARD_H), s);
            let hit_idx = self.layout.gif_cards.len();
            let card_hovered = self.hovered_gif_idx == Some(hit_idx);
            let star_hovered = self.hovered_gif_star_idx == Some(hit_idx);

            list.rounded_rect(card_r, [8.0; 4], palette::CODE_BG);

            let preview_state = snapshot.gif_previews.get(&item.preview_key);
            match preview_state {
                Some(GifPreviewState::Ready(decoded)) => {
                    if decoded.is_animated() {
                        self.visible_animated_keys.insert(item.preview_key.clone());
                    }
                    let tid = self.ensure_gif_texture(list, &item.preview_key, decoded);
                    list.image(card_r, tid, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
                }
                None | Some(GifPreviewState::Idle) => {
                    if !item.preview_key.is_empty()
                        && (item.preview_url_req.is_some() || item.attachment_id.is_some())
                        && !self.requested_preview_keys.contains_key(&item.preview_key)
                    {
                        self.requested_preview_keys
                            .insert(item.preview_key.clone(), false);
                        self.pending_commands.push(CoreCommand::RequestGifPreview {
                            key: item.preview_key.clone(),
                            url: item.preview_url_req,
                            attachment_id: item.attachment_id,
                        });
                    }
                    self.draw_gif_placeholder(list, ts, card_r, "GIF", s);
                }
                Some(GifPreviewState::Loading) => {
                    self.draw_gif_placeholder(list, ts, card_r, "…", s);
                }
                Some(GifPreviewState::Failed(_)) => {
                    self.draw_gif_placeholder(list, ts, card_r, "GIF", s);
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
            let is_fav = snapshot.gif_favorites.iter().any(|f| {
                f.gif_key == item.gif_key
                    || (!item.gif_url.is_empty() && f.gif_url == item.gif_url)
                    || (item.attachment_id.is_some() && f.attachment_id == item.attachment_id)
            });
            let star_r = snap_rect(
                Rect::new(
                    card_r.right() - GIF_STAR_SIZE - 6.0,
                    card_r.y + 6.0,
                    GIF_STAR_SIZE,
                    GIF_STAR_SIZE,
                ),
                s,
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
        self.gif_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }

    fn draw_gif_placeholder(
        &self,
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

    fn draw_centered_message(
        &self,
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

fn draw_top_tab(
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
                rect.x + 16.0,
                rect.bottom() - 2.0,
                (rect.w - 32.0).max(20.0),
                2.0,
            ),
            s,
        );
        list.rect(underline, palette::ACCENT);
    }
}

fn draw_subtab_pill(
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
