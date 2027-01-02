//! Virtualized center chat feed: header, message list with reply quotes,
//! markdown (`**bold**`, `` `code` ``, fenced code blocks), strict `http`/`https`
//! links, WebP image previews with ThumbHash & full-screen viewer, file cards,
//! emoji reactions, RBAC hover actions (Spec §4.3), composer with attachment
//! menu, and 64-emoji vendored picker.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rudis_core::ui_contract::{
    AppStateSnapshot, AttachmentLoadState, ChatSummaryView, CoreCommand, OutboxItemView,
    OutboxStatus, WsConnectionState,
};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_media::{DecodedRgba, decode_thumbhash_premul};
use rudis_proto::validation::MAX_ATTACHMENTS_PER_MSG;
use rudis_proto::{
    AttachmentDto, AttachmentKind, AttachmentUploadMode, ChatMemberRole, EffectiveNetworkMode,
    LinkPreviewDto, MessageDto,
};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{RenderCtx, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash};
use crate::chat_mentions::{
    MentionKeyOutcome, MentionMouseOutcome, MentionPopupState, apply_mention_insertion, mentions_me,
};
use crate::chat_overlays::{
    ChatButton, ComposerRenderState, OverlayDrawCtx, ViewerImage, chat_feed_desired_cursor,
    chat_overlays_desired_cursor, estimate_message_height, find_attachment, format_bytes,
    format_reply_preview, hit_attach_button, hit_chat_button, hit_empty_button, hit_viewer_button,
    image_preview_size, render_attach_menu, render_chat_header, render_composer_bar,
    render_file_card, render_image_viewer_shell, render_no_chat_selected,
};
pub use crate::chat_overlays::{
    InlineToken, MESSAGE_GROUP_WINDOW_SECS, MessageBlock, VENDORED_EMOJIS, can_delete_message,
    can_edit_message, is_message_grouped, is_safe_http_url, parse_message_blocks,
};
use crate::chat_selection::{
    ChatTextSelection, RenderedTextBlock, hit_test_blocks, hit_test_blocks_clamped,
};
use crate::chat_social::{
    LINK_PREVIEW_GAP_DP, TYPING_BAR_H, first_preview_url, link_preview_card_height,
    render_link_preview_card, render_typing_bar,
};
use crate::gif_emoji_picker::{
    GifEmojiPickerState, PickerEventCtx, PickerEventOutcome, PickerRenderCtx, PickerTab,
    draw_gif_star_badge, update_recent_emojis,
};
use crate::members_search::resolve_sender_name;
use crate::sidebar::{IconPillStyle, PROFILE_BAR_HEIGHT_DP, draw_icon_pill, format_short_time};
use crate::widgets::{
    ScrollArea, TextInput, TextInputOutcome, draw_card_with_fill, rect_contains, round_px,
    safe_scale, snap_dp, snap_rect,
};
use crate::{
    ElementState, FilePickMode, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent,
    Viewport,
};

const HEADER_H: f32 = 52.0;
pub const COMPOSER_MIN_H: f32 = PROFILE_BAR_HEIGHT_DP;
const COMPOSER_MAX_H: f32 = 140.0;
const COMPOSER_PAD_X: f32 = 10.0;
const COMPOSER_PAD_Y: f32 = 9.0;
const COMPOSER_GAP: f32 = 6.0;
const COMPOSER_BTN_SIZE: f32 = 34.0;
const COMPOSER_FONT_SIZE: f32 = 14.0;
const COMPOSER_TEXT_PAD_X: f32 = 12.0;
const COMPOSER_TEXT_PAD_Y: f32 = 7.0;
const MESSAGE_GAP_GROUPED_DP: f32 = 3.0;
const MESSAGE_GAP_NEW_GROUP_DP: f32 = 14.0;
const OVERSCAN_DP: f32 = 220.0;
const UI_TEX_BASE: u32 = 0x4000_0000;
const FALLBACK_RECENT_IMAGE_PREVIEW_LIMIT: usize = 12;
const MAX_VISIBLE_IMAGE_PREVIEW_WINDOW: usize = 24;
const MAX_MISSING_PREVIEW_ATTEMPTS_PER_VIEW: u8 = 2;
const MAX_STATIC_GIF_PROMOTE_ATTEMPTS_PER_VIEW: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingPreviewReq {
    Missing,
    PromoteStatic,
}

/// Side-effect outcomes emitted by [`ChatFeedState`] for [`crate::UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatFeedOutcome {
    None,
    OpenSearch,
    ToggleMembers,
    OpenNewDm,
    OpenNewGroup,
    OpenOwnProfile,
}

/// Target of the emoji picker popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmojiPickerTarget {
    Composer,
    Reaction { chat_id: Uuid, message_id: Uuid },
}

/// Hover action button on a message row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverActionKind {
    React,
    Reply,
    Edit,
    Delete,
}

/// Recorded hit-box for a message hover action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverActionHit {
    pub message_id: Uuid,
    pub kind: HoverActionKind,
    pub rect: Rect,
}

/// Recorded hit-box for a clickable reply quote header on a message row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplyHeaderHit {
    pub rect: Rect,
    pub target_message_id: Uuid,
}

/// Recorded hit-box for a `★` favorite button on a GIF attachment in the feed.
#[derive(Clone, Debug, PartialEq)]
pub struct GifAttachmentStarHit {
    pub attachment_id: Uuid,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub rect: Rect,
}

/// Recorded hit-boxes for the chat feed and its popovers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatFeedLayout {
    pub area_rect: Rect,
    pub header_voice_rect: Option<Rect>,
    pub header_video_rect: Option<Rect>,
    pub header_search_rect: Option<Rect>,
    pub header_members_rect: Option<Rect>,
    pub feed_viewport_rect: Rect,
    pub message_rows: Vec<(Uuid, Rect)>,
    pub text_blocks: Vec<RenderedTextBlock>,
    pub link_hits: Vec<(Rect, String)>,
    pub reaction_hits: Vec<(Uuid, String, Rect)>,
    pub image_hits: Vec<(Uuid, Rect)>,
    pub gif_star_hits: Vec<GifAttachmentStarHit>,
    pub file_hits: Vec<(Uuid, String, Rect)>,
    pub outbox_retry_hits: Vec<(Uuid, Rect)>,
    pub own_avatar_hits: Vec<Rect>,
    pub reply_hits: Vec<ReplyHeaderHit>,
    pub hover_actions: Vec<HoverActionHit>,
    pub scroll_down_btn_rect: Option<Rect>,
    pub composer_rect: Rect,
    pub attach_btn_rect: Rect,
    pub attach_photo_rect: Option<Rect>,
    pub attach_file_rect: Option<Rect>,
    pub composer_input_rect: Rect,
    pub gif_btn_rect: Rect,
    pub emoji_btn_rect: Rect,
    pub banner_close_rect: Option<Rect>,
    pub emoji_picker_rect: Option<Rect>,
    pub emoji_cells: Vec<(&'static str, Rect)>,
    pub viewer_card_rect: Option<Rect>,
    pub viewer_close_rect: Option<Rect>,
    pub viewer_save_rect: Option<Rect>,
    pub empty_new_dm_rect: Option<Rect>,
    pub empty_new_group_rect: Option<Rect>,
}

struct CachedTexture {
    tex_id: TextureId,
    w: u32,
    h: u32,
    rgba_premul: Arc<[u8]>,
    uploaded: bool,
}

struct GifAnimState {
    frame_idx: usize,
    elapsed_ms: f32,
    uploaded_frame_idx: Option<usize>,
    frame_delays: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct JumpHighlight {
    message_id: Uuid,
    elapsed_s: f32,
    duration_s: f32,
}

impl JumpHighlight {
    fn new(message_id: Uuid) -> Self {
        Self {
            message_id,
            elapsed_s: 0.0,
            duration_s: 1.6,
        }
    }

    fn intensity(&self) -> f32 {
        let e = self.elapsed_s.max(0.0);
        if e >= self.duration_s {
            return 0.0;
        }
        if e < 0.15 {
            (e / 0.15).clamp(0.0, 1.0)
        } else if e < 0.45 {
            1.0
        } else {
            let fade_dur = (self.duration_s - 0.45).max(0.001);
            let t = ((e - 0.45) / fade_dur).clamp(0.0, 1.0);
            (1.0 - t).powi(3)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingReplyJump {
    chat_id: Uuid,
    target_message_id: Uuid,
    remaining_loads: u8,
    last_oldest_seq: Option<i64>,
}

/// Local UI state for the center chat feed, composer, emoji picker, and viewer.
pub struct ChatFeedState {
    pub scroll: ScrollArea,
    pub stick_to_bottom: bool,
    pub composer: TextInput,
    pub reply_to: Option<Uuid>,
    pub editing_message_id: Option<Uuid>,
    pub local_error: Option<String>,
    pub attach_menu_open: bool,
    pub file_drag_hover: Option<Option<String>>,
    pub emoji_picker: Option<EmojiPickerTarget>,
    pub picker: GifEmojiPickerState,
    pub image_viewer_attachment: Option<Uuid>,
    pub mention_popup: MentionPopupState,
    pub hovered_message_id: Option<Uuid>,
    hovered_image_id: Option<Uuid>,
    hovered_gif_star_id: Option<Uuid>,
    hovered_own_avatar: Option<Rect>,
    pub text_selection: Option<ChatTextSelection>,
    prev_text_blocks: Vec<RenderedTextBlock>,
    hovered_btn: Option<ChatButton>,
    hovered_file_id: Option<Uuid>,
    pointer_pos: Option<(f32, f32)>,
    last_chat_id: Option<Uuid>,
    last_load_older_seq: Option<i64>,
    last_load_newer_seq: Option<i64>,
    jump_to_latest_in_flight: bool,
    pending_scroll_to_bottom: bool,
    needs_extra_frame: bool,
    jump_highlight: Option<JumpHighlight>,
    pending_reply_jump: Option<PendingReplyJump>,
    pending_scroll_to_message: Option<(Uuid, bool)>,
    pending_jump_seq: Option<(Uuid, i64)>,
    pending_jump_window_replaced: bool,
    last_around_seq: Option<i64>,
    active_search_highlight_seq: Option<i64>,
    search_highlight_dismissed_seq: Option<i64>,
    last_window_first_id: Option<Uuid>,
    last_window_last_id: Option<Uuid>,
    pending_prepend_anchor: Option<Uuid>,
    cached_heights: HashMap<(Uuid, u32, bool, usize), f32>,
    y_offsets: Vec<f32>,
    msg_heights: Vec<f32>,
    next_tex_id: u32,
    thumbhash_textures: HashMap<Uuid, Option<CachedTexture>>,
    decoded_textures: HashMap<Uuid, (TextureId, usize)>,
    gif_anims: HashMap<Uuid, GifAnimState>,
    visible_animated_gifs: HashSet<Uuid>,
    pending_free_textures: Vec<TextureId>,
    requested_attachments: HashMap<Uuid, PendingPreviewReq>,
    seen_loading_attachments: HashSet<Uuid>,
    attachment_load_attempts: HashMap<Uuid, u8>,
    acknowledged_failed_attachments: HashSet<Uuid>,
    last_viewport_attachments: HashSet<Uuid>,
    last_ws_state: Option<WsConnectionState>,
    last_scale: f32,
    requested_preview_urls: HashSet<String>,
    in_flight_uploads: HashMap<Uuid, usize>,
    last_seen_pending_uploads: HashMap<Uuid, usize>,
    last_status_banner: Option<String>,
    last_status_banner_seq: u64,
    dismissed_status_banner_seq: Option<u64>,
    pending_commands: Vec<CoreCommand>,
    last_rendered_messages: usize,
    layout: ChatFeedLayout,
}

impl Default for ChatFeedState {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatFeedState {
    pub fn new() -> Self {
        Self {
            scroll: ScrollArea::new(),
            stick_to_bottom: true,
            composer: TextInput::multiline("Написать сообщение...")
                .with_font_size(COMPOSER_FONT_SIZE)
                .with_padding(COMPOSER_TEXT_PAD_X, COMPOSER_TEXT_PAD_Y),
            reply_to: None,
            editing_message_id: None,
            local_error: None,
            attach_menu_open: false,
            file_drag_hover: None,
            emoji_picker: None,
            picker: GifEmojiPickerState::new(),
            image_viewer_attachment: None,
            mention_popup: MentionPopupState::default(),
            hovered_message_id: None,
            hovered_image_id: None,
            hovered_gif_star_id: None,
            hovered_own_avatar: None,
            text_selection: None,
            prev_text_blocks: Vec::new(),
            hovered_btn: None,
            hovered_file_id: None,
            pointer_pos: None,
            last_chat_id: None,
            last_load_older_seq: None,
            last_load_newer_seq: None,
            jump_to_latest_in_flight: false,
            pending_scroll_to_bottom: true,
            needs_extra_frame: false,
            jump_highlight: None,
            pending_reply_jump: None,
            pending_scroll_to_message: None,
            pending_jump_seq: None,
            pending_jump_window_replaced: false,
            last_around_seq: None,
            active_search_highlight_seq: None,
            search_highlight_dismissed_seq: None,
            last_window_first_id: None,
            last_window_last_id: None,
            pending_prepend_anchor: None,
            cached_heights: HashMap::new(),
            y_offsets: Vec::new(),
            msg_heights: Vec::new(),
            next_tex_id: UI_TEX_BASE,
            thumbhash_textures: HashMap::new(),
            decoded_textures: HashMap::new(),
            gif_anims: HashMap::new(),
            visible_animated_gifs: HashSet::new(),
            pending_free_textures: Vec::new(),
            requested_attachments: HashMap::new(),
            seen_loading_attachments: HashSet::new(),
            attachment_load_attempts: HashMap::new(),
            acknowledged_failed_attachments: HashSet::new(),
            last_viewport_attachments: HashSet::new(),
            last_ws_state: None,
            last_scale: 1.0,
            requested_preview_urls: HashSet::new(),
            in_flight_uploads: HashMap::new(),
            last_seen_pending_uploads: HashMap::new(),
            last_status_banner: None,
            last_status_banner_seq: 0,
            dismissed_status_banner_seq: None,
            pending_commands: Vec::new(),
            last_rendered_messages: 0,
            layout: ChatFeedLayout::default(),
        }
    }

    pub(crate) fn active_status_banner<'a>(
        &self,
        snapshot: &'a AppStateSnapshot,
    ) -> Option<&'a str> {
        let text = snapshot
            .status_banner
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if self.dismissed_status_banner_seq == Some(snapshot.status_banner_seq) {
            None
        } else {
            Some(text)
        }
    }

    pub fn layout(&self) -> &ChatFeedLayout {
        &self.layout
    }

    pub fn last_rendered_messages(&self) -> usize {
        self.last_rendered_messages
    }

    /// Focuses the message composer input.
    pub fn focus_composer(&mut self) {
        self.composer.set_focused(true);
    }

    /// Closes all active feed overlays and popovers at once.
    pub fn dismiss_overlays(&mut self) {
        self.image_viewer_attachment = None;
        if self.emoji_picker.is_some() {
            self.emoji_picker = None;
            self.picker.on_close();
        }
        self.mention_popup.clear();
        self.attach_menu_open = false;
        self.file_drag_hover = None;
        self.hovered_btn = None;
    }

    /// Requests scrolling to and highlighting a search-jumped message sequence.
    pub fn request_jump_to_seq(&mut self, chat_id: Uuid, seq: i64) {
        self.pending_jump_seq = Some((chat_id, seq));
        self.pending_jump_window_replaced = false;
        self.pending_reply_jump = None;
        self.jump_to_latest_in_flight = false;
        self.active_search_highlight_seq = Some(seq);
        self.search_highlight_dismissed_seq = None;
        self.stick_to_bottom = false;
        self.pending_scroll_to_bottom = false;
    }

    /// Immediately clears the purple search jump highlight locally.
    pub fn clear_search_highlight(&mut self) {
        self.search_highlight_dismissed_seq = self
            .active_search_highlight_seq
            .or(self.last_around_seq)
            .or(Some(i64::MIN));
        self.active_search_highlight_seq = None;
        self.pending_jump_seq = None;
        self.pending_jump_window_replaced = false;
    }

    /// Returns `true` when a search-jump highlight is currently active.
    pub fn has_search_highlight(&self) -> bool {
        self.active_search_highlight_seq.is_some()
            && self.search_highlight_dismissed_seq != self.active_search_highlight_seq
    }

    /// Returns `true` when any feed animation (scroll, jump highlight, extra frame,
    /// GIF, composer, or picker) is active.
    pub fn is_animating(&self) -> bool {
        self.has_active_animations()
    }

    /// Immediately settles all running feed animations and one-shot redraw flags.
    pub fn settle_animations(&mut self) {
        self.scroll.settle();
        self.composer.settle_animations();
        self.picker.settle_animations();
        self.jump_highlight = None;
        self.needs_extra_frame = false;
    }

    /// Advances smooth scroll, jump highlight, composer animations, and visible animated GIFs.
    /// Returns `true` if any animation progressed, a GIF frame changed, or an extra frame was requested.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        let scroll_active = self.scroll.tick(dt_secs);
        let composer_active = self.composer.tick_animations(dt_secs);
        let mut highlight_active = false;
        if dt_secs.is_finite()
            && dt_secs > 0.0
            && let Some(hl) = &mut self.jump_highlight
        {
            hl.elapsed_s += dt_secs.min(0.1);
            highlight_active = true;
            if hl.elapsed_s >= hl.duration_s {
                self.jump_highlight = None;
            }
        }
        let extra_frame = std::mem::take(&mut self.needs_extra_frame);
        let mut gif_frame_changed = false;
        if dt_secs.is_finite() && dt_secs > 0.0 && !self.visible_animated_gifs.is_empty() {
            let dt_ms = (dt_secs * 1000.0).min(1000.0);
            const MAX_STEPS_PER_TICK: usize = 8;
            for att_id in &self.visible_animated_gifs {
                let Some(anim) = self.gif_anims.get_mut(att_id) else {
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
        let picker_active = self.picker.tick_animations(dt_secs);
        scroll_active
            || composer_active
            || highlight_active
            || extra_frame
            || gif_frame_changed
            || picker_active
    }

    /// Returns `true` when smooth scroll, jump highlight, composer, picker, or any visible animated GIF is active.
    pub fn has_active_animations(&self) -> bool {
        self.has_smooth_animations()
            || !self.visible_animated_gifs.is_empty()
            || self.picker.has_active_animations()
    }

    /// Returns `true` when smooth frame-by-frame animations (scroll, jump highlight,
    /// composer/picker scroll, or pending extra layout frame) are active, excluding GIF timers.
    pub fn has_smooth_animations(&self) -> bool {
        self.scroll.is_animating()
            || self.jump_highlight.is_some()
            || self.needs_extra_frame
            || self.composer.is_animating()
            || self.picker.has_smooth_animations()
    }

    /// Returns the delay until the next animation wake-up is needed, or `None` when idle.
    pub fn next_animation_wake(&self) -> Option<std::time::Duration> {
        if self.has_smooth_animations() {
            return Some(std::time::Duration::from_millis(4));
        }
        let mut min_wake = self.picker.next_animation_wake();
        for att_id in &self.visible_animated_gifs {
            let Some(anim) = self.gif_anims.get(att_id) else {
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
            let rem = (delay - anim.elapsed_ms).max(0.0).ceil().clamp(4.0, 1000.0) as u64;
            let dur = std::time::Duration::from_millis(rem);
            min_wake = Some(match min_wake {
                Some(cur) => cur.min(dur),
                None => dur,
            });
        }
        min_wake
    }

    /// Returns `true` while the multiline composer scrollbar thumb is actively dragged.
    pub fn composer_scrollbar_dragging(&self) -> bool {
        self.composer.is_scrollbar_dragging()
    }

    /// Returns `true` while the user is actively dragging a text selection in the feed.
    pub fn is_selecting_text(&self) -> bool {
        self.text_selection.as_ref().is_some_and(|s| s.dragging)
    }

    pub fn set_hovered_message(&mut self, msg_id: Option<Uuid>) {
        self.hovered_message_id = msg_id;
    }

    pub fn open_emoji_picker(&mut self, target: EmojiPickerTarget) {
        self.emoji_picker = Some(target);
        self.attach_menu_open = false;
        let _ = self.picker.prepare_open(PickerTab::Emojis, None);
    }

    /// Opens the unified picker in Composer mode on the GIFs tab and returns any
    /// initial load commands (`LoadGifTrending`, `LoadGifFavorites`).
    pub fn open_gif_picker(&mut self, snapshot: &AppStateSnapshot) -> Vec<CoreCommand> {
        self.emoji_picker = Some(EmojiPickerTarget::Composer);
        self.attach_menu_open = false;
        self.picker.prepare_open(PickerTab::Gifs, Some(snapshot))
    }

    /// Returns `true` when the picker popover is open and its search input is focused.
    pub fn is_picker_search_focused(&self) -> bool {
        self.emoji_picker.is_some() && self.picker.is_search_focused()
    }

    pub fn is_file_drag_hovering(&self) -> bool {
        self.file_drag_hover.is_some()
    }

    pub fn clear_file_drag_hover(&mut self) {
        self.file_drag_hover = None;
    }

    pub fn close_overlays(&mut self) -> bool {
        if self.image_viewer_attachment.is_some() {
            self.image_viewer_attachment = None;
            return true;
        }
        if self.emoji_picker.is_some() {
            self.emoji_picker = None;
            self.picker.on_close();
            return true;
        }
        if self.mention_popup.is_open() {
            self.mention_popup.clear();
            return true;
        }
        if self.attach_menu_open {
            self.attach_menu_open = false;
            return true;
        }
        false
    }

    pub fn has_blocking_overlay(&self) -> bool {
        self.image_viewer_attachment.is_some()
            || self.emoji_picker.is_some()
            || self.attach_menu_open
    }

    pub fn desired_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        if self.mention_popup.is_pointer_over_row(pointer)
            || self.scroll.is_hovered()
            || self.scroll.is_dragging()
            || self.composer.is_scrollbar_active()
        {
            return UiCursor::Pointer;
        }
        if self.text_selection.as_ref().is_some_and(|sel| sel.dragging) {
            return UiCursor::Text;
        }
        if let Some((x_dp, y_dp)) = pointer {
            if self
                .layout
                .scroll_down_btn_rect
                .is_some_and(|r| rect_contains(r, x_dp, y_dp))
            {
                return UiCursor::Pointer;
            }
            if rect_contains(self.layout.feed_viewport_rect, x_dp, y_dp)
                && self
                    .layout
                    .reply_hits
                    .iter()
                    .any(|h| rect_contains(h.rect, x_dp, y_dp))
            {
                return UiCursor::Pointer;
            }
        }
        let cursor = chat_feed_desired_cursor(&self.layout, pointer);
        if cursor == UiCursor::Default
            && let Some((x_dp, y_dp)) = pointer
            && rect_contains(self.layout.feed_viewport_rect, x_dp, y_dp)
            && self
                .layout
                .text_blocks
                .iter()
                .any(|b| rect_contains(b.rect, x_dp, y_dp))
        {
            return UiCursor::Text;
        }
        cursor
    }

    pub fn desired_overlay_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        if self.image_viewer_attachment.is_some() {
            return chat_overlays_desired_cursor(&self.layout, true, false, false, pointer);
        }
        if self.emoji_picker.is_some() {
            let mut cursor = self
                .picker
                .desired_cursor(&self.layout.emoji_cells, pointer);
            if cursor == UiCursor::Default
                && pointer.is_some_and(|(x, y)| {
                    rect_contains(self.layout.gif_btn_rect, x, y)
                        || rect_contains(self.layout.emoji_btn_rect, x, y)
                })
            {
                cursor = UiCursor::Pointer;
            }
            return cursor;
        }
        if self.attach_menu_open {
            return chat_overlays_desired_cursor(&self.layout, false, false, true, pointer);
        }
        if self.mention_popup.is_pointer_over_row(pointer) {
            return UiCursor::Pointer;
        }
        UiCursor::Default
    }

    pub fn drain_pending_commands(&mut self) -> Vec<CoreCommand> {
        let mut cmds = std::mem::take(&mut self.pending_commands);
        cmds.extend(self.picker.drain_pending_commands());
        cmds
    }

    fn in_flight_uploads_for(&self, chat_id: Uuid) -> usize {
        self.in_flight_uploads.get(&chat_id).copied().unwrap_or(0)
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        let mut pending_counts: HashMap<Uuid, usize> = HashMap::new();
        for att in &snapshot.pending_uploads {
            *pending_counts.entry(att.chat_id).or_insert(0) += 1;
        }
        let error_arrived = snapshot.status_banner.is_some()
            && (snapshot.status_banner != self.last_status_banner
                || snapshot.status_banner_seq != self.last_status_banner_seq);
        if error_arrived {
            self.in_flight_uploads.clear();
        } else {
            let tracked_chats: HashSet<Uuid> = self
                .in_flight_uploads
                .keys()
                .chain(self.last_seen_pending_uploads.keys())
                .chain(pending_counts.keys())
                .copied()
                .collect();
            for cid in tracked_chats {
                let cur = pending_counts.get(&cid).copied().unwrap_or(0);
                let prev = self
                    .last_seen_pending_uploads
                    .get(&cid)
                    .copied()
                    .unwrap_or(0);
                if cur == 0 && prev > 0 {
                    self.in_flight_uploads.remove(&cid);
                } else if cur > prev {
                    let delta = cur - prev;
                    if let Some(count) = self.in_flight_uploads.get_mut(&cid) {
                        *count = count.saturating_sub(delta);
                        if *count == 0 {
                            self.in_flight_uploads.remove(&cid);
                        }
                    }
                }
            }
        }
        let prev_first_id = self.last_window_first_id;
        let prev_last_id = self.last_window_last_id;
        let chat_changed = self.last_chat_id != snapshot.selected_chat_id;
        let ws_reconnected = snapshot.ws_state == WsConnectionState::Connected
            && self
                .last_ws_state
                .is_some_and(|prev| prev != WsConnectionState::Connected);
        self.last_ws_state = Some(snapshot.ws_state);
        if chat_changed {
            self.last_chat_id = snapshot.selected_chat_id;
            self.last_load_older_seq = None;
            self.last_load_newer_seq = None;
            self.jump_to_latest_in_flight = false;
            self.reply_to = None;
            if self.editing_message_id.take().is_some() {
                self.composer.set_value("");
            }
            self.local_error = None;
            self.attach_menu_open = false;
            self.file_drag_hover = None;
            self.emoji_picker = None;
            self.picker.on_close();
            self.image_viewer_attachment = None;
            self.hovered_btn = None;
            self.layout.viewer_card_rect = None;
            self.layout.viewer_close_rect = None;
            self.layout.viewer_save_rect = None;
            self.mention_popup.clear();
            self.hovered_message_id = None;
            self.hovered_image_id = None;
            self.hovered_gif_star_id = None;
            self.hovered_own_avatar = None;
            self.text_selection = None;
            self.prev_text_blocks.clear();
            self.cached_heights.clear();
            self.y_offsets.clear();
            self.msg_heights.clear();
            self.gif_anims.clear();
            self.visible_animated_gifs.clear();
            self.requested_attachments.clear();
            self.seen_loading_attachments.clear();
            self.attachment_load_attempts.clear();
            self.acknowledged_failed_attachments.clear();
            self.last_viewport_attachments.clear();
            self.requested_preview_urls.clear();
            self.reclaim_all_attachment_textures();
            self.scroll.set_offset_dp(0.0, 1.0);
            self.needs_extra_frame = false;
            self.jump_highlight = None;
            self.pending_reply_jump = None;
            self.pending_scroll_to_message = None;
            self.pending_prepend_anchor = None;
            self.last_around_seq = snapshot.around_seq;
            self.search_highlight_dismissed_seq = None;
            let keep_pending_jump = self
                .pending_jump_seq
                .is_some_and(|(cid, _)| Some(cid) == snapshot.selected_chat_id);
            if keep_pending_jump {
                self.pending_jump_window_replaced = true;
                self.stick_to_bottom = false;
                self.pending_scroll_to_bottom = false;
            } else if let (Some(cid), Some(seq)) = (snapshot.selected_chat_id, snapshot.around_seq)
            {
                self.active_search_highlight_seq = Some(seq);
                self.pending_jump_seq = Some((cid, seq));
                self.pending_jump_window_replaced = true;
                self.stick_to_bottom = false;
                self.pending_scroll_to_bottom = false;
            } else {
                self.active_search_highlight_seq = None;
                self.pending_jump_seq = None;
                self.pending_jump_window_replaced = false;
                self.stick_to_bottom = true;
                self.pending_scroll_to_bottom = true;
            }
        } else {
            if let Some(edit_id) = self.editing_message_id
                && snapshot
                    .messages
                    .iter()
                    .any(|m| m.id == edit_id && m.deleted_at.is_some())
            {
                self.editing_message_id = None;
                self.composer.set_value("");
                self.mention_popup.clear();
            }
            if let Some(reply_id) = self.reply_to
                && snapshot
                    .messages
                    .iter()
                    .any(|m| m.id == reply_id && m.deleted_at.is_some())
            {
                self.reply_to = None;
            }
            if error_arrived {
                self.pending_reply_jump = None;
                self.jump_to_latest_in_flight = false;
            }
            self.prune_evicted_decoded_textures(snapshot);
            if ws_reconnected {
                self.acknowledged_failed_attachments.clear();
                self.attachment_load_attempts.clear();
                self.requested_attachments.retain(|att_id, _| {
                    matches!(
                        snapshot.attachment_states.get(att_id),
                        Some(AttachmentLoadState::Loading { .. })
                    )
                });
                self.seen_loading_attachments
                    .retain(|att_id| self.requested_attachments.contains_key(att_id));
            }
            if self.requested_preview_urls.len() > 512 {
                self.requested_preview_urls.clear();
            }

            let window_replaced = prev_first_id.is_some()
                && !snapshot.messages.is_empty()
                && !snapshot
                    .messages
                    .iter()
                    .any(|m| Some(m.id) == prev_first_id || Some(m.id) == prev_last_id);
            let around_changed = snapshot.around_seq != self.last_around_seq;
            if around_changed {
                self.last_around_seq = snapshot.around_seq;
                if let Some(seq) = snapshot.around_seq {
                    self.search_highlight_dismissed_seq = None;
                    self.active_search_highlight_seq = Some(seq);
                    self.pending_reply_jump = None;
                    self.jump_to_latest_in_flight = false;
                    if let Some(cid) = snapshot.selected_chat_id {
                        self.pending_jump_seq = Some((cid, seq));
                    }
                    self.pending_jump_window_replaced =
                        self.pending_jump_window_replaced || window_replaced;
                    self.stick_to_bottom = false;
                    self.pending_scroll_to_bottom = false;
                    self.pending_prepend_anchor = None;
                } else {
                    self.search_highlight_dismissed_seq = None;
                    self.active_search_highlight_seq = None;
                }
            } else if window_replaced && self.pending_jump_seq.is_some() {
                self.pending_jump_window_replaced = true;
                self.pending_prepend_anchor = None;
            }

            if !around_changed
                && !window_replaced
                && self.pending_jump_seq.is_none()
                && self.pending_scroll_to_message.is_none()
                && let Some(prev_first) = prev_first_id
                && let Some(k) = snapshot.messages.iter().position(|m| m.id == prev_first)
                && k > 0
                && self.pending_prepend_anchor.is_none()
            {
                self.pending_prepend_anchor = Some(prev_first);
            }
            if let Some(anchor_id) = self.pending_prepend_anchor
                && !snapshot.messages.iter().any(|m| m.id == anchor_id)
            {
                self.pending_prepend_anchor = None;
            }
        }
        self.last_window_first_id = snapshot.messages.first().map(|m| m.id);
        self.last_window_last_id = snapshot.messages.last().map(|m| m.id);
        self.last_seen_pending_uploads = pending_counts;
        if snapshot.status_banner != self.last_status_banner
            || snapshot.status_banner_seq != self.last_status_banner_seq
        {
            self.dismissed_status_banner_seq = None;
        }
        self.last_status_banner = snapshot.status_banner.clone();
        self.last_status_banner_seq = snapshot.status_banner_seq;
        let Some(chat_id) = snapshot.selected_chat_id else {
            return;
        };
        if let (Some(last_seq), Some(cur_first)) = (
            self.last_load_older_seq,
            Self::oldest_message_seq(snapshot, chat_id),
        ) && cur_first < last_seq
        {
            self.last_load_older_seq = None;
        }
        if !snapshot.has_newer_messages {
            self.last_load_newer_seq = None;
            self.jump_to_latest_in_flight = false;
        } else if let (Some(last_seq), Some(cur_last)) = (
            self.last_load_newer_seq,
            Self::newest_message_seq(snapshot, chat_id),
        ) && cur_last > last_seq
        {
            self.last_load_newer_seq = None;
        }

        if let Some(mut pending) = self.pending_reply_jump {
            if pending.chat_id != chat_id {
                self.pending_reply_jump = None;
            } else if snapshot
                .messages
                .iter()
                .any(|m| m.id == pending.target_message_id)
            {
                self.pending_reply_jump = None;
                self.pending_prepend_anchor = None;
                self.pending_scroll_to_message = Some((pending.target_message_id, true));
                self.jump_highlight = Some(JumpHighlight::new(pending.target_message_id));
                self.stick_to_bottom = false;
                self.pending_scroll_to_bottom = false;
            } else if !snapshot.has_older_messages {
                self.pending_reply_jump = None;
            } else {
                let cur_oldest = Self::oldest_message_seq(snapshot, chat_id);
                let loaded_page = match (cur_oldest, pending.last_oldest_seq) {
                    (Some(cur), Some(prev)) => cur < prev,
                    (Some(_), None) => true,
                    _ => false,
                };
                if loaded_page {
                    if pending.remaining_loads == 0 {
                        self.pending_reply_jump = None;
                    } else {
                        pending.remaining_loads = pending.remaining_loads.saturating_sub(1);
                        pending.last_oldest_seq = cur_oldest;
                        self.pending_reply_jump = Some(pending);
                        let key = cur_oldest.unwrap_or(i64::MAX);
                        if self.last_load_older_seq != Some(key) {
                            self.last_load_older_seq = Some(key);
                            self.pending_commands
                                .push(CoreCommand::LoadOlderMessages { chat_id });
                        }
                    }
                }
            }
        }
        self.reconcile_requested_attachments(snapshot);
        self.enqueue_visible_image_previews(snapshot, chat_id, None);
        let mut preview_urls = Vec::new();
        for msg in snapshot
            .messages
            .iter()
            .rev()
            .filter(|m| m.chat_id == chat_id && m.deleted_at.is_none())
        {
            if let Some(url) = first_preview_url(&msg.body)
                && !snapshot.link_previews.contains_key(&url)
                && self.requested_preview_urls.insert(url.clone())
            {
                preview_urls.push(url);
                if preview_urls.len() >= 5 {
                    break;
                }
            }
        }
        if !preview_urls.is_empty() {
            self.pending_commands
                .push(CoreCommand::RequestLinkPreviews { urls: preview_urls });
        }
    }

    /// Clears session-bound composer/overlay state and queues all cached
    /// attachment textures for GPU reclamation on the next render.
    pub fn reset_session(&mut self) {
        self.composer.set_value("");
        self.composer.set_focused(false);
        self.reply_to = None;
        self.editing_message_id = None;
        self.local_error = None;
        self.attach_menu_open = false;
        self.emoji_picker = None;
        self.picker.reset_session();
        self.image_viewer_attachment = None;
        self.mention_popup.clear();
        self.hovered_message_id = None;
        self.hovered_image_id = None;
        self.hovered_gif_star_id = None;
        self.text_selection = None;
        self.prev_text_blocks.clear();
        self.hovered_btn = None;
        self.hovered_file_id = None;
        self.pointer_pos = None;
        self.last_chat_id = None;
        self.last_load_older_seq = None;
        self.last_load_newer_seq = None;
        self.jump_to_latest_in_flight = false;
        self.stick_to_bottom = true;
        self.pending_scroll_to_bottom = true;
        self.needs_extra_frame = false;
        self.jump_highlight = None;
        self.pending_reply_jump = None;
        self.pending_scroll_to_message = None;
        self.pending_jump_seq = None;
        self.pending_jump_window_replaced = false;
        self.last_around_seq = None;
        self.active_search_highlight_seq = None;
        self.search_highlight_dismissed_seq = None;
        self.last_window_first_id = None;
        self.last_window_last_id = None;
        self.pending_prepend_anchor = None;
        self.in_flight_uploads.clear();
        self.last_seen_pending_uploads.clear();
        self.last_status_banner = None;
        self.last_status_banner_seq = 0;
        self.dismissed_status_banner_seq = None;
        self.cached_heights.clear();
        self.y_offsets.clear();
        self.msg_heights.clear();
        self.gif_anims.clear();
        self.visible_animated_gifs.clear();
        self.requested_attachments.clear();
        self.seen_loading_attachments.clear();
        self.attachment_load_attempts.clear();
        self.acknowledged_failed_attachments.clear();
        self.last_viewport_attachments.clear();
        self.last_ws_state = None;
        self.requested_preview_urls.clear();
        self.pending_commands.clear();
        self.scroll.set_offset_dp(0.0, 1.0);
        self.reclaim_all_attachment_textures();
    }

    fn reclaim_all_attachment_textures(&mut self) {
        for (_, (tid, _)) in self.decoded_textures.drain() {
            self.pending_free_textures.push(tid);
        }
        for (_, cached) in self.thumbhash_textures.drain() {
            if let Some(entry) = cached
                && entry.uploaded
            {
                self.pending_free_textures.push(entry.tex_id);
            }
        }
    }

    fn prune_evicted_decoded_textures(&mut self, snapshot: &AppStateSnapshot) {
        self.decoded_textures.retain(|att_id, (tid, _)| {
            if snapshot.decoded_images.contains_key(att_id) {
                true
            } else {
                self.pending_free_textures.push(*tid);
                false
            }
        });
        self.gif_anims.retain(|att_id, _| {
            snapshot
                .decoded_images
                .get(att_id)
                .is_some_and(|decoded| decoded.is_animated())
        });
    }

    fn reconcile_requested_attachments(&mut self, snapshot: &AppStateSnapshot) {
        self.acknowledged_failed_attachments
            .retain(|att_id| !snapshot.decoded_images.contains_key(att_id));

        let mut completed = Vec::new();
        for (&att_id, &kind) in &self.requested_attachments {
            let st = snapshot.attachment_states.get(&att_id);
            let dec = snapshot.decoded_images.get(&att_id);
            if matches!(st, Some(AttachmentLoadState::Loading { .. })) {
                self.seen_loading_attachments.insert(att_id);
                continue;
            }
            match kind {
                PendingPreviewReq::Missing => {
                    if dec.is_some() {
                        self.seen_loading_attachments.remove(&att_id);
                        completed.push(att_id);
                    } else if matches!(st, Some(AttachmentLoadState::Failed(_))) {
                        let saw_loading = self.seen_loading_attachments.remove(&att_id);
                        if saw_loading || !self.acknowledged_failed_attachments.contains(&att_id) {
                            self.acknowledged_failed_attachments.insert(att_id);
                            completed.push(att_id);
                        }
                    } else if self.seen_loading_attachments.remove(&att_id) {
                        completed.push(att_id);
                    }
                }
                PendingPreviewReq::PromoteStatic => {
                    if dec.is_none()
                        || dec.is_some_and(|d| d.is_animated())
                        || self.seen_loading_attachments.remove(&att_id)
                    {
                        completed.push(att_id);
                    }
                }
            }
        }
        for att_id in completed {
            self.requested_attachments.remove(&att_id);
        }
    }

    fn enqueue_visible_image_previews(
        &mut self,
        snapshot: &AppStateSnapshot,
        chat_id: Uuid,
        explicit_range: Option<std::ops::RangeInclusive<usize>>,
    ) {
        // Collect candidate image attachments in oldest-to-newest order so that newest
        // visible images are cached last and retain highest LRU recency.
        let mut candidates: Vec<&AttachmentDto> = Vec::new();
        let range_opt = explicit_range.or_else(|| {
            if self.layout.feed_viewport_rect.h > 0.0
                && !self.y_offsets.is_empty()
                && self.pending_prepend_anchor.is_none()
                && !self.pending_scroll_to_bottom
                && self.pending_jump_seq.is_none()
                && self.pending_scroll_to_message.is_none()
                && (self.y_offsets.len() == snapshot.messages.len() + 1 || !self.stick_to_bottom)
            {
                let msg_count = snapshot
                    .messages
                    .len()
                    .min(self.y_offsets.len().saturating_sub(1));
                if msg_count == 0 {
                    return None;
                }
                let scroll_off = self.scroll.offset_dp(self.last_scale);
                let vis_top = (scroll_off - OVERSCAN_DP).max(0.0);
                let vis_bot = scroll_off + self.layout.feed_viewport_rect.h + OVERSCAN_DP;
                let first_idx = self
                    .y_offsets
                    .partition_point(|&y| y < vis_top)
                    .saturating_sub(1)
                    .min(msg_count.saturating_sub(1));
                let mut last_idx = first_idx;
                for idx in first_idx..msg_count {
                    if self.y_offsets.get(idx).copied().unwrap_or(f32::MAX) > vis_bot {
                        break;
                    }
                    last_idx = idx;
                }
                Some(first_idx..=last_idx)
            } else {
                None
            }
        });

        if let Some(range) = range_opt {
            let start = *range.start();
            let end = (*range.end()).min(snapshot.messages.len().saturating_sub(1));
            if start <= end && !snapshot.messages.is_empty() {
                for msg in &snapshot.messages[start..=end] {
                    if msg.chat_id != chat_id || msg.deleted_at.is_some() {
                        continue;
                    }
                    for att in &msg.attachments {
                        if att.kind == AttachmentKind::Image && att.mime_type.starts_with("image/")
                        {
                            candidates.push(att);
                        }
                    }
                }
            }
            if candidates.len() > MAX_VISIBLE_IMAGE_PREVIEW_WINDOW {
                let drop_n = candidates.len() - MAX_VISIBLE_IMAGE_PREVIEW_WINDOW;
                candidates.drain(..drop_n);
            }
        } else {
            candidates = snapshot
                .messages
                .iter()
                .rev()
                .filter(|m| m.chat_id == chat_id && m.deleted_at.is_none())
                .flat_map(|m| m.attachments.iter().rev())
                .filter(|a| a.kind == AttachmentKind::Image && a.mime_type.starts_with("image/"))
                .take(FALLBACK_RECENT_IMAGE_PREVIEW_LIMIT)
                .collect();
            candidates.reverse();
        }

        let current_set: HashSet<Uuid> = candidates.iter().map(|a| a.id).collect();
        for &att_id in &current_set {
            if !self.last_viewport_attachments.contains(&att_id) {
                self.attachment_load_attempts.remove(&att_id);
            }
        }
        // Clear pending static-promotion markers for items that scrolled out of view.
        self.requested_attachments.retain(|att_id, kind| {
            *kind != PendingPreviewReq::PromoteStatic || current_set.contains(att_id)
        });
        self.last_viewport_attachments = current_set;

        let is_survival = snapshot.effective_network_mode == EffectiveNetworkMode::Survival;

        for att in candidates {
            let att_id = att.id;
            if self.requested_attachments.contains_key(&att_id) {
                continue;
            }
            let st = snapshot.attachment_states.get(&att_id);
            if matches!(st, Some(AttachmentLoadState::Loading { .. })) {
                continue;
            }
            let attempts = self
                .attachment_load_attempts
                .get(&att_id)
                .copied()
                .unwrap_or(0);
            match snapshot.decoded_images.get(&att_id) {
                None => {
                    if is_survival {
                        continue;
                    }
                    if matches!(st, Some(AttachmentLoadState::Failed(_))) {
                        if self.acknowledged_failed_attachments.contains(&att_id) {
                            continue;
                        }
                        self.acknowledged_failed_attachments.insert(att_id);
                    }
                    if attempts >= MAX_MISSING_PREVIEW_ATTEMPTS_PER_VIEW {
                        continue;
                    }
                    self.attachment_load_attempts
                        .insert(att_id, attempts.saturating_add(1));
                    self.requested_attachments
                        .insert(att_id, PendingPreviewReq::Missing);
                    self.pending_commands
                        .push(CoreCommand::RequestImagePreview {
                            attachment_id: att_id,
                            user_initiated: false,
                        });
                }
                Some(decoded) => {
                    if att.mime_type.eq_ignore_ascii_case("image/gif")
                        && !decoded.is_animated()
                        && attempts < MAX_STATIC_GIF_PROMOTE_ATTEMPTS_PER_VIEW
                    {
                        self.attachment_load_attempts
                            .insert(att_id, attempts.saturating_add(1));
                        self.requested_attachments
                            .insert(att_id, PendingPreviewReq::PromoteStatic);
                        self.pending_commands
                            .push(CoreCommand::RequestImagePreview {
                                attachment_id: att_id,
                                user_initiated: false,
                            });
                    }
                }
            }
        }
    }

    fn oldest_message_seq(snapshot: &AppStateSnapshot, chat_id: Uuid) -> Option<i64> {
        snapshot
            .messages
            .iter()
            .filter(|m| m.chat_id == chat_id)
            .map(|m| m.seq)
            .min()
    }

    fn newest_message_seq(snapshot: &AppStateSnapshot, chat_id: Uuid) -> Option<i64> {
        snapshot
            .messages
            .iter()
            .filter(|m| m.chat_id == chat_id)
            .map(|m| m.seq)
            .max()
    }

    fn maybe_request_load_older(
        &mut self,
        snapshot: &AppStateSnapshot,
        chat_id: Uuid,
        actions: &mut Vec<UiAction>,
    ) {
        if !snapshot.has_older_messages {
            return;
        }
        let key = Self::oldest_message_seq(snapshot, chat_id).unwrap_or(i64::MAX);
        if self.last_load_older_seq == Some(key) {
            return;
        }
        self.last_load_older_seq = Some(key);
        actions.push(UiAction::Core(CoreCommand::LoadOlderMessages { chat_id }));
    }

    fn maybe_request_load_newer(
        &mut self,
        snapshot: &AppStateSnapshot,
        chat_id: Uuid,
        s: f32,
        actions: &mut Vec<UiAction>,
    ) {
        if !snapshot.has_newer_messages {
            return;
        }
        let max_scroll = self.scroll.max_scroll_dp();
        let scroll_off = self.scroll.offset_dp(s).max(self.scroll.target_dp());
        if (max_scroll - scroll_off) >= 240.0 {
            return;
        }
        let key = Self::newest_message_seq(snapshot, chat_id).unwrap_or(i64::MIN);
        if self.last_load_newer_seq == Some(key) {
            return;
        }
        self.last_load_newer_seq = Some(key);
        actions.push(UiAction::Core(CoreCommand::LoadNewerMessages { chat_id }));
    }

    fn request_jump_to_latest(&mut self, chat_id: Uuid, actions: &mut Vec<UiAction>) {
        if !self.jump_to_latest_in_flight {
            self.jump_to_latest_in_flight = true;
            actions.push(UiAction::Core(CoreCommand::JumpToLatest { chat_id }));
        }
    }

    fn scroll_to_latest_on_action(
        &mut self,
        chat_id: Uuid,
        snapshot: &AppStateSnapshot,
        s: f32,
        animate: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let should_clear_around = self.has_search_highlight()
            || (self.search_highlight_dismissed_seq.is_none() && snapshot.around_seq.is_some());
        self.pending_reply_jump = None;
        self.stick_to_bottom = true;
        self.pending_scroll_to_bottom = !animate || snapshot.has_newer_messages;
        self.clear_search_highlight();
        if snapshot.has_newer_messages {
            self.request_jump_to_latest(chat_id, actions);
        } else {
            if should_clear_around {
                actions.push(UiAction::Core(CoreCommand::ClearAroundSeq));
            }
            if animate {
                self.scroll.animate_to_dp(self.scroll.max_scroll_dp(), s);
            } else {
                self.scroll.jump_to(self.scroll.max_scroll_dp());
            }
        }
    }

    fn scroll_to_message_id(
        &mut self,
        snapshot: &AppStateSnapshot,
        target_id: Uuid,
        s: f32,
        animate: bool,
    ) {
        let Some(idx) = snapshot.messages.iter().position(|m| m.id == target_id) else {
            return;
        };
        let vp_h = self.layout.feed_viewport_rect.h;
        if vp_h > 0.0 && idx < self.y_offsets.len() && idx < self.msg_heights.len() {
            let msg_y = self.y_offsets.get(idx).copied().unwrap_or(16.0);
            let msg_h = self.msg_heights.get(idx).copied().unwrap_or(46.0);
            let max_scroll = self.scroll.max_scroll_dp();
            let target_y = (msg_y - (vp_h - msg_h) * 0.42).clamp(0.0, max_scroll);
            if animate {
                self.scroll.animate_to_dp(target_y, s);
            } else {
                self.scroll.jump_to(target_y);
            }
            self.stick_to_bottom = (max_scroll - target_y) <= 32.0 && !snapshot.has_newer_messages;
            self.pending_scroll_to_bottom = false;
            self.needs_extra_frame = false;
        } else {
            self.pending_scroll_to_message = Some((target_id, animate));
            self.stick_to_bottom = false;
            self.pending_scroll_to_bottom = false;
        }
    }

    /// Emits `DrawCmd::FreeTexture` for any queued reclaimed attachment textures.
    pub fn flush_pending_texture_frees(&mut self, list: &mut DrawList) {
        for tid in self.pending_free_textures.drain(..) {
            list.free_texture(tid);
        }
        self.picker.flush_pending_texture_frees(list);
    }

    fn alloc_tex_id(&mut self) -> TextureId {
        let id = TextureId(self.next_tex_id);
        self.next_tex_id = self.next_tex_id.saturating_add(1);
        id
    }

    /// Handles pointer, scroll, keyboard, and file-picked events for the feed.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        area_rect: Rect,
        viewport: Viewport,
    ) -> (Vec<UiAction>, ChatFeedOutcome) {
        let mut actions = Vec::new();
        let mut outcome = ChatFeedOutcome::None;
        let s = safe_scale(viewport.scale);

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp }
            | UiInputEvent::MouseButton { x_dp, y_dp, .. }
            | UiInputEvent::Scroll { x_dp, y_dp, .. }
                if x_dp.is_finite() && y_dp.is_finite() =>
            {
                self.pointer_pos = Some((*x_dp, *y_dp));
            }
            UiInputEvent::FocusChanged(false) => {
                self.pointer_pos = None;
            }
            _ => {}
        }

        if let UiInputEvent::FileDragHover { filename } = event {
            if snapshot.selected_chat_id.is_some() {
                self.file_drag_hover = Some(filename.clone());
            } else {
                self.file_drag_hover = None;
            }
            return (actions, outcome);
        }
        if matches!(event, UiInputEvent::FileDragCancel) {
            self.file_drag_hover = None;
            return (actions, outcome);
        }

        if let UiInputEvent::FilePicked {
            target_chat_id,
            mode,
            filename,
            mime_type,
            bytes,
        } = event
        {
            self.file_drag_hover = None;
            let Some(chat_id) = snapshot.selected_chat_id else {
                return (actions, outcome);
            };
            if *target_chat_id != Some(chat_id) {
                return (actions, outcome);
            }
            let pending_count = snapshot
                .pending_uploads
                .iter()
                .filter(|a| a.chat_id == chat_id)
                .count();
            let in_flight = self.in_flight_uploads_for(chat_id);
            if pending_count.saturating_add(in_flight) >= MAX_ATTACHMENTS_PER_MSG {
                self.local_error = Some(format!(
                    "Можно прикрепить не более {MAX_ATTACHMENTS_PER_MSG} файлов к одному сообщению"
                ));
                return (actions, outcome);
            }
            self.local_error = None;
            self.in_flight_uploads
                .insert(chat_id, in_flight.saturating_add(1));
            actions.push(UiAction::Core(CoreCommand::UploadAttachment {
                chat_id,
                filename: filename.clone(),
                mime_type: mime_type.clone(),
                bytes: bytes.clone(),
                mode: match mode {
                    FilePickMode::Image => AttachmentUploadMode::Image,
                    FilePickMode::File => AttachmentUploadMode::File,
                },
            }));
            self.scroll_to_latest_on_action(chat_id, snapshot, s, true, &mut actions);
            return (actions, outcome);
        }

        // Image viewer captures input while open.
        if let Some(att_id) = self.image_viewer_attachment {
            match event {
                UiInputEvent::KeyDown {
                    key: KeyCode::Escape,
                    ..
                } => {
                    self.image_viewer_attachment = None;
                    self.hovered_btn = None;
                    if snapshot.selected_chat_id.is_some() && snapshot.active_call.is_none() {
                        self.composer.set_focused(true);
                    }
                    return (actions, outcome);
                }
                UiInputEvent::MouseMove { x_dp, y_dp } => {
                    self.hovered_btn = hit_viewer_button(&self.layout, *x_dp, *y_dp);
                    return (actions, outcome);
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Pressed,
                    x_dp,
                    y_dp,
                    ..
                } => {
                    if let Some(save_r) = self.layout.viewer_save_rect
                        && rect_contains(save_r, *x_dp, *y_dp)
                    {
                        if let Some(att) = find_attachment(snapshot, att_id) {
                            actions.push(UiAction::SaveFile {
                                suggested_name: att.original_filename.clone(),
                                attachment_id: att.id,
                            });
                        }
                        return (actions, outcome);
                    }
                    let clicked_close = self
                        .layout
                        .viewer_close_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp));
                    let clicked_outside = self
                        .layout
                        .viewer_card_rect
                        .is_none_or(|r| !rect_contains(r, *x_dp, *y_dp));
                    if clicked_close || clicked_outside {
                        self.image_viewer_attachment = None;
                        self.hovered_btn = None;
                    }
                    return (actions, outcome);
                }
                _ => return (actions, outcome),
            }
        }

        // Unified GIF + Emoji picker popover captures input while open.
        if let Some(target) = self.emoji_picker {
            let picker_outcome = self.picker.handle_event(
                event,
                PickerEventCtx {
                    target,
                    snapshot,
                    reply_to: self.reply_to,
                    gif_btn_rect: self.layout.gif_btn_rect,
                    emoji_btn_rect: self.layout.emoji_btn_rect,
                    emoji_cells: &self.layout.emoji_cells,
                    scale: s,
                },
                ts,
                &mut actions,
            );
            match picker_outcome {
                PickerEventOutcome::Consumed => {}
                PickerEventOutcome::Close => {
                    self.emoji_picker = None;
                    self.picker.on_close();
                    if matches!(
                        event,
                        UiInputEvent::KeyDown {
                            key: KeyCode::Escape,
                            ..
                        }
                    ) && snapshot.selected_chat_id.is_some()
                        && snapshot.active_call.is_none()
                    {
                        self.composer.set_focused(true);
                    }
                }
                PickerEventOutcome::GifSent | PickerEventOutcome::StickerSent => {
                    self.reply_to = None;
                    self.emoji_picker = None;
                    self.picker.on_close();
                    if let Some(chat_id) = snapshot.selected_chat_id {
                        self.scroll_to_latest_on_action(chat_id, snapshot, s, true, &mut actions);
                    }
                }
                PickerEventOutcome::ToggleComposerTab(tab) => {
                    if self.picker.active_tab == tab {
                        self.emoji_picker = None;
                        self.picker.on_close();
                    } else {
                        let cmds = self.picker.prepare_open(tab, Some(snapshot));
                        actions.extend(cmds.into_iter().map(UiAction::Core));
                    }
                }
                PickerEventOutcome::EmojiPicked(emoji) => {
                    let mut next_settings = snapshot.settings.clone();
                    next_settings.recent_emojis =
                        update_recent_emojis(&snapshot.settings.recent_emojis, emoji);
                    match target {
                        EmojiPickerTarget::Composer => {
                            let mut val = self.composer.value().to_string();
                            val.push_str(emoji);
                            self.composer.set_value(val);
                            self.composer.set_focused(true);
                            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(
                                Box::new(next_settings),
                            )));
                        }
                        EmojiPickerTarget::Reaction {
                            chat_id,
                            message_id,
                        } => {
                            actions.push(UiAction::Core(CoreCommand::ToggleReaction {
                                chat_id,
                                message_id,
                                emoji: emoji.to_string(),
                            }));
                            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(
                                Box::new(next_settings),
                            )));
                        }
                    }
                    self.emoji_picker = None;
                    self.picker.on_close();
                }
            }
            return (actions, outcome);
        }

        // Attach menu popover.
        if self.attach_menu_open {
            match event {
                UiInputEvent::KeyDown {
                    key: KeyCode::Escape,
                    ..
                } => {
                    self.attach_menu_open = false;
                    self.hovered_btn = None;
                    if snapshot.selected_chat_id.is_some() && snapshot.active_call.is_none() {
                        self.composer.set_focused(true);
                    }
                    return (actions, outcome);
                }
                UiInputEvent::MouseMove { x_dp, y_dp } => {
                    self.hovered_btn = hit_attach_button(&self.layout, *x_dp, *y_dp);
                    return (actions, outcome);
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Pressed,
                    x_dp,
                    y_dp,
                    ..
                } => {
                    if let Some(r) = self.layout.attach_photo_rect
                        && rect_contains(r, *x_dp, *y_dp)
                    {
                        self.attach_menu_open = false;
                        self.hovered_btn = None;
                        actions.push(UiAction::PickFile {
                            mode: FilePickMode::Image,
                        });
                        return (actions, outcome);
                    }
                    if let Some(r) = self.layout.attach_file_rect
                        && rect_contains(r, *x_dp, *y_dp)
                    {
                        self.attach_menu_open = false;
                        self.hovered_btn = None;
                        actions.push(UiAction::PickFile {
                            mode: FilePickMode::File,
                        });
                        return (actions, outcome);
                    }
                    self.attach_menu_open = false;
                    self.hovered_btn = None;
                }
                _ => {}
            }
        }

        // Empty state buttons when no chat is selected.
        if snapshot.selected_chat_id.is_none() {
            match event {
                UiInputEvent::MouseMove { x_dp, y_dp } => {
                    self.hovered_btn = hit_empty_button(&self.layout, *x_dp, *y_dp);
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Pressed,
                    x_dp,
                    y_dp,
                    ..
                } => {
                    if self
                        .layout
                        .banner_close_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                    {
                        self.local_error = None;
                    } else if self
                        .layout
                        .empty_new_dm_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                    {
                        outcome = ChatFeedOutcome::OpenNewDm;
                    } else if self
                        .layout
                        .empty_new_group_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                    {
                        outcome = ChatFeedOutcome::OpenNewGroup;
                    }
                }
                _ => {}
            }
            return (actions, outcome);
        }

        let Some(chat_id) = snapshot.selected_chat_id else {
            return (actions, outcome);
        };
        let chat = snapshot.chats.iter().find(|c| c.id == chat_id);
        let my_role = chat.and_then(|c| c.my_role);

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if self.mention_popup.handle_mouse_move(*x_dp, *y_dp) {
                    return (actions, outcome);
                }
                let prev_offset = self.scroll.offset_dp(s);
                if self
                    .scroll
                    .handle_mouse_move(*x_dp, *y_dp, self.layout.feed_viewport_rect, s)
                {
                    self.hovered_message_id = None;
                    self.hovered_file_id = None;
                    self.hovered_btn = None;
                    self.pending_reply_jump = None;
                    self.pending_scroll_to_bottom = false;
                    self.needs_extra_frame = false;
                    self.stick_to_bottom =
                        self.scroll.is_near_bottom(32.0, s) && !snapshot.has_newer_messages;
                    let new_offset = self.scroll.offset_dp(s);
                    if prev_offset > 1.0 && new_offset <= 1.0 {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                    }
                    self.maybe_request_load_newer(snapshot, chat_id, s, &mut actions);
                    return (actions, outcome);
                }
                if self.text_selection.as_ref().is_some_and(|sel| sel.dragging) {
                    if let Some(hit) =
                        hit_test_blocks_clamped(&self.layout.text_blocks, *x_dp, *y_dp)
                        && let Some(sel) = &mut self.text_selection
                    {
                        sel.focus = hit;
                    }
                    return (actions, outcome);
                }
                let over_scroll_down = self
                    .layout
                    .scroll_down_btn_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp));
                if over_scroll_down {
                    self.hovered_message_id = None;
                    self.hovered_image_id = None;
                    self.hovered_gif_star_id = None;
                } else if rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
                    self.hovered_message_id = self
                        .layout
                        .message_rows
                        .iter()
                        .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                        .map(|(id, _)| *id);
                    self.hovered_image_id = self
                        .layout
                        .image_hits
                        .iter()
                        .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                        .map(|(id, _)| *id);
                    self.hovered_gif_star_id = self
                        .layout
                        .gif_star_hits
                        .iter()
                        .find(|h| rect_contains(h.rect, *x_dp, *y_dp))
                        .map(|h| h.attachment_id);
                    self.hovered_own_avatar = self
                        .layout
                        .own_avatar_hits
                        .iter()
                        .copied()
                        .find(|r| rect_contains(*r, *x_dp, *y_dp));
                } else {
                    self.hovered_image_id = None;
                    self.hovered_gif_star_id = None;
                    self.hovered_own_avatar = None;
                    if !self
                        .layout
                        .hover_actions
                        .iter()
                        .any(|h| rect_contains(h.rect, *x_dp, *y_dp))
                    {
                        self.hovered_message_id = None;
                    }
                }
                self.hovered_file_id = self
                    .layout
                    .file_hits
                    .iter()
                    .find(|(_, _, r)| rect_contains(*r, *x_dp, *y_dp))
                    .map(|(id, _, _)| *id);
                self.hovered_btn = hit_chat_button(&self.layout, *x_dp, *y_dp);
                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                if rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
                    self.scroll.scroll_by(*delta_y_dp, s);
                    self.pending_reply_jump = None;
                    self.pending_scroll_to_bottom = false;
                    self.needs_extra_frame = false;
                    if *delta_y_dp < 0.0 && self.scroll.max_scroll_dp() > 0.5 {
                        self.stick_to_bottom = false;
                    } else {
                        let near_bottom = self.scroll.is_near_bottom(32.0, s)
                            || (self.scroll.max_scroll_dp() - self.scroll.target_dp()) <= 32.0;
                        self.stick_to_bottom = near_bottom && !snapshot.has_newer_messages;
                    }
                    if *delta_y_dp < 0.0
                        && (self.scroll.offset_dp(s) <= 1.0 || self.scroll.target_dp() <= 1.0)
                    {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                    } else if *delta_y_dp > 0.0 {
                        self.maybe_request_load_newer(snapshot, chat_id, s, &mut actions);
                    }
                } else if rect_contains(self.layout.composer_input_rect, *x_dp, *y_dp) {
                    self.composer
                        .handle_event(event, self.layout.composer_input_rect, ts, s);
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                modifiers,
            } => {
                match self.mention_popup.handle_mouse_down(*x_dp, *y_dp) {
                    MentionMouseOutcome::Insert(trigger, cand) => {
                        let (new_val, new_cursor) =
                            apply_mention_insertion(self.composer.value(), &trigger, &cand);
                        self.composer.set_value(new_val);
                        self.composer.set_selection(new_cursor, new_cursor);
                        self.composer.set_focused(true);
                        self.text_selection = None;
                        actions.push(UiAction::Core(CoreCommand::SendTyping { chat_id }));
                        return (actions, outcome);
                    }
                    MentionMouseOutcome::Consumed => return (actions, outcome),
                    MentionMouseOutcome::Ignored => {}
                }
                if !rect_contains(self.layout.composer_input_rect, *x_dp, *y_dp) {
                    self.mention_popup.clear();
                }
                if !rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
                    self.text_selection = None;
                }
                let prev_offset = self.scroll.offset_dp(s);
                if self
                    .scroll
                    .handle_mouse_down(*x_dp, *y_dp, self.layout.feed_viewport_rect, s)
                {
                    self.pending_reply_jump = None;
                    self.pending_scroll_to_bottom = false;
                    self.needs_extra_frame = false;
                    self.stick_to_bottom =
                        self.scroll.is_near_bottom(32.0, s) && !snapshot.has_newer_messages;
                    let new_offset = self.scroll.offset_dp(s);
                    if prev_offset > 1.0 && new_offset <= 1.0 {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                    }
                    self.maybe_request_load_newer(snapshot, chat_id, s, &mut actions);
                    return (actions, outcome);
                }
                if self
                    .layout
                    .scroll_down_btn_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    self.scroll_to_latest_on_action(chat_id, snapshot, s, true, &mut actions);
                    return (actions, outcome);
                }
                if self
                    .layout
                    .header_voice_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    actions.push(UiAction::Core(CoreCommand::StartCall {
                        chat_id,
                        with_video: false,
                    }));
                    return (actions, outcome);
                }
                if self
                    .layout
                    .header_video_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    actions.push(UiAction::Core(CoreCommand::StartCall {
                        chat_id,
                        with_video: true,
                    }));
                    return (actions, outcome);
                }
                if self
                    .layout
                    .header_search_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    outcome = ChatFeedOutcome::OpenSearch;
                    return (actions, outcome);
                }
                if self
                    .layout
                    .header_members_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    outcome = ChatFeedOutcome::ToggleMembers;
                    return (actions, outcome);
                }

                // Hover toolbar actions (re-check RBAC before executing).
                for hit in &self.layout.hover_actions {
                    if rect_contains(hit.rect, *x_dp, *y_dp) {
                        if let Some(msg) = snapshot.messages.iter().find(|m| m.id == hit.message_id)
                        {
                            match hit.kind {
                                HoverActionKind::React => {
                                    if my_role.is_some() && msg.deleted_at.is_none() {
                                        self.open_emoji_picker(EmojiPickerTarget::Reaction {
                                            chat_id,
                                            message_id: msg.id,
                                        });
                                    }
                                }
                                HoverActionKind::Reply => {
                                    if my_role.is_some() && msg.deleted_at.is_none() {
                                        self.editing_message_id = None;
                                        self.reply_to = Some(msg.id);
                                        self.composer.set_focused(true);
                                    }
                                }
                                HoverActionKind::Edit => {
                                    if can_edit_message(snapshot.me.as_ref(), my_role, msg) {
                                        self.reply_to = None;
                                        self.editing_message_id = Some(msg.id);
                                        self.composer.set_value(&msg.body);
                                        self.composer.set_focused(true);
                                    }
                                }
                                HoverActionKind::Delete => {
                                    if can_delete_message(snapshot.me.as_ref(), my_role, msg) {
                                        actions.push(UiAction::Core(CoreCommand::DeleteMessage {
                                            chat_id,
                                            message_id: msg.id,
                                        }));
                                    }
                                }
                            }
                        }
                        return (actions, outcome);
                    }
                }

                if rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
                    // Own sender avatar opens Profile settings.
                    if self
                        .layout
                        .own_avatar_hits
                        .iter()
                        .any(|r| rect_contains(*r, *x_dp, *y_dp))
                    {
                        outcome = ChatFeedOutcome::OpenOwnProfile;
                        return (actions, outcome);
                    }

                    // Clickable reply quote headers jump to the referenced message.
                    for hit in &self.layout.reply_hits {
                        if rect_contains(hit.rect, *x_dp, *y_dp) {
                            let target_id = hit.target_message_id;
                            if snapshot.messages.iter().any(|m| m.id == target_id) {
                                self.pending_reply_jump = None;
                                self.scroll_to_message_id(snapshot, target_id, s, true);
                                self.jump_highlight = Some(JumpHighlight::new(target_id));
                            } else if snapshot.has_older_messages {
                                self.pending_reply_jump = Some(PendingReplyJump {
                                    chat_id,
                                    target_message_id: target_id,
                                    remaining_loads: 3,
                                    last_oldest_seq: Self::oldest_message_seq(snapshot, chat_id),
                                });
                                self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                            }
                            return (actions, outcome);
                        }
                    }

                    // Safe HTTP/HTTPS links.
                    for (r, url) in &self.layout.link_hits {
                        if rect_contains(*r, *x_dp, *y_dp) && is_safe_http_url(url) {
                            actions.push(UiAction::OpenUrl(url.clone()));
                            return (actions, outcome);
                        }
                    }

                    // Reaction pills.
                    for (msg_id, emoji, r) in &self.layout.reaction_hits {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            actions.push(UiAction::Core(CoreCommand::ToggleReaction {
                                chat_id,
                                message_id: *msg_id,
                                emoji: emoji.clone(),
                            }));
                            return (actions, outcome);
                        }
                    }

                    // GIF attachment ★ favorite buttons (must precede image lightbox hit).
                    for hit in &self.layout.gif_star_hits {
                        if rect_contains(hit.rect, *x_dp, *y_dp) {
                            let cmd = if let Some(att) =
                                find_attachment(snapshot, hit.attachment_id)
                            {
                                if let Some(matched) = find_matching_favorite_gif(snapshot, att) {
                                    CoreCommand::ToggleFavoriteGif {
                                        gif_key: matched.gif_key.clone(),
                                        title: matched.title.clone(),
                                        attachment_id: matched
                                            .attachment_id
                                            .or(Some(hit.attachment_id)),
                                        gif_url: matched.gif_url.clone(),
                                        preview_url: matched.preview_url.clone(),
                                        width: hit.width,
                                        height: hit.height,
                                    }
                                } else {
                                    let gif_key = att
                                        .source_gif_key
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|k| !k.is_empty())
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| format!("att:{}", att.id));
                                    CoreCommand::ToggleFavoriteGif {
                                        gif_key,
                                        title: hit.title.clone(),
                                        attachment_id: Some(hit.attachment_id),
                                        gif_url: String::new(),
                                        preview_url: String::new(),
                                        width: hit.width,
                                        height: hit.height,
                                    }
                                }
                            } else {
                                CoreCommand::ToggleFavoriteGif {
                                    gif_key: format!("att:{}", hit.attachment_id),
                                    title: hit.title.clone(),
                                    attachment_id: Some(hit.attachment_id),
                                    gif_url: String::new(),
                                    preview_url: String::new(),
                                    width: hit.width,
                                    height: hit.height,
                                }
                            };
                            actions.push(UiAction::Core(cmd));
                            return (actions, outcome);
                        }
                    }

                    // Image previews.
                    for (att_id, r) in &self.layout.image_hits {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            let is_decoded = snapshot.decoded_images.contains_key(att_id);
                            let is_preview_only =
                                snapshot.decoded_image_is_preview.contains(att_id);
                            let is_loading = matches!(
                                snapshot.attachment_states.get(att_id),
                                Some(AttachmentLoadState::Loading { .. })
                            );
                            let is_survival =
                                snapshot.effective_network_mode == EffectiveNetworkMode::Survival;
                            if is_survival && !is_decoded && is_loading {
                                self.requested_attachments.remove(att_id);
                                self.seen_loading_attachments.remove(att_id);
                                actions.push(UiAction::Core(CoreCommand::CancelImagePreview {
                                    attachment_id: *att_id,
                                }));
                            } else if is_survival && !is_decoded {
                                actions.push(UiAction::Core(CoreCommand::RequestImagePreview {
                                    attachment_id: *att_id,
                                    user_initiated: true,
                                }));
                            } else {
                                self.image_viewer_attachment = Some(*att_id);
                                if !is_decoded {
                                    actions.push(UiAction::Core(
                                        CoreCommand::RequestImagePreview {
                                            attachment_id: *att_id,
                                            user_initiated: true,
                                        },
                                    ));
                                    actions.push(UiAction::Core(
                                        CoreCommand::RequestImageOriginal {
                                            attachment_id: *att_id,
                                        },
                                    ));
                                } else if is_preview_only {
                                    actions.push(UiAction::Core(
                                        CoreCommand::RequestImageOriginal {
                                            attachment_id: *att_id,
                                        },
                                    ));
                                }
                            }
                            return (actions, outcome);
                        }
                    }

                    // File cards.
                    for (att_id, filename, r) in &self.layout.file_hits {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            actions.push(UiAction::SaveFile {
                                suggested_name: filename.clone(),
                                attachment_id: *att_id,
                            });
                            return (actions, outcome);
                        }
                    }

                    // Outbox retry buttons.
                    for (client_msg_id, r) in &self.layout.outbox_retry_hits {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            actions.push(UiAction::Core(CoreCommand::RetryOutbox {
                                client_msg_id: *client_msg_id,
                            }));
                            return (actions, outcome);
                        }
                    }
                }

                // Banner close (local error / status banner / reply / edit).
                if self
                    .layout
                    .banner_close_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    if self.local_error.is_some() {
                        self.local_error = None;
                    } else if self.active_status_banner(snapshot).is_some() {
                        self.dismissed_status_banner_seq = Some(snapshot.status_banner_seq);
                    } else {
                        if self.editing_message_id.take().is_some() {
                            self.composer.set_value("");
                            self.mention_popup.clear();
                        }
                        self.reply_to = None;
                    }
                    return (actions, outcome);
                }

                // Composer buttons.
                if rect_contains(self.layout.attach_btn_rect, *x_dp, *y_dp) {
                    self.mention_popup.clear();
                    self.attach_menu_open = !self.attach_menu_open;
                    return (actions, outcome);
                }
                if rect_contains(self.layout.gif_btn_rect, *x_dp, *y_dp) {
                    self.mention_popup.clear();
                    let cmds = self.open_gif_picker(snapshot);
                    actions.extend(cmds.into_iter().map(UiAction::Core));
                    return (actions, outcome);
                }
                if rect_contains(self.layout.emoji_btn_rect, *x_dp, *y_dp) {
                    self.mention_popup.clear();
                    self.open_emoji_picker(EmojiPickerTarget::Composer);
                    return (actions, outcome);
                }

                if rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
                    if let Some(hit) = hit_test_blocks(&self.layout.text_blocks, *x_dp, *y_dp) {
                        self.composer.set_focused(false);
                        if modifiers.shift
                            && let Some(sel) = &mut self.text_selection
                        {
                            sel.focus = hit;
                            sel.dragging = true;
                        } else {
                            self.text_selection = Some(ChatTextSelection {
                                anchor: hit,
                                focus: hit,
                                dragging: true,
                            });
                        }
                        return (actions, outcome);
                    }
                    self.text_selection = None;
                } else {
                    self.text_selection = None;
                }

                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
                self.sync_mention_popup(snapshot, chat_id);
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                ..
            } => {
                self.scroll.handle_mouse_up();
                if let Some(sel) = &mut self.text_selection
                    && sel.dragging
                {
                    sel.dragging = false;
                    if sel.is_empty() {
                        self.text_selection = None;
                    }
                }
                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
            }
            UiInputEvent::FocusChanged(false) => {
                self.scroll.handle_mouse_up();
                if let Some(sel) = &mut self.text_selection {
                    sel.dragging = false;
                }
                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
                self.mention_popup.clear();
            }
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } if self.text_selection.is_some() => {
                self.text_selection = None;
                if snapshot.active_call.is_none() {
                    self.composer.set_focused(true);
                }
            }
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } if !self.composer.is_focused() => {
                if snapshot.active_call.is_none() {
                    self.composer.set_focused(true);
                }
            }
            UiInputEvent::KeyDown {
                key: KeyCode::C,
                modifiers,
                ..
            } if modifiers.primary()
                && (!self.composer.is_focused() || self.composer.selection_range().is_none()) =>
            {
                if let Some(sel) = &self.text_selection
                    && let Some(text) = sel.extract_text(&self.layout.text_blocks)
                {
                    actions.push(UiAction::CopyToClipboard(text));
                } else if self.composer.is_focused() {
                    let _ =
                        self.composer
                            .handle_event(event, self.layout.composer_input_rect, ts, s);
                }
            }
            _ => {
                if self.composer.is_focused() {
                    if let UiInputEvent::KeyDown { key, modifiers, .. } = event
                        && !modifiers.primary()
                        && !modifiers.alt
                    {
                        match self.mention_popup.handle_key_down(*key) {
                            MentionKeyOutcome::Insert(trigger, cand) => {
                                let (new_val, new_cursor) =
                                    apply_mention_insertion(self.composer.value(), &trigger, &cand);
                                self.composer.set_value(new_val);
                                self.composer.set_selection(new_cursor, new_cursor);
                                actions.push(UiAction::Core(CoreCommand::SendTyping { chat_id }));
                                return (actions, outcome);
                            }
                            MentionKeyOutcome::Consumed => return (actions, outcome),
                            MentionKeyOutcome::Ignored => {}
                        }
                    }
                    match self
                        .composer
                        .handle_event(event, self.layout.composer_input_rect, ts, s)
                    {
                        TextInputOutcome::Changed => {
                            if !self.composer.value().trim().is_empty() {
                                actions.push(UiAction::Core(CoreCommand::SendTyping { chat_id }));
                            }
                            if snapshot.settings.autoscroll_on_typing
                                && self.editing_message_id.is_none()
                                && !self.composer.value().is_empty()
                                && (snapshot.has_newer_messages
                                    || !self.scroll.is_near_bottom(32.0, s))
                            {
                                self.pending_reply_jump = None;
                                self.stick_to_bottom = true;
                                if snapshot.has_newer_messages {
                                    self.pending_scroll_to_bottom = true;
                                    self.request_jump_to_latest(chat_id, &mut actions);
                                } else {
                                    self.scroll.animate_to_dp(self.scroll.max_scroll_dp(), s);
                                }
                            }
                            self.sync_mention_popup(snapshot, chat_id);
                        }
                        TextInputOutcome::Consumed => {
                            self.sync_mention_popup(snapshot, chat_id);
                        }
                        TextInputOutcome::Submitted => {
                            self.submit_composer(chat_id, snapshot, s, &mut actions);
                        }
                        TextInputOutcome::CopyToClipboard(t) => {
                            actions.push(UiAction::CopyToClipboard(t));
                        }
                        TextInputOutcome::RequestPaste => {
                            actions.push(UiAction::RequestPaste {
                                allow_attachments: self.editing_message_id.is_none(),
                            });
                        }
                        TextInputOutcome::Ignored => {}
                    }
                }
            }
        }

        let _ = area_rect;
        (actions, outcome)
    }

    fn sync_mention_popup(&mut self, snapshot: &AppStateSnapshot, chat_id: Uuid) {
        if !self.composer.is_focused() {
            self.mention_popup.clear();
            return;
        }
        let members = snapshot
            .chat_members
            .get(&chat_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let me_id = snapshot.me.as_ref().map(|u| u.id);
        self.mention_popup.sync_with_composer(
            self.composer.value(),
            self.composer.cursor(),
            members,
            me_id,
        );
    }

    fn submit_composer(
        &mut self,
        chat_id: Uuid,
        snapshot: &AppStateSnapshot,
        s: f32,
        actions: &mut Vec<UiAction>,
    ) {
        self.mention_popup.clear();
        let body = self.composer.value().trim().to_string();
        if let Some(edit_id) = self.editing_message_id {
            if !body.is_empty() {
                actions.push(UiAction::Core(CoreCommand::EditMessage {
                    chat_id,
                    message_id: edit_id,
                    body,
                }));
                self.editing_message_id = None;
                self.composer.set_value("");
            }
            return;
        }
        let att_ids: Vec<Uuid> = snapshot
            .pending_uploads
            .iter()
            .filter(|a| a.chat_id == chat_id)
            .take(MAX_ATTACHMENTS_PER_MSG)
            .map(|a| a.id)
            .collect();
        if body.is_empty() && att_ids.is_empty() {
            return;
        }
        self.in_flight_uploads.remove(&chat_id);
        actions.push(UiAction::Core(CoreCommand::SendMessage {
            chat_id,
            body,
            reply_to_id: self.reply_to,
            attachment_ids: att_ids,
        }));
        self.reply_to = None;
        self.composer.set_value("");
        self.scroll_to_latest_on_action(chat_id, snapshot, s, true, actions);
    }

    fn measure_composer_body_height(&self, ts: &mut TextSystem, area_w: f32, s: f32) -> f32 {
        let val = self.composer.value();
        let preedit = self.composer.preedit_text();
        if val.is_empty() && preedit.is_none() {
            return COMPOSER_MIN_H;
        }
        let input_w =
            (area_w - COMPOSER_PAD_X * 2.0 - COMPOSER_BTN_SIZE * 3.0 - COMPOSER_GAP * 3.0)
                .max(80.0);
        let wrap_w = (input_w - COMPOSER_TEXT_PAD_X * 2.0).max(16.0);
        let mut text = String::from(val);
        if let Some(pe) = preedit {
            text.push_str(pe);
        }
        let trailing_newline = text.ends_with('\n');
        if trailing_newline {
            text.push(' ');
        }
        let mut para = Paragraph::new(Wrap::Words);
        para.push(&text, TextStyle::sans(COMPOSER_FONT_SIZE, palette::TEXT));
        para.layout(ts, wrap_w, s);
        if para.lines().len() <= 1 && !trailing_newline {
            return COMPOSER_MIN_H;
        }
        let input_h = (para.height_dp() + COMPOSER_TEXT_PAD_Y * 2.0)
            .ceil()
            .clamp(COMPOSER_BTN_SIZE, COMPOSER_MAX_H - COMPOSER_PAD_Y * 2.0);
        (input_h + COMPOSER_PAD_Y * 2.0).clamp(COMPOSER_MIN_H, COMPOSER_MAX_H)
    }

    /// Renders the center column (header, virtualized feed, composer) and resets
    /// per-frame hit-boxes. Call [`Self::render_overlays`] after sibling panels.
    pub fn render(
        &mut self,
        render_ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        area_rect: Rect,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        self.last_scale = s;
        let area = snap_rect(area_rect, s);
        self.prev_text_blocks = std::mem::take(&mut self.layout.text_blocks);
        self.layout = ChatFeedLayout {
            area_rect: area,
            ..ChatFeedLayout::default()
        };
        self.last_rendered_messages = 0;
        self.visible_animated_gifs.clear();
        self.prune_evicted_decoded_textures(snapshot);
        self.flush_pending_texture_frees(render_ctx.list);

        render_ctx.list.rect(area, palette::BG);

        let Some(chat_id) = snapshot.selected_chat_id else {
            self.prev_text_blocks.clear();
            render_no_chat_selected(
                &mut self.layout,
                self.hovered_btn,
                render_ctx.list,
                render_ctx.ts,
                render_ctx.icons,
                area,
                self.local_error.as_deref(),
            );
            return;
        };
        let chat = snapshot.chats.iter().find(|c| c.id == chat_id);

        render_chat_header(
            &mut self.layout,
            self.hovered_btn,
            OverlayDrawCtx {
                list: render_ctx.list,
                ts: render_ctx.ts,
                icons: render_ctx.icons,
                avatars: render_ctx.avatars,
            },
            snapshot,
            chat,
            area,
        );

        let in_flight_uploads = self.in_flight_uploads_for(chat_id);
        let status_banner = self.active_status_banner(snapshot);
        let has_banner = self.local_error.is_some()
            || status_banner.is_some()
            || self.reply_to.is_some()
            || self.editing_message_id.is_some()
            || in_flight_uploads > 0
            || snapshot
                .pending_uploads
                .iter()
                .any(|a| a.chat_id == chat_id);
        let banner_h = if has_banner { 32.0 } else { 0.0 };
        let composer_body_h = self.measure_composer_body_height(render_ctx.ts, area.w, s);
        let composer_area_h = composer_body_h + banner_h;
        let composer_top_y = snap_dp(area.bottom() - composer_area_h, s);
        let typing_users = snapshot
            .typing_users
            .get(&chat_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let typing_h = if typing_users.is_empty() {
            0.0
        } else {
            TYPING_BAR_H
        };
        let typing_top_y = snap_dp(composer_top_y - typing_h, s);
        let feed_rect = snap_rect(
            Rect::new(
                area.x,
                area.y + HEADER_H,
                area.w,
                (typing_top_y - (area.y + HEADER_H)).max(40.0),
            ),
            s,
        );
        self.layout.feed_viewport_rect = feed_rect;

        self.render_messages(render_ctx, snapshot, chat, feed_rect);
        self.prev_text_blocks.clear();

        if typing_h > 0.0 {
            let typing_rect = snap_rect(Rect::new(area.x, feed_rect.bottom(), area.w, typing_h), s);
            render_typing_bar(render_ctx.list, render_ctx.ts, typing_users, typing_rect);
        }

        let composer_rect = snap_rect(
            Rect::new(
                area.x,
                composer_top_y,
                area.w,
                (area.bottom() - composer_top_y).max(COMPOSER_MIN_H),
            ),
            s,
        );
        self.layout.composer_rect = composer_rect;
        render_composer_bar(
            ComposerRenderState {
                layout: &mut self.layout,
                composer: &mut self.composer,
                local_error: self.local_error.as_deref(),
                status_banner,
                reply_to: self.reply_to,
                editing_message_id: self.editing_message_id,
                attach_menu_open: self.attach_menu_open,
                gif_picker_open: self.emoji_picker == Some(EmojiPickerTarget::Composer)
                    && self.picker.active_tab == PickerTab::Gifs,
                emoji_picker_open: self.emoji_picker == Some(EmojiPickerTarget::Composer)
                    && self.picker.active_tab == PickerTab::Emojis,
                hovered_btn: self.hovered_btn,
                in_flight_uploads,
            },
            render_ctx.list,
            render_ctx.ts,
            render_ctx.icons,
            snapshot,
            chat_id,
            composer_rect,
        );
    }

    /// Renders popovers (attach menu, emoji picker, full-screen image viewer)
    /// above all panels.
    pub fn render_overlays(
        &mut self,
        render_ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        if self.mention_popup.is_open()
            && let Some(chat_id) = snapshot.selected_chat_id
        {
            let mut anchor = self.layout.composer_input_rect;
            if snapshot
                .typing_users
                .get(&chat_id)
                .is_some_and(|u| !u.is_empty())
            {
                anchor.y -= TYPING_BAR_H;
            }
            self.mention_popup.render(
                render_ctx.list,
                render_ctx.ts,
                render_ctx.avatars,
                snapshot,
                anchor,
            );
        }
        if self.attach_menu_open {
            render_attach_menu(
                &mut self.layout,
                self.hovered_btn,
                render_ctx.list,
                render_ctx.ts,
                render_ctx.icons,
            );
        }
        if let Some(target) = self.emoji_picker {
            let anchor = self.layout.emoji_btn_rect;
            self.picker.render(
                render_ctx.list,
                render_ctx.ts,
                PickerRenderCtx {
                    snapshot,
                    target,
                    anchor,
                    viewport,
                },
                &mut self.layout.emoji_picker_rect,
                &mut self.layout.emoji_cells,
            );
        }
        if let Some(att_id) = self.image_viewer_attachment {
            let att = find_attachment(snapshot, att_id);
            let name = att
                .map(|a| a.original_filename.as_str())
                .unwrap_or("Изображение");
            let img = if let Some(dec) = snapshot.decoded_images.get(&att_id) {
                if dec.is_animated() {
                    self.visible_animated_gifs.insert(att_id);
                }
                let tex_id = self.ensure_decoded_texture(render_ctx.list, att_id, dec);
                Some(ViewerImage {
                    tex_id,
                    src_w: dec.w,
                    src_h: dec.h,
                    allow_upscale: false,
                })
            } else if let Some(a) = att {
                self.ensure_thumbhash_texture_with_dims(render_ctx.list, a)
                    .map(|(tex_id, tw, th)| {
                        if let (Some(aw), Some(ah)) = (a.width, a.height)
                            && aw > 0
                            && ah > 0
                        {
                            ViewerImage {
                                tex_id,
                                src_w: aw,
                                src_h: ah,
                                allow_upscale: false,
                            }
                        } else {
                            ViewerImage {
                                tex_id,
                                src_w: tw,
                                src_h: th,
                                allow_upscale: true,
                            }
                        }
                    })
            } else {
                None
            };
            render_image_viewer_shell(
                &mut self.layout,
                self.hovered_btn,
                OverlayDrawCtx {
                    list: render_ctx.list,
                    ts: render_ctx.ts,
                    icons: render_ctx.icons,
                    avatars: render_ctx.avatars,
                },
                name,
                img,
                viewport,
            );
        }
        if let Some(filename) = self.file_drag_hover.as_ref()
            && snapshot.selected_chat_id.is_some()
        {
            let area = if self.layout.area_rect.w > 0.0 && self.layout.area_rect.h > 0.0 {
                self.layout.area_rect
            } else {
                Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp())
            };
            render_file_drag_overlay(
                render_ctx.list,
                render_ctx.ts,
                render_ctx.icons,
                area,
                filename.as_deref(),
                safe_scale(viewport.scale),
            );
        }
    }

    fn render_messages(
        &mut self,
        render_ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        chat: Option<&ChatSummaryView>,
        vp: Rect,
    ) {
        let s = safe_scale(render_ctx.list.scale());
        let outbox_items: Vec<&OutboxItemView> = snapshot
            .selected_chat_id
            .map(|cid| {
                snapshot
                    .outbox
                    .iter()
                    .filter(|o| o.chat_id == cid)
                    .collect()
            })
            .unwrap_or_default();
        if snapshot.messages.is_empty() && outbox_items.is_empty() {
            let mut ep = Paragraph::new(Wrap::Words);
            ep.push(
                "В этом чате пока нет сообщений. Напишите первое сообщение ниже.",
                TextStyle::sans(13.5, palette::TEXT_MUTED),
            );
            ep.layout(render_ctx.ts, (vp.w - 64.0).max(80.0), s);
            let ex = round_px(vp.x + (vp.w - ep.max_line_width_px() / s) * 0.5, s) / s;
            let ey = round_px(vp.y + (vp.h - ep.height_px() as f32 / s) * 0.5, s) / s;
            render_ctx.ts.draw_paragraph(render_ctx.list, &ep, ex, ey);
            return;
        }

        let width_bucket = (vp.w / 16.0).round().max(1.0) as u32;
        self.y_offsets.clear();
        self.y_offsets.reserve(snapshot.messages.len() + 1);
        self.msg_heights.clear();
        self.msg_heights.reserve(snapshot.messages.len());
        let mut previews: Vec<Option<(&str, &LinkPreviewDto)>> =
            if snapshot.link_previews.is_empty() {
                Vec::new()
            } else {
                Vec::with_capacity(snapshot.messages.len())
            };
        let mut total_h = 16.0f32;
        for (idx, msg) in snapshot.messages.iter().enumerate() {
            let prev = idx.checked_sub(1).and_then(|i| snapshot.messages.get(i));
            let grouped = is_message_grouped(prev, msg);
            if idx > 0 {
                total_h += if grouped {
                    MESSAGE_GAP_GROUPED_DP
                } else {
                    MESSAGE_GAP_NEW_GROUP_DP
                };
            }
            self.y_offsets.push(total_h);
            let preview = if snapshot.link_previews.is_empty() {
                None
            } else {
                let p = message_link_preview(snapshot, msg);
                previews.push(p);
                p
            };
            let sig = message_height_sig(msg, preview.is_some());
            let h = self
                .cached_heights
                .get(&(msg.id, width_bucket, grouped, sig))
                .copied()
                .unwrap_or_else(|| {
                    estimate_message_height_with_preview(
                        msg,
                        grouped,
                        preview.map(|(_, p)| p),
                        vp.w,
                        s,
                    )
                });
            self.msg_heights.push(h);
            total_h += h;
        }
        self.y_offsets.push(total_h);
        let mut outbox_offsets: Vec<f32> = Vec::with_capacity(outbox_items.len());
        let mut outbox_est_heights: Vec<f32> = Vec::with_capacity(outbox_items.len());
        for (i, item) in outbox_items.iter().enumerate() {
            if !snapshot.messages.is_empty() || i > 0 {
                total_h += MESSAGE_GAP_NEW_GROUP_DP;
            }
            outbox_offsets.push(total_h);
            let est_h = estimate_outbox_item_height(item, vp.w, s);
            outbox_est_heights.push(est_h);
            total_h += est_h;
        }
        total_h += 20.0;

        let prev_max_scroll = self.scroll.max_scroll_dp();
        let prev_target_dp = self.scroll.target_dp();
        self.scroll.set_bounds(vp.h, total_h, s);

        // Compensate scroll offset when older messages were prepended above the previous anchor.
        let mut prepended_prefix_len = 0usize;
        if let Some(anchor_id) = self.pending_prepend_anchor.take()
            && !self.stick_to_bottom
            && self.pending_jump_seq.is_none()
            && self.pending_scroll_to_message.is_none()
            && let Some(k) = snapshot.messages.iter().position(|m| m.id == anchor_id)
            && k > 0
        {
            let prepended_h = (self.y_offsets.get(k).copied().unwrap_or(16.0) - 16.0).max(0.0);
            if prepended_h > 0.01 {
                self.scroll.shift_offset_dp(prepended_h, s);
                prepended_prefix_len = k;
            }
        }

        // Scroll to a requested search jump sequence (centering into the 42% band).
        if let Some((jump_chat_id, target_seq)) = self.pending_jump_seq {
            if snapshot.selected_chat_id != Some(jump_chat_id) {
                self.pending_jump_seq = None;
                self.pending_jump_window_replaced = false;
            } else if !snapshot.messages.is_empty() {
                let exact_idx = snapshot.messages.iter().position(|m| m.seq == target_seq);
                let target_idx = exact_idx.or_else(|| {
                    if snapshot.around_seq == Some(target_seq) {
                        snapshot
                            .messages
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, m)| m.seq.abs_diff(target_seq))
                            .map(|(i, _)| i)
                    } else {
                        None
                    }
                });
                if let Some(idx) = target_idx {
                    let msg_y = self.y_offsets.get(idx).copied().unwrap_or(16.0);
                    let msg_h = self.msg_heights.get(idx).copied().unwrap_or(46.0);
                    let max_scroll = self.scroll.max_scroll_dp();
                    let target_y = (msg_y - (vp.h - msg_h) * 0.42).clamp(0.0, max_scroll);
                    if self.pending_jump_window_replaced {
                        self.scroll.jump_to(target_y);
                    } else {
                        self.scroll.animate_to_dp(target_y, s);
                    }
                    self.stick_to_bottom = false;
                    self.pending_scroll_to_bottom = false;
                    self.pending_jump_seq = None;
                    self.pending_jump_window_replaced = false;
                }
            }
        }

        // Scroll to a reply target once it is present in the window.
        let mut scrolled_to_message = false;
        if let Some((target_id, animate)) = self.pending_scroll_to_message.take()
            && let Some(idx) = snapshot.messages.iter().position(|m| m.id == target_id)
        {
            let msg_y = self.y_offsets.get(idx).copied().unwrap_or(16.0);
            let msg_h = self.msg_heights.get(idx).copied().unwrap_or(46.0);
            let max_scroll = self.scroll.max_scroll_dp();
            let target_y = (msg_y - (vp.h - msg_h) * 0.42).clamp(0.0, max_scroll);
            if animate {
                self.scroll.animate_to_dp(target_y, s);
            } else {
                self.scroll.jump_to(target_y);
            }
            self.stick_to_bottom = (max_scroll - target_y) <= 32.0 && !snapshot.has_newer_messages;
            self.pending_scroll_to_bottom = false;
            scrolled_to_message = true;
        }

        if !scrolled_to_message && self.stick_to_bottom && !snapshot.has_newer_messages {
            let max_scroll = self.scroll.max_scroll_dp();
            if self.pending_scroll_to_bottom {
                self.scroll.jump_to(max_scroll);
                self.pending_scroll_to_bottom = false;
            } else if self.scroll.is_animating() {
                if self.scroll.target_dp() < max_scroll - 0.5 {
                    self.scroll.animate_to_dp(max_scroll, s);
                }
            } else if (prev_max_scroll - prev_target_dp) > 32.0 {
                // External scroll jump moved away from the previous bottom without a
                // pending scroll-to-bottom request; disengage instead of snapping back.
                self.stick_to_bottom = false;
            } else if (max_scroll - prev_max_scroll).abs() > 0.5 {
                self.scroll.jump_to(max_scroll);
            }
        }

        let scroll_off = self.scroll.offset_dp(s);
        let vis_top = (scroll_off - OVERSCAN_DP).max(0.0);
        let vis_bot = scroll_off + vp.h + OVERSCAN_DP;

        // Binary search first potentially visible message.
        let first_idx = self
            .y_offsets
            .partition_point(|&y| y < vis_top)
            .saturating_sub(1);

        render_ctx.list.push_clip(vp);
        let my_role = chat.and_then(|c| c.my_role);

        let mut cursor_y_content = self.y_offsets.get(first_idx).copied().unwrap_or(16.0);
        let mut height_delta = 0.0f32;
        let mut above_viewport_delta = 0.0f32;
        let mut last_rendered_idx: Option<usize> = None;
        for (idx, msg) in snapshot.messages.iter().enumerate().skip(first_idx) {
            let prev = idx.checked_sub(1).and_then(|i| snapshot.messages.get(i));
            let grouped = is_message_grouped(prev, msg);
            if idx > first_idx {
                cursor_y_content += if grouped {
                    MESSAGE_GAP_GROUPED_DP
                } else {
                    MESSAGE_GAP_NEW_GROUP_DP
                };
            }
            if cursor_y_content > vis_bot {
                break;
            }
            let preview = previews.get(idx).copied().flatten();
            let draw_y = snap_dp(vp.y + cursor_y_content - scroll_off, s);
            let measured_h = self.render_single_message(
                render_ctx,
                snapshot,
                msg,
                MessageRenderCtx {
                    my_role,
                    origin: Rect::new(vp.x + 16.0, draw_y, (vp.w - 32.0).max(120.0), 0.0),
                    is_grouped: grouped,
                    link_preview: preview,
                },
            );
            let sig = message_height_sig(msg, preview.is_some());
            let prev_h = self
                .cached_heights
                .insert((msg.id, width_bucket, grouped, sig), measured_h)
                .unwrap_or_else(|| {
                    estimate_message_height_with_preview(
                        msg,
                        grouped,
                        preview.map(|(_, p)| p),
                        vp.w,
                        s,
                    )
                });
            let msg_delta = measured_h - prev_h;
            height_delta += msg_delta;
            if idx < prepended_prefix_len
                && self.y_offsets.get(idx).copied().unwrap_or(cursor_y_content) < scroll_off
            {
                above_viewport_delta += msg_delta;
            }
            cursor_y_content += measured_h;
            self.last_rendered_messages += 1;
            last_rendered_idx = Some(idx);
        }
        if let (Some(chat_id), Some(last_idx)) = (snapshot.selected_chat_id, last_rendered_idx) {
            self.enqueue_visible_image_previews(snapshot, chat_id, Some(first_idx..=last_idx));
        }
        let mut outbox_height_delta = 0.0f32;
        for (idx, item) in outbox_items.iter().enumerate() {
            let item_y = outbox_offsets[idx] + height_delta + outbox_height_delta;
            let est_h = outbox_est_heights[idx];
            if item_y > vis_bot {
                break;
            }
            if item_y + est_h < vis_top {
                continue;
            }
            let draw_y = snap_dp(vp.y + item_y - scroll_off, s);
            let measured_h = self.render_outbox_item(
                render_ctx,
                snapshot,
                item,
                Rect::new(vp.x + 16.0, draw_y, (vp.w - 32.0).max(120.0), 0.0),
            );
            outbox_height_delta += measured_h - est_h;
        }
        height_delta += outbox_height_delta;
        let compensate_above = !self.stick_to_bottom
            && !self.scroll.is_animating()
            && above_viewport_delta.abs() > 0.01;
        if height_delta.abs() > 0.01 || compensate_above {
            if compensate_above && above_viewport_delta < 0.0 {
                self.scroll.shift_offset_dp(above_viewport_delta, s);
            }
            if height_delta.abs() > 0.01 {
                self.scroll
                    .set_bounds(vp.h, (total_h + height_delta).max(0.0), s);
            }
            if compensate_above && above_viewport_delta > 0.0 {
                self.scroll.shift_offset_dp(above_viewport_delta, s);
            }
            if compensate_above {
                self.needs_extra_frame = true;
            }
            if self.stick_to_bottom && !snapshot.has_newer_messages && height_delta > 0.01 {
                let new_max = self.scroll.max_scroll_dp();
                if !self.scroll.is_animating() && (new_max - scroll_off).abs() > 0.5 {
                    self.scroll.jump_to(new_max);
                    self.needs_extra_frame = true;
                } else if self.scroll.is_animating() && self.scroll.target_dp() < new_max - 0.5 {
                    self.scroll.animate_to_dp(new_max, s);
                }
            }
        }

        self.scroll.draw_scrollbar(render_ctx.list, vp, s);

        let show_scroll_down = (!snapshot.messages.is_empty() || !outbox_items.is_empty())
            && (snapshot.has_newer_messages
                || (self.scroll.max_scroll_dp() - self.scroll.offset_dp(s)) > 64.0);
        if show_scroll_down {
            let btn_w = 92.0;
            let btn_h = 32.0;
            let bx = (vp.right() - 18.0 - btn_w).max(vp.x + 8.0);
            let by = (vp.bottom() - 14.0 - btn_h).max(vp.y + 8.0);
            let btn_r = snap_rect(Rect::new(bx, by, btn_w, btn_h), s);
            self.layout.scroll_down_btn_rect = Some(btn_r);
            let hovered = self
                .pointer_pos
                .is_some_and(|(x, y)| rect_contains(btn_r, x, y));
            let (fill, border) = if hovered {
                (Color::hex(0x3B3E4D), palette::ACCENT_FOCUS)
            } else {
                (palette::SURFACE, palette::BORDER)
            };
            draw_card_with_fill(render_ctx.list, btn_r, 16.0, fill, border, s);
            let mut bp = Paragraph::new(Wrap::Words);
            bp.push("Вниз", TextStyle::sans_bold(12.5, palette::TEXT));
            bp.layout(render_ctx.ts, btn_r.w - 24.0, s);
            let tw = bp.max_line_width_px() / s;
            let th = bp.height_px() as f32 / s;
            let icon_sz = 14.0;
            let gap = 4.0;
            let content_w = tw + gap + icon_sz;
            let start_x = round_px(btn_r.x + (btn_r.w - content_w) * 0.5, s) / s;
            let text_y = round_px(btn_r.y + (btn_r.h - th) * 0.5, s) / s;
            render_ctx
                .ts
                .draw_paragraph(render_ctx.list, &bp, start_x, text_y);
            let icon_r = snap_rect(
                Rect::new(
                    start_x + tw + gap,
                    btn_r.y + (btn_r.h - icon_sz) * 0.5,
                    icon_sz,
                    icon_sz,
                ),
                s,
            );
            render_ctx.ts.draw_icon(
                render_ctx.list,
                render_ctx.icons,
                Icon::Chevd,
                icon_r,
                palette::TEXT,
            );
        }

        render_ctx.list.pop_clip();
    }

    fn render_outbox_item(
        &mut self,
        render_ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        item: &OutboxItemView,
        origin: Rect,
    ) -> f32 {
        let list = &mut *render_ctx.list;
        let ts = &mut *render_ctx.ts;
        let avatars = &mut *render_ctx.avatars;
        let s = safe_scale(list.scale());
        let av_size = 38.0;
        let av_gap = 14.0;
        let content_x = snap_dp(origin.x + av_size + av_gap, s);
        let content_w = (origin.w - av_size - av_gap).max(80.0);
        let mut cy = snap_dp(origin.y + 4.0, s);

        let sender_id = snapshot.me.as_ref().map_or_else(Uuid::nil, |m| m.id);
        let sender_name = snapshot
            .me
            .as_ref()
            .map_or("Вы", |m| m.display_name.as_str());
        let av_rect = snap_rect(Rect::new(origin.x, cy, av_size, av_size), s);
        let av_hash = resolve_user_avatar_hash(snapshot, Some(item.chat_id), sender_id);
        draw_user_avatar(
            list,
            ts,
            avatars,
            snapshot,
            UserAvatarSpec {
                rect: av_rect,
                display_name: sender_name,
                user_id: sender_id,
                avatar_hash: av_hash,
                is_group: false,
                scale: s,
            },
        );

        let (status_label, status_color) = match &item.status {
            OutboxStatus::Sending => ("В очереди", palette::TEXT_MUTED),
            OutboxStatus::Failed { .. } => ("Ошибка отправки", palette::ERROR),
        };
        let mut header_p = Paragraph::new(Wrap::Words);
        header_p.push(sender_name, TextStyle::sans_bold(15.0, palette::TEXT));
        header_p.push("  ", TextStyle::sans(12.0, palette::TEXT_MUTED));
        header_p.push(
            &format_short_time(item.created_at),
            TextStyle::sans(12.0, palette::TEXT_MUTED).tnum(),
        );
        header_p.push("  •  ", TextStyle::sans(12.0, palette::TEXT_MUTED));
        header_p.push(status_label, TextStyle::sans_bold(12.0, status_color));
        header_p.layout(ts, content_w, s);
        ts.draw_paragraph(list, &header_p, content_x, cy);
        cy = snap_dp(cy + (header_p.height_px() as f32 / s).ceil() + 4.0, s);

        let body_text = if !item.body.trim().is_empty() {
            item.body.clone()
        } else if !item.attachment_ids.is_empty() {
            format!("Вложений: {}", item.attachment_ids.len())
        } else {
            String::new()
        };
        if !body_text.is_empty() {
            let mut body_p = Paragraph::new(Wrap::Words);
            body_p.push(&body_text, TextStyle::sans(14.5, palette::TEXT_SECONDARY));
            body_p.layout(ts, content_w, s);
            ts.draw_paragraph(list, &body_p, content_x, cy);
            cy = snap_dp(cy + (body_p.height_px() as f32 / s).ceil() + 4.0, s);
        }

        if let OutboxStatus::Failed { error, .. } = &item.status {
            let err_trimmed = error.trim();
            if !err_trimmed.is_empty() {
                let mut err_p = Paragraph::new(Wrap::Words);
                err_p.push(err_trimmed, TextStyle::sans(12.0, palette::ERROR));
                err_p.layout(ts, content_w, s);
                ts.draw_paragraph(list, &err_p, content_x, cy);
                cy = snap_dp(cy + (err_p.height_px() as f32 / s).ceil() + 6.0, s);
            }
            let btn_w = 96.0;
            let btn_h = 26.0;
            let btn_r = snap_rect(Rect::new(content_x, cy, btn_w, btn_h), s);
            let hovered = self
                .pointer_pos
                .is_some_and(|(x, y)| rect_contains(btn_r, x, y));
            let (fill, border) = if hovered {
                (Color::hex(0x3B3E4D), palette::ACCENT_FOCUS)
            } else {
                (palette::SURFACE, palette::BORDER)
            };
            draw_card_with_fill(list, btn_r, 6.0, fill, border, s);
            let mut rp = Paragraph::new(Wrap::Words);
            rp.push("Повторить", TextStyle::sans_bold(12.0, palette::TEXT));
            rp.layout(ts, btn_r.w - 12.0, s);
            let tw = rp.max_line_width_px() / s;
            let th = rp.height_px() as f32 / s;
            let tx = round_px(btn_r.x + (btn_r.w - tw) * 0.5, s) / s;
            let ty = round_px(btn_r.y + (btn_r.h - th) * 0.5, s) / s;
            ts.draw_paragraph(list, &rp, tx, ty);
            self.layout
                .outbox_retry_hits
                .push((item.client_msg_id, btn_r));
            cy = snap_dp(cy + btn_h + 6.0, s);
        }

        snap_dp((cy - origin.y + 4.0).max(av_size + 8.0), s)
    }

    fn render_single_message(
        &mut self,
        render_ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        msg: &MessageDto,
        ctx: MessageRenderCtx<'_>,
    ) -> f32 {
        let list = &mut *render_ctx.list;
        let ts = &mut *render_ctx.ts;
        let icons = &mut *render_ctx.icons;
        let avatars = &mut *render_ctx.avatars;
        let s = safe_scale(list.scale());
        let my_role = ctx.my_role;
        let origin = ctx.origin;
        let is_grouped = ctx.is_grouped;
        let hovered = self.hovered_message_id == Some(msg.id);
        let effective_around = snapshot.around_seq.filter(|&seq| {
            self.search_highlight_dismissed_seq != Some(seq)
                && self.search_highlight_dismissed_seq != Some(i64::MIN)
        });
        let highlighted = self.active_search_highlight_seq.or(effective_around) == Some(msg.seq);
        let av_size = 38.0;
        let av_gap = 14.0;
        let content_x = snap_dp(origin.x + av_size + av_gap, s);
        let content_w = (origin.w - av_size - av_gap).max(80.0);

        let mut cy = snap_dp(origin.y + if is_grouped { 5.0 } else { 4.0 }, s);

        if !is_grouped {
            // Discord-style clickable reply quote header.
            if let Some(reply_id) = msg.reply_to_id {
                let (reply_icon, reply_text) = snapshot
                    .messages
                    .iter()
                    .find(|m| m.id == reply_id)
                    .map(|m| {
                        let who = resolve_sender_name(snapshot, msg.chat_id, m.sender_id);
                        let (icon, preview) = format_reply_preview(m);
                        (icon, format!("{who}: {preview}"))
                    })
                    .unwrap_or_else(|| (None, "Ответ на сообщение".to_string()));
                let icon_sz = 13.0;
                let text_x = if reply_icon.is_some() {
                    snap_dp(content_x + 8.0 + icon_sz + 5.0, s)
                } else {
                    snap_dp(content_x + 8.0, s)
                };
                let max_text_w = (content_x + content_w - text_x).max(40.0);
                let mut rp = Paragraph::new(Wrap::Words);
                rp.push(
                    &reply_text,
                    TextStyle::sans(12.0, palette::TEXT_MUTED).ellipsis(),
                );
                rp.layout(ts, max_text_w, s);
                let hit_w = ((text_x - content_x) + (rp.max_line_width_px() / s))
                    .min(content_w)
                    .max(40.0);
                let reply_rect = snap_rect(Rect::new(content_x, cy, hit_w, 20.0), s);
                let reply_hovered = self
                    .pointer_pos
                    .is_some_and(|(x, y)| rect_contains(reply_rect, x, y));
                if reply_hovered {
                    rp = Paragraph::new(Wrap::Words);
                    rp.push(&reply_text, TextStyle::sans(12.0, palette::TEXT).ellipsis());
                    rp.layout(ts, max_text_w, s);
                }
                let bar = snap_rect(Rect::new(content_x, cy + 2.0, 2.0, 16.0), s);
                list.rect(
                    bar,
                    if reply_hovered {
                        palette::ACCENT_FOCUS
                    } else {
                        palette::ACCENT
                    },
                );
                if let Some(icon) = reply_icon {
                    let icon_r = snap_rect(
                        Rect::new(
                            content_x + 8.0,
                            cy + (20.0 - icon_sz) * 0.5,
                            icon_sz,
                            icon_sz,
                        ),
                        s,
                    );
                    ts.draw_icon(
                        list,
                        icons,
                        icon,
                        icon_r,
                        if reply_hovered {
                            palette::TEXT
                        } else {
                            palette::TEXT_SECONDARY
                        },
                    );
                }
                let text_y =
                    round_px(cy + ((20.0 - rp.height_px() as f32 / s) * 0.5).max(0.0), s) / s;
                ts.draw_paragraph(list, &rp, text_x, text_y);
                self.layout.reply_hits.push(ReplyHeaderHit {
                    rect: reply_rect,
                    target_message_id: reply_id,
                });
                cy = snap_dp(cy + 22.0, s);
            }

            let sender_name = resolve_sender_name(snapshot, msg.chat_id, msg.sender_id);
            let av_rect = snap_rect(Rect::new(origin.x, cy, av_size, av_size), s);
            let av_hash = resolve_user_avatar_hash(snapshot, Some(msg.chat_id), msg.sender_id);
            draw_user_avatar(
                list,
                ts,
                avatars,
                snapshot,
                UserAvatarSpec {
                    rect: av_rect,
                    display_name: &sender_name,
                    user_id: msg.sender_id,
                    avatar_hash: av_hash,
                    is_group: false,
                    scale: s,
                },
            );
            if snapshot
                .me
                .as_ref()
                .is_some_and(|me| me.id == msg.sender_id)
            {
                self.layout.own_avatar_hits.push(av_rect);
                if self
                    .hovered_own_avatar
                    .is_some_and(|hr| rect_contains(av_rect, hr.x + hr.w * 0.5, hr.y + hr.h * 0.5))
                {
                    list.rounded_rect_border(
                        av_rect,
                        [av_rect.w * 0.5; 4],
                        2.0,
                        palette::ACCENT_FOCUS,
                    );
                }
            }

            // Author + time + edited label.
            let mut header_p = Paragraph::new(Wrap::Words);
            header_p.push(&sender_name, TextStyle::sans_bold(15.0, palette::TEXT));
            header_p.push("  ", TextStyle::sans(12.0, palette::TEXT_MUTED));
            header_p.push(
                &format_short_time(msg.created_at),
                TextStyle::sans(12.0, palette::TEXT_MUTED).tnum(),
            );
            if msg.edited_at.is_some() && msg.deleted_at.is_none() {
                header_p.push("  изм.", TextStyle::sans(11.5, palette::TEXT_MUTED));
            }
            header_p.layout(ts, content_w, s);
            ts.draw_paragraph(list, &header_p, content_x, snap_dp(cy, s));
            cy = snap_dp(cy + (header_p.height_px() as f32 / s).max(21.0) + 4.0, s);
        } else if hovered {
            // Subtle HH:MM timestamp in the left avatar gutter on hover.
            let mut tp = Paragraph::new(Wrap::Words);
            tp.push(
                &format_short_time(msg.created_at),
                TextStyle::sans(10.5, palette::TEXT_MUTED).tnum().ellipsis(),
            );
            tp.layout(ts, av_size, s);
            let tw = (tp.max_line_width_px() / s).min(av_size);
            let th = tp.height_px() as f32 / s;
            let tx = round_px(origin.x + ((av_size - tw) * 0.5).max(0.0), s) / s;
            let ty = round_px(cy + ((21.0 - th) * 0.5).max(0.0), s) / s;
            let gutter_clip = snap_rect(Rect::new(origin.x, cy, av_size, 21.0f32.max(th)), s);
            list.push_clip(gutter_clip);
            ts.draw_paragraph(list, &tp, tx, ty);
            list.pop_clip();
        }

        // Message body.
        if msg.deleted_at.is_some() {
            let mut dp = Paragraph::new(Wrap::Words);
            dp.push(
                "Сообщение удалено",
                TextStyle::sans(14.5, palette::TEXT_MUTED).italic(),
            );
            dp.layout(ts, content_w, s);
            ts.draw_paragraph(list, &dp, content_x, snap_dp(cy, s));
            cy = snap_dp(cy + (dp.height_px() as f32 / s).max(21.0) + 4.0, s);
        } else {
            let blocks = parse_message_blocks(&msg.body);
            for (block_idx, block) in blocks.into_iter().enumerate() {
                match block {
                    MessageBlock::Text(tokens) => {
                        cy = self.render_inline_tokens(
                            list,
                            ts,
                            msg.id,
                            block_idx,
                            &tokens,
                            Rect::new(content_x, cy, content_w, 0.0),
                        );
                    }
                    MessageBlock::CodeBlock { lang, code } => {
                        let pad = 10.0;
                        let mut cp = Paragraph::new(Wrap::Words);
                        if let Some(l) = lang {
                            cp.push(
                                &format!("{l}\n"),
                                TextStyle::mono(11.5, palette::SYN_COMMENT),
                            );
                        }
                        cp.push(&code, TextStyle::mono(13.5, palette::TEXT));
                        cp.layout(ts, (content_w - pad * 2.0).max(60.0), s);
                        let text_h = (cp.height_px() as f32 / s).max(21.0);
                        let bh = text_h + pad * 2.0;
                        let box_r =
                            snap_rect(Rect::new(content_x, cy, content_w.min(580.0), bh), s);
                        draw_card_with_fill(list, box_r, 8.0, palette::CODE_BG, palette::BORDER, s);
                        let origin_x = snap_dp(box_r.x + pad, s);
                        let origin_y = snap_dp(box_r.y + pad, s);
                        let inner_w = (box_r.w - pad * 2.0)
                            .max(cp.max_line_width_px() / s)
                            .max(20.0);
                        let block_rect =
                            snap_rect(Rect::new(origin_x, origin_y, inner_w, text_h), s);
                        let order = self.layout.text_blocks.len();
                        let rendered = RenderedTextBlock {
                            msg_id: msg.id,
                            block_idx,
                            order,
                            text: cp.text().to_string(),
                            rect: block_rect,
                            origin_x,
                            origin_y,
                            scale: s,
                            paragraph: cp,
                        };
                        self.draw_text_selection_highlight(list, &rendered, s);
                        ts.draw_paragraph(list, &rendered.paragraph, origin_x, origin_y);
                        self.layout.text_blocks.push(rendered);
                        cy = snap_dp(cy + bh + 6.0, s);
                    }
                }
            }
        }

        // Link preview card.
        if let Some((url, preview)) = ctx.link_preview {
            cy = snap_dp(cy + LINK_PREVIEW_GAP_DP, s);
            let card_rect = render_link_preview_card(list, ts, preview, content_x, cy, content_w);
            self.layout.link_hits.push((card_rect, url.to_string()));
            cy = snap_dp(card_rect.bottom() + 6.0, s);
        }

        // Attachments (images + files).
        if msg.deleted_at.is_none() && !msg.attachments.is_empty() {
            cy += 2.0;
            let mut ax = content_x;
            let mut row_max_h = 0.0f32;
            for att in &msg.attachments {
                match att.kind {
                    AttachmentKind::Image => {
                        let (pw, ph) = image_preview_size(att);
                        if ax > content_x && ax + pw > content_x + content_w {
                            cy += row_max_h + 8.0;
                            ax = content_x;
                            row_max_h = 0.0;
                        }
                        let rect = snap_rect(Rect::new(ax, cy, pw, ph), s);
                        self.render_image_attachment(list, ts, icons, snapshot, att, rect);
                        self.layout.image_hits.push((att.id, rect));
                        ax = rect.right() + 10.0;
                        row_max_h = row_max_h.max(rect.h);
                    }
                    AttachmentKind::File => {
                        let fw = 270.0f32.min(content_w);
                        let fh = 56.0;
                        if ax > content_x && ax + fw > content_x + content_w {
                            cy += row_max_h + 8.0;
                            ax = content_x;
                            row_max_h = 0.0;
                        }
                        let rect = snap_rect(Rect::new(ax, cy, fw, fh), s);
                        if let Some(AttachmentLoadState::Loading { progress_pct }) =
                            snapshot.attachment_states.get(&att.id)
                        {
                            render_file_card_loading(
                                list,
                                ts,
                                icons,
                                att,
                                rect,
                                self.hovered_file_id == Some(att.id),
                                *progress_pct,
                            );
                        } else {
                            render_file_card(
                                list,
                                ts,
                                icons,
                                att,
                                rect,
                                self.hovered_file_id == Some(att.id),
                            );
                        }
                        self.layout
                            .file_hits
                            .push((att.id, att.original_filename.clone(), rect));
                        ax = rect.right() + 10.0;
                        row_max_h = row_max_h.max(rect.h);
                    }
                }
            }
            if row_max_h > 0.0 {
                cy += row_max_h + 6.0;
            }
        }

        // Reaction pills.
        if msg.deleted_at.is_none() && !msg.reactions.is_empty() {
            let me_id = snapshot.me.as_ref().map(|u| u.id);
            let mut rx = content_x;
            let pill_h = 24.0;
            for r in &msg.reactions {
                let label = format!("{} {}", r.emoji, r.user_ids.len());
                let mut rp = Paragraph::new(Wrap::Words);
                rp.push(&label, TextStyle::sans(12.0, palette::TEXT).tnum());
                rp.layout(ts, 120.0, s);
                let pw = (rp.max_line_width_px() / s + 16.0).max(40.0);
                if rx > content_x && rx + pw > content_x + content_w {
                    cy += pill_h + 5.0;
                    rx = content_x;
                }
                let pill = snap_rect(Rect::new(rx, cy, pw, pill_h), s);
                let mine = me_id.is_some_and(|id| r.user_ids.contains(&id));
                let (fill, border) = if mine {
                    (palette::ACCENT.with_alpha(0.28), palette::ACCENT)
                } else {
                    (palette::SURFACE, palette::BORDER)
                };
                draw_card_with_fill(list, pill, 12.0, fill, border, s);
                let px = round_px(pill.x + (pill.w - rp.max_line_width_px() / s) * 0.5, s) / s;
                let py = round_px(pill.y + (pill.h - rp.height_px() as f32 / s) * 0.5, s) / s;
                ts.draw_paragraph(list, &rp, px, py);
                self.layout
                    .reaction_hits
                    .push((msg.id, r.emoji.clone(), pill));
                rx = pill.right() + 6.0;
            }
            cy += pill_h + 4.0;
        }

        let min_row_h = if is_grouped { 34.0 } else { av_size + 8.0 };
        let total_h = (cy - origin.y).max(min_row_h);
        let row_rect = snap_rect(
            Rect::new(origin.x - 6.0, origin.y, origin.w + 12.0, total_h),
            s,
        );
        let is_mentioned = msg.deleted_at.is_none() && mentions_me(&msg.body, snapshot.me.as_ref());
        if is_mentioned {
            list.rounded_rect(row_rect, [8.0; 4], palette::ACCENT.with_alpha(0.10));
            let bar = snap_rect(
                Rect::new(
                    row_rect.x,
                    row_rect.y + 3.0,
                    3.0,
                    (row_rect.h - 6.0).max(0.0),
                ),
                s,
            );
            list.rounded_rect(bar, [1.5; 4], palette::ACCENT);
        }
        if let Some(hl) = self.jump_highlight
            && hl.message_id == msg.id
        {
            let k = hl.intensity();
            if k > 0.001 {
                list.rounded_rect(row_rect, [8.0; 4], palette::ACCENT.with_alpha(0.22 * k));
                list.rounded_rect_border(
                    row_rect,
                    [8.0; 4],
                    1.5,
                    palette::ACCENT_FOCUS.with_alpha(0.95 * k),
                );
            }
        }
        if highlighted {
            list.rounded_rect_border(row_rect, [8.0; 4], 1.5, palette::ACCENT_FOCUS);
        } else if hovered {
            list.rounded_rect_border(row_rect, [8.0; 4], 1.0, palette::BORDER.with_alpha(0.8));
        }
        self.layout.message_rows.push((msg.id, row_rect));

        // Hover actions toolbar strictly obeying RBAC §4.3.
        if hovered && my_role.is_some() && msg.deleted_at.is_none() {
            let mut btns = vec![
                (HoverActionKind::React, Icon::Smile, palette::TEXT_SECONDARY),
                (HoverActionKind::Reply, Icon::Reply, palette::TEXT_SECONDARY),
            ];
            if can_edit_message(snapshot.me.as_ref(), my_role, msg) {
                btns.push((HoverActionKind::Edit, Icon::Edit, palette::TEXT_SECONDARY));
            }
            if can_delete_message(snapshot.me.as_ref(), my_role, msg) {
                btns.push((HoverActionKind::Delete, Icon::Trash, palette::ERROR));
            }
            let bsz = 24.0;
            let bar_h = 28.0;
            let bar_w = btns.len() as f32 * (bsz + 2.0) + 6.0;
            let raw_bar_y = if row_rect.h <= bar_h + 12.0 {
                row_rect.y + ((row_rect.h - bar_h) * 0.5).max(2.0)
            } else {
                row_rect.y + 6.0
            };
            let min_bar_y = row_rect.y + 2.0;
            let max_bar_y = (row_rect.bottom() - bar_h - 2.0).max(min_bar_y);
            let bar_y = snap_dp(raw_bar_y.clamp(min_bar_y, max_bar_y), s);
            let bar_r = snap_rect(
                Rect::new(row_rect.right() - bar_w - 6.0, bar_y, bar_w, bar_h),
                s,
            );
            draw_card_with_fill(list, bar_r, 7.0, palette::SURFACE, palette::BORDER, s);
            let mut bx = bar_r.x + 4.0;
            for (kind, icon, color) in btns {
                let r = snap_rect(Rect::new(bx, bar_r.y + 2.0, bsz, bsz), s);
                let btn_hovered = self.hovered_btn == Some(ChatButton::HoverAction(msg.id, kind));
                draw_icon_pill(
                    list,
                    ts,
                    icons,
                    r,
                    icon,
                    IconPillStyle {
                        hovered: btn_hovered,
                        pressed: false,
                        color: if btn_hovered && kind != HoverActionKind::Delete {
                            palette::TEXT
                        } else {
                            color
                        },
                    },
                );
                self.layout.hover_actions.push(HoverActionHit {
                    message_id: msg.id,
                    kind,
                    rect: r,
                });
                bx += bsz + 2.0;
            }
        }

        total_h
    }

    fn render_inline_tokens(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        msg_id: Uuid,
        block_idx: usize,
        tokens: &[InlineToken],
        bounds: Rect,
    ) -> f32 {
        let s = safe_scale(list.scale());
        let (x, y, max_w) = (bounds.x, bounds.y, bounds.w);
        let mut para = Paragraph::new(Wrap::Words);
        let mut link_urls = Vec::new();
        for tok in tokens {
            match tok {
                InlineToken::Plain(t) => para.push(t, TextStyle::sans(15.0, palette::TEXT)),
                InlineToken::Bold(t) => para.push(t, TextStyle::sans_bold(15.0, palette::TEXT)),
                InlineToken::InlineCode(t) => {
                    para.push(t, TextStyle::mono(14.0, palette::SYN_KEYWORD));
                }
                InlineToken::Link(url) => {
                    para.push(url, TextStyle::sans(15.0, Color::hex(0x7CC7FF)));
                    link_urls.push(url.clone());
                }
                InlineToken::Mention(mention) => {
                    para.push(mention, TextStyle::sans_bold(15.0, palette::SYN_CONSTANT));
                }
            }
        }
        para.layout(ts, max_w, s);
        let h = (para.height_px() as f32 / s).max(21.0);
        let origin_x = snap_dp(x, s);
        let origin_y = snap_dp(y, s);
        let text_w = (para.max_line_width_px() / s).min(max_w).max(20.0);
        let block_rect = snap_rect(Rect::new(origin_x, origin_y, text_w, h), s);
        let order = self.layout.text_blocks.len();
        let rendered = RenderedTextBlock {
            msg_id,
            block_idx,
            order,
            text: para.text().to_string(),
            rect: block_rect,
            origin_x,
            origin_y,
            scale: s,
            paragraph: para,
        };
        self.draw_text_selection_highlight(list, &rendered, s);
        ts.draw_paragraph(list, &rendered.paragraph, origin_x, origin_y);
        self.layout.text_blocks.push(rendered);

        if !link_urls.is_empty() {
            for url in link_urls {
                self.layout.link_hits.push((block_rect, url));
            }
        }
        snap_dp(y + h + 4.0, s)
    }

    fn draw_text_selection_highlight(
        &self,
        list: &mut DrawList,
        block: &RenderedTextBlock,
        s: f32,
    ) {
        let Some(sel) = self.text_selection else {
            return;
        };
        if sel.is_empty() {
            return;
        }
        let Some(range) = sel.selection_range_for_block(block, &self.prev_text_blocks) else {
            return;
        };
        let mut rects = Vec::new();
        block.paragraph.range_rects(range, &mut rects);
        let sel_color = palette::ACCENT.with_alpha(0.35);
        for r in rects {
            let sr = snap_rect(
                Rect::new(block.origin_x + r.x, block.origin_y + r.y, r.w, r.h),
                s,
            );
            list.rounded_rect(sr, [2.0; 4], sel_color);
        }
    }

    fn render_image_attachment(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        att: &AttachmentDto,
        rect: Rect,
    ) {
        let s = safe_scale(list.scale());
        draw_card_with_fill(list, rect, 10.0, palette::CODE_BG, palette::BORDER, s);

        let decoded_opt = snapshot.decoded_images.get(&att.id);
        let feed_vp = self.layout.feed_viewport_rect;
        let is_visible_in_feed = rect.bottom() > feed_vp.y
            && rect.y < feed_vp.bottom()
            && rect.right() > feed_vp.x
            && rect.x < feed_vp.right();
        if let Some(decoded) = decoded_opt
            && decoded.is_animated()
            && is_visible_in_feed
        {
            self.visible_animated_gifs.insert(att.id);
        }

        let tex_id = if let Some(decoded) = decoded_opt {
            Some(self.ensure_decoded_texture(list, att.id, decoded))
        } else {
            self.ensure_thumbhash_texture(list, att)
        };

        let load_state = snapshot.attachment_states.get(&att.id);
        let is_loading = matches!(load_state, Some(AttachmentLoadState::Loading { .. }));
        let is_failed = matches!(load_state, Some(AttachmentLoadState::Failed(_)));
        let show_center_pill = decoded_opt.is_none()
            && (is_loading
                || is_failed
                || snapshot.effective_network_mode == EffectiveNetworkMode::Survival);

        if let Some(tid) = tex_id {
            list.image(rect, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
        } else if !show_center_pill {
            let ir = snap_rect(
                Rect::new(
                    rect.x + (rect.w - 28.0) * 0.5,
                    rect.y + (rect.h - 28.0) * 0.5 - 8.0,
                    28.0,
                    28.0,
                ),
                s,
            );
            ts.draw_icon(list, icons, Icon::Image, ir, palette::TEXT_MUTED);
        }

        let is_gif = att.mime_type.eq_ignore_ascii_case("image/gif")
            || decoded_opt.is_some_and(|d| d.is_animated());

        if show_center_pill {
            let label = format_attachment_center_pill_label(load_state, is_gif, att.size_bytes);
            let progress_pct = match load_state {
                Some(AttachmentLoadState::Loading { progress_pct }) => *progress_pct,
                _ => None,
            };
            draw_media_center_pill(list, ts, rect, &label, progress_pct, is_failed, s);
        }

        if is_gif {
            let mut gp = Paragraph::new(Wrap::Words);
            gp.push("GIF", TextStyle::sans_bold(11.0, Color::hex(0xFFFFFF)));
            gp.layout(ts, (rect.w - 16.0).max(24.0), s);
            let text_w = gp.max_line_width_px() / s;
            let text_h = gp.height_px() as f32 / s;
            let badge_w = (text_w + 12.0).max(32.0).min((rect.w - 16.0).max(20.0));
            let badge_h = (text_h + 6.0).max(20.0);
            let badge_rect = snap_rect(Rect::new(rect.x + 8.0, rect.y + 8.0, badge_w, badge_h), s);
            list.rounded_rect(badge_rect, [5.0; 4], Color::hex(0x111318).with_alpha(0.80));
            let gx = round_px(badge_rect.x + (badge_rect.w - text_w) * 0.5, s) / s;
            let gy = round_px(badge_rect.y + (badge_rect.h - text_h) * 0.5, s) / s;
            ts.draw_paragraph(list, &gp, gx, gy);

            // Favorite star `★` button in top-right corner of the GIF attachment.
            let star_sz = 26.0;
            let star_rect = snap_rect(
                Rect::new(rect.right() - star_sz - 8.0, rect.y + 8.0, star_sz, star_sz),
                s,
            );
            self.layout.gif_star_hits.push(GifAttachmentStarHit {
                attachment_id: att.id,
                title: att.original_filename.clone(),
                width: att.width.unwrap_or(0),
                height: att.height.unwrap_or(0),
                rect: star_rect,
            });
            let is_fav = find_matching_favorite_gif(snapshot, att).is_some();
            let card_hovered = self.hovered_image_id == Some(att.id);
            let star_hovered = self.hovered_gif_star_id == Some(att.id);
            if card_hovered || star_hovered {
                draw_gif_star_badge(list, ts, star_rect, is_fav, card_hovered, star_hovered, s);
            }
        }

        // Bottom caption strip (hidden by default for GIFs unless enabled in settings).
        if !is_gif || snapshot.settings.show_gif_metadata {
            let strip = snap_rect(Rect::new(rect.x, rect.bottom() - 24.0, rect.w, 24.0), s);
            list.rounded_rect(
                strip,
                [0.0, 0.0, 10.0, 10.0],
                Color::hex(0x16181F).with_alpha(0.78),
            );
            let format_label = if is_gif { "GIF" } else { "WebP" };
            let dims = match (att.width, att.height) {
                (Some(w), Some(h)) => {
                    format!(
                        "{format_label} · {w}×{h} · {}",
                        format_bytes(att.size_bytes)
                    )
                }
                _ => format!("{format_label} · {}", format_bytes(att.size_bytes)),
            };
            let mut cp = Paragraph::new(Wrap::Words);
            cp.push(
                &dims,
                TextStyle::sans(11.0, palette::TEXT_SECONDARY).ellipsis(),
            );
            cp.layout(ts, (strip.w - 16.0).max(40.0), s);
            ts.draw_paragraph(
                list,
                &cp,
                snap_dp(strip.x + 8.0, s),
                snap_dp(strip.y + 5.0, s),
            );
        }
    }

    fn ensure_decoded_texture(
        &mut self,
        list: &mut DrawList,
        att_id: Uuid,
        decoded: &Arc<DecodedRgba>,
    ) -> TextureId {
        let ptr_key = Arc::as_ptr(decoded) as usize;
        if decoded.is_animated() {
            let (tid, ptr_changed) = match self.decoded_textures.get(&att_id).copied() {
                Some((tid, seen_ptr)) => {
                    let changed = seen_ptr != ptr_key;
                    if changed {
                        self.decoded_textures.insert(att_id, (tid, ptr_key));
                    }
                    (tid, changed)
                }
                None => {
                    let tid = self.alloc_tex_id();
                    self.decoded_textures.insert(att_id, (tid, ptr_key));
                    (tid, true)
                }
            };
            let anim = self
                .gif_anims
                .entry(att_id)
                .or_insert_with(|| GifAnimState {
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
        if let Some(&(tid, seen_ptr)) = self.decoded_textures.get(&att_id) {
            if seen_ptr == ptr_key {
                return tid;
            }
            list.upload_texture(tid, decoded.w, decoded.h, &decoded.rgba);
            self.decoded_textures.insert(att_id, (tid, ptr_key));
            return tid;
        }
        let tid = self.alloc_tex_id();
        list.upload_texture(tid, decoded.w, decoded.h, &decoded.rgba);
        self.decoded_textures.insert(att_id, (tid, ptr_key));
        tid
    }

    fn ensure_thumbhash_texture(
        &mut self,
        list: &mut DrawList,
        att: &AttachmentDto,
    ) -> Option<TextureId> {
        self.ensure_thumbhash_texture_with_dims(list, att)
            .map(|(tid, _, _)| tid)
    }

    fn ensure_thumbhash_texture_with_dims(
        &mut self,
        list: &mut DrawList,
        att: &AttachmentDto,
    ) -> Option<(TextureId, u32, u32)> {
        if !self.thumbhash_textures.contains_key(&att.id) {
            let cached = att
                .thumbhash
                .as_deref()
                .and_then(|bytes| decode_thumbhash_premul(bytes).ok())
                .map(|dec| {
                    let tid = self.alloc_tex_id();
                    CachedTexture {
                        tex_id: tid,
                        w: dec.w,
                        h: dec.h,
                        rgba_premul: Arc::from(dec.rgba),
                        uploaded: false,
                    }
                });
            self.thumbhash_textures.insert(att.id, cached);
        }
        let entry = self.thumbhash_textures.get_mut(&att.id)?.as_mut()?;
        if !entry.uploaded {
            list.upload_texture(entry.tex_id, entry.w, entry.h, &entry.rgba_premul);
            entry.uploaded = true;
        }
        Some((entry.tex_id, entry.w, entry.h))
    }
}

struct MessageRenderCtx<'a> {
    my_role: Option<ChatMemberRole>,
    origin: Rect,
    is_grouped: bool,
    link_preview: Option<(&'a str, &'a LinkPreviewDto)>,
}

fn find_matching_favorite_gif<'a>(
    snapshot: &'a AppStateSnapshot,
    att: &AttachmentDto,
) -> Option<&'a rudis_proto::FavoriteGifDto> {
    let att_key = format!("att:{}", att.id);
    let src_key = att
        .source_gif_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let att_sha = att
        .sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    snapshot.gif_favorites.iter().find(|f| {
        f.gif_key == att_key
            || f.attachment_id == Some(att.id)
            || src_key.is_some_and(|k| f.gif_key == k)
            || att_sha.is_some_and(|s| {
                f.content_sha256
                    .as_deref()
                    .is_some_and(|fs| fs.eq_ignore_ascii_case(s))
            })
    })
}

fn message_link_preview<'a>(
    snapshot: &'a AppStateSnapshot,
    msg: &MessageDto,
) -> Option<(&'a str, &'a LinkPreviewDto)> {
    if msg.deleted_at.is_some()
        || snapshot.link_previews.is_empty()
        || (!msg.body.contains("http://") && !msg.body.contains("https://"))
    {
        return None;
    }
    let url = first_preview_url(&msg.body)?;
    snapshot
        .link_previews
        .get_key_value(&url)
        .map(|(k, v)| (k.as_str(), v))
}

fn message_height_sig(msg: &MessageDto, has_preview: bool) -> usize {
    msg.body.len()
        + msg.attachments.len() * 31
        + msg.reactions.len() * 17
        + usize::from(msg.deleted_at.is_some()) * 7
        + usize::from(msg.reply_to_id.is_some()) * 13
        + usize::from(has_preview) * 53
}

fn estimate_message_height_with_preview(
    msg: &MessageDto,
    grouped: bool,
    preview: Option<&LinkPreviewDto>,
    viewport_w: f32,
    s: f32,
) -> f32 {
    let base = estimate_message_height(msg, grouped).max(if grouped { 34.0 } else { 46.0 });
    match preview {
        Some(dto) => {
            let content_w = (viewport_w - 32.0 - 38.0 - 14.0).max(80.0);
            base + LINK_PREVIEW_GAP_DP + link_preview_card_height(dto, content_w, s) + 6.0
        }
        None => base,
    }
}

fn estimate_outbox_item_height(item: &OutboxItemView, viewport_w: f32, s: f32) -> f32 {
    let content_w = (viewport_w - 32.0 - 38.0 - 14.0).max(80.0);
    let chars_per_line = (content_w / 7.5).max(12.0) as usize;
    let body_lines = if item.body.trim().is_empty() {
        usize::from(!item.attachment_ids.is_empty())
    } else {
        item.body
            .lines()
            .map(|l| (l.chars().count() / chars_per_line).max(1))
            .sum::<usize>()
            .max(1)
    };
    let mut h = 28.0 + (body_lines as f32) * 20.0;
    if let OutboxStatus::Failed { error, .. } = &item.status {
        if !error.trim().is_empty() {
            h += 22.0;
        }
        h += 32.0;
    }
    snap_dp(h.max(46.0), s)
}

fn render_file_drag_overlay(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    area: Rect,
    filename: Option<&str>,
    scale: f32,
) {
    let s = safe_scale(scale);
    let area = snap_rect(area, s);
    list.rect(area, Color::hex(0x0B0C10).with_alpha(0.68));

    let pad = 24.0;
    let card_w = 380.0_f32.min((area.w - 32.0).max(200.0));
    let inner_w = (card_w - pad * 2.0).max(120.0);

    let mut title = Paragraph::new(Wrap::Words);
    title.push(
        "Отпустите файл, чтобы прикрепить",
        TextStyle::sans_bold(15.0, palette::TEXT),
    );
    title.layout(ts, inner_w, s);
    let title_h = title.height_dp().ceil();

    let name_para = filename.map(str::trim).filter(|n| !n.is_empty()).map(|n| {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(n, TextStyle::sans(13.0, palette::TEXT_SECONDARY).ellipsis());
        p.layout(ts, inner_w, s);
        p
    });
    let name_block_h = name_para
        .as_ref()
        .map(|p| 6.0 + p.height_dp().ceil())
        .unwrap_or(0.0);

    let badge_size = 44.0;
    let card_h = pad + badge_size + 14.0 + title_h + name_block_h + pad;
    let card_x = round_px(area.x + (area.w - card_w) * 0.5, s) / s;
    let card_y = round_px(area.y + (area.h - card_h) * 0.5, s) / s;
    let card = snap_rect(Rect::new(card_x, card_y, card_w, card_h), s);

    list.rounded_rect(card, [14.0; 4], palette::SURFACE);
    list.rounded_rect_border(card, [14.0; 4], 2.0, palette::ACCENT_FOCUS);

    let badge_x = round_px(card.x + (card.w - badge_size) * 0.5, s) / s;
    let badge_y = round_px(card.y + pad, s) / s;
    let badge = snap_rect(Rect::new(badge_x, badge_y, badge_size, badge_size), s);
    list.rounded_rect(badge, [12.0; 4], palette::ACCENT.with_alpha(0.22));
    let icon_size = 22.0;
    let icon_rect = snap_rect(
        Rect::new(
            badge.x + (badge.w - icon_size) * 0.5,
            badge.y + (badge.h - icon_size) * 0.5,
            icon_size,
            icon_size,
        ),
        s,
    );
    ts.draw_icon(list, icons, Icon::File, icon_rect, palette::ACCENT_FOCUS);

    let title_y = round_px(badge.bottom() + 14.0, s) / s;
    let title_x = round_px(
        card.x + ((card.w - title.max_line_width_px() / s) * 0.5).max(pad),
        s,
    ) / s;
    ts.draw_paragraph(list, &title, title_x, title_y);

    if let Some(p) = name_para {
        let name_y = round_px(title_y + title_h + 6.0, s) / s;
        let name_x = round_px(
            card.x + ((card.w - p.max_line_width_px() / s) * 0.5).max(pad),
            s,
        ) / s;
        ts.draw_paragraph(list, &p, name_x, name_y);
    }
}

/// Formats the compact tap-to-load media badge shown over unloaded images/GIFs in Survival mode.
pub fn format_survival_media_badge(is_gif: bool, size_bytes: i64) -> String {
    let kind = if is_gif { "GIF" } else { "Фото" };
    if size_bytes > 0 {
        format!("{kind} · {}", format_bytes(size_bytes))
    } else {
        format!("{kind} · Загрузить")
    }
}

/// Formats the resumable download progress label, clamping percentage to `0..=100`.
pub fn format_download_progress_label(progress_pct: Option<u8>) -> String {
    match progress_pct {
        Some(pct) => format!("Загрузка {}%", pct.min(100)),
        None => "Загрузка…".to_string(),
    }
}

/// Formats the center pill label for an unloaded image/GIF attachment card.
pub fn format_attachment_center_pill_label(
    load_state: Option<&AttachmentLoadState>,
    is_gif: bool,
    size_bytes: i64,
) -> String {
    match load_state {
        Some(AttachmentLoadState::Loading { progress_pct }) => {
            format_download_progress_label(*progress_pct)
        }
        Some(AttachmentLoadState::Failed(_)) => "Ошибка · повторить".to_string(),
        _ => format_survival_media_badge(is_gif, size_bytes),
    }
}

fn draw_media_center_pill(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card_rect: Rect,
    label: &str,
    progress_pct: Option<u8>,
    is_failed: bool,
    scale: f32,
) {
    let s = safe_scale(scale);
    let max_text_w = (card_rect.w - 36.0).max(40.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        label,
        TextStyle::sans_bold(11.5, Color::hex(0xFFFFFF)).ellipsis(),
    );
    p.layout(ts, max_text_w, s);
    let text_w = p.max_line_width_px() / s;
    let text_h = p.height_px() as f32 / s;
    let has_bar = progress_pct.is_some();
    let pill_w = (text_w + 22.0)
        .max(86.0)
        .min((card_rect.w - 16.0).max(48.0));
    let pill_h = if has_bar {
        (text_h + 18.0).max(34.0)
    } else {
        (text_h + 12.0).max(26.0)
    };
    let pill = snap_rect(
        Rect::new(
            card_rect.x + (card_rect.w - pill_w) * 0.5,
            card_rect.y + (card_rect.h - pill_h) * 0.5,
            pill_w,
            pill_h,
        ),
        s,
    );
    list.rounded_rect(pill, [8.0; 4], Color::hex(0x111318).with_alpha(0.86));
    let border_color = if is_failed {
        palette::ERROR.with_alpha(0.9)
    } else {
        palette::BORDER.with_alpha(0.9)
    };
    list.rounded_rect_border(pill, [8.0; 4], 1.0, border_color);

    let tx = snap_dp(pill.x + ((pill.w - text_w) * 0.5).max(8.0), s);
    let ty = if has_bar {
        snap_dp(pill.y + 6.0, s)
    } else {
        snap_dp(pill.y + ((pill.h - text_h) * 0.5).max(3.0), s)
    };
    ts.draw_paragraph(list, &p, tx, ty);

    if let Some(pct) = progress_pct {
        let clamped = pct.min(100) as f32 / 100.0;
        let bar_w = (pill.w - 16.0).max(12.0);
        let bar_h = 3.0;
        let bar_rect = snap_rect(
            Rect::new(pill.x + 8.0, pill.bottom() - 7.0, bar_w, bar_h),
            s,
        );
        list.rounded_rect(bar_rect, [1.5; 4], palette::CODE_BG);
        let fill_w = (bar_rect.w * clamped).clamp(0.0, bar_rect.w);
        if fill_w > 0.5 {
            let fill_rect = snap_rect(Rect::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.h), s);
            list.rounded_rect(fill_rect, [1.5; 4], palette::ACCENT);
        }
    }
}

fn render_file_card_loading(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    att: &AttachmentDto,
    rect: Rect,
    hovered: bool,
    progress_pct: Option<u8>,
) {
    let s = safe_scale(list.scale());
    let (fill, border) = if hovered {
        (Color::hex(0x3B3E4D), palette::ACCENT_FOCUS)
    } else {
        (palette::SURFACE, palette::BORDER)
    };
    draw_card_with_fill(list, rect, 10.0, fill, border, s);
    let icon_r = snap_rect(
        Rect::new(
            rect.x + 12.0,
            rect.y + (rect.h - 20.0) * 0.5 - 2.0,
            20.0,
            20.0,
        ),
        s,
    );
    ts.draw_icon(list, icons, Icon::File, icon_r, palette::ACCENT);

    let dl_r = snap_rect(
        Rect::new(
            rect.right() - 32.0,
            rect.y + (rect.h - 20.0) * 0.5 - 2.0,
            20.0,
            20.0,
        ),
        s,
    );
    ts.draw_icon(list, icons, Icon::Download, dl_r, palette::ACCENT);

    let tx = snap_dp(icon_r.right() + 10.0, s);
    let tw = (dl_r.x - 8.0 - tx).max(40.0);
    let mut np = Paragraph::new(Wrap::Words);
    np.push(
        &att.original_filename,
        TextStyle::sans_bold(12.5, palette::TEXT).ellipsis(),
    );
    np.layout(ts, tw, s);
    ts.draw_paragraph(list, &np, tx, snap_dp(rect.y + 8.0, s));

    let prog_lbl = format_download_progress_label(progress_pct);
    let sub = if att.size_bytes > 0 {
        format!("{prog_lbl} · {}", format_bytes(att.size_bytes))
    } else {
        prog_lbl
    };
    let mut sp = Paragraph::new(Wrap::Words);
    sp.push(&sub, TextStyle::sans(11.0, palette::ACCENT).ellipsis());
    sp.layout(ts, tw, s);
    ts.draw_paragraph(list, &sp, tx, snap_dp(rect.y + 26.0, s));

    let bar_w = (rect.w - 24.0).max(20.0);
    let bar_rect = snap_rect(Rect::new(rect.x + 12.0, rect.bottom() - 7.0, bar_w, 3.0), s);
    list.rounded_rect(bar_rect, [1.5; 4], palette::CODE_BG);
    if let Some(pct) = progress_pct {
        let frac = pct.min(100) as f32 / 100.0;
        let fill_w = (bar_rect.w * frac).clamp(0.0, bar_rect.w);
        if fill_w > 0.5 {
            let fill_rect = snap_rect(Rect::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.h), s);
            list.rounded_rect(fill_rect, [1.5; 4], palette::ACCENT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_drag_hover_toggles_and_resets_on_cancel_or_pick() {
        let mut feed = ChatFeedState::new();
        let mut snapshot = AppStateSnapshot::default();
        let chat_id = Uuid::new_v4();
        snapshot.selected_chat_id = Some(chat_id);

        let area = Rect::new(260.0, 0.0, 740.0, 720.0);
        let viewport = Viewport::new(1000, 720, 1.0);
        let mut ts = TextSystem::without_fallback();

        assert!(!feed.is_file_drag_hovering());

        let _ = feed.handle_event(
            &UiInputEvent::FileDragHover {
                filename: Some("report.pdf".to_string()),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(feed.is_file_drag_hovering());
        assert_eq!(feed.file_drag_hover, Some(Some("report.pdf".to_string())));

        let _ = feed.handle_event(
            &UiInputEvent::FileDragCancel,
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(!feed.is_file_drag_hovering());
        assert_eq!(feed.file_drag_hover, None);

        let _ = feed.handle_event(
            &UiInputEvent::FileDragHover { filename: None },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(feed.is_file_drag_hovering());

        let (actions, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: Some(chat_id),
                mode: FilePickMode::File,
                filename: "report.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: vec![1, 2, 3],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(!feed.is_file_drag_hovering());
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UploadAttachment {
                chat_id: id,
                filename,
                ..
            }) if *id == chat_id && filename == "report.pdf"
        )));
    }

    #[test]
    fn file_picked_drops_mismatched_target_chat_id_and_enforces_attachment_limit() {
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let uploader_id = Uuid::new_v4();
        let mut snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_b),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);

        // FilePicked targeted at chat_a while chat_b is selected must be dropped.
        let (actions, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: Some(chat_a),
                mode: FilePickMode::File,
                filename: "stale.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: vec![1, 2, 3],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(
            actions.is_empty(),
            "FilePicked for another chat must be dropped"
        );

        // FilePicked without target_chat_id must also be dropped.
        let (actions_none, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: None,
                mode: FilePickMode::File,
                filename: "orphan.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: vec![1, 2, 3],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(
            actions_none.is_empty(),
            "FilePicked with target_chat_id=None must be dropped"
        );

        // Fill pending_uploads to MAX_ATTACHMENTS_PER_MSG (10) for chat_b.
        for i in 0..MAX_ATTACHMENTS_PER_MSG {
            snapshot.pending_uploads.push(AttachmentDto {
                id: Uuid::new_v4(),
                chat_id: chat_b,
                uploader_id,
                kind: AttachmentKind::File,
                original_filename: format!("f{i}.txt"),
                mime_type: "text/plain".to_string(),
                size_bytes: 4,
                width: None,
                height: None,
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: chrono::Utc::now(),
            });
        }
        let (actions_over_limit, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: Some(chat_b),
                mode: FilePickMode::File,
                filename: "eleventh.txt".to_string(),
                mime_type: "text/plain".to_string(),
                bytes: vec![9],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(
            actions_over_limit.is_empty(),
            "11th attachment must be rejected"
        );
        assert!(
            feed.local_error
                .as_deref()
                .is_some_and(|e| e.contains("10")),
            "expected local error mentioning limit 10, got {:?}",
            feed.local_error
        );
    }

    #[test]
    fn in_flight_uploads_decrements_by_delta_and_still_blocks_eleventh() {
        let chat_id = Uuid::new_v4();
        let uploader_id = Uuid::new_v4();
        let mut snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);

        feed.sync_from_snapshot(&snapshot);

        // Queue MAX_ATTACHMENTS_PER_MSG (10) uploads before any complete.
        for i in 0..MAX_ATTACHMENTS_PER_MSG {
            let (actions, _) = feed.handle_event(
                &UiInputEvent::FilePicked {
                    target_chat_id: Some(chat_id),
                    mode: FilePickMode::File,
                    filename: format!("f{i}.txt"),
                    mime_type: "text/plain".to_string(),
                    bytes: vec![1],
                },
                &snapshot,
                &mut ts,
                area,
                viewport,
            );
            assert_eq!(actions.len(), 1, "upload {i} should be accepted");
        }
        assert_eq!(feed.in_flight_uploads_for(chat_id), MAX_ATTACHMENTS_PER_MSG);

        // 1st upload finishes: pending_uploads becomes 1, so in_flight must drop from 10 to 9.
        snapshot.pending_uploads.push(AttachmentDto {
            id: Uuid::new_v4(),
            chat_id,
            uploader_id,
            kind: AttachmentKind::File,
            original_filename: "f0.txt".to_string(),
            mime_type: "text/plain".to_string(),
            size_bytes: 1,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: chrono::Utc::now(),
        });
        feed.sync_from_snapshot(&snapshot);
        assert_eq!(
            feed.in_flight_uploads_for(chat_id),
            MAX_ATTACHMENTS_PER_MSG - 1
        );
        assert_eq!(
            feed.last_seen_pending_uploads.get(&chat_id).copied(),
            Some(1)
        );

        // 11th attachment must still be rejected (1 pending + 9 in-flight == 10).
        let (actions_over, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: Some(chat_id),
                mode: FilePickMode::File,
                filename: "eleventh.txt".to_string(),
                mime_type: "text/plain".to_string(),
                bytes: vec![2],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(
            actions_over.is_empty(),
            "11th attachment must still be rejected while 9 remain in flight"
        );

        // An upload error banner resets in_flight_uploads so the user isn't stuck.
        snapshot.status_banner = Some("Failed to upload attachment".to_string());
        feed.sync_from_snapshot(&snapshot);
        assert_eq!(feed.in_flight_uploads_for(chat_id), 0);
    }

    #[test]
    fn in_flight_uploads_persists_across_chat_switch() {
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let mut snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_a),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);

        feed.sync_from_snapshot(&snapshot);
        let (actions, _) = feed.handle_event(
            &UiInputEvent::FilePicked {
                target_chat_id: Some(chat_a),
                mode: FilePickMode::File,
                filename: "report.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: vec![1, 2, 3],
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(feed.in_flight_uploads_for(chat_a), 1);

        // Switch to chat_b and back to chat_a: in_flight_uploads for chat_a must survive.
        snapshot.selected_chat_id = Some(chat_b);
        feed.sync_from_snapshot(&snapshot);
        assert_eq!(feed.in_flight_uploads_for(chat_b), 0);
        assert_eq!(feed.in_flight_uploads_for(chat_a), 1);

        snapshot.selected_chat_id = Some(chat_a);
        feed.sync_from_snapshot(&snapshot);
        assert_eq!(feed.in_flight_uploads_for(chat_a), 1);
        let banner = crate::chat_overlays::composer_banner_info(
            None,
            None,
            None,
            None,
            &snapshot,
            chat_a,
            feed.in_flight_uploads_for(chat_a),
        );
        let (_, text, _) = banner.expect("in-flight upload banner must remain visible");
        assert!(text.contains("Загрузка файлов: 1"));
    }

    #[test]
    fn outbox_renders_status_and_retry_click_emits_retry_command() {
        let chat_id = Uuid::new_v4();
        let sending_id = Uuid::new_v4();
        let failed_id = Uuid::new_v4();
        let snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            outbox: vec![
                OutboxItemView {
                    client_msg_id: sending_id,
                    chat_id,
                    body: "Отправляется...".to_string(),
                    reply_to_id: None,
                    attachment_ids: Vec::new(),
                    created_at: chrono::Utc::now(),
                    status: OutboxStatus::Sending,
                },
                OutboxItemView {
                    client_msg_id: failed_id,
                    chat_id,
                    body: "Не доставлено".to_string(),
                    reply_to_id: None,
                    attachment_ids: Vec::new(),
                    created_at: chrono::Utc::now(),
                    status: OutboxStatus::Failed {
                        error: "Сеть недоступна".to_string(),
                        retryable: true,
                    },
                },
            ],
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let viewport = Viewport::new(800, 600, 1.0);

        feed.sync_from_snapshot(&snapshot);
        let mut list = DrawList::new();
        list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snapshot, area, viewport);
        }
        assert_eq!(feed.layout.outbox_retry_hits.len(), 1);
        let (hit_id, retry_r) = feed.layout.outbox_retry_hits[0];
        assert_eq!(hit_id, failed_id);

        let (actions, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: retry_r.x + retry_r.w * 0.5,
                y_dp: retry_r.y + retry_r.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::RetryOutbox { client_msg_id })
                    if *client_msg_id == failed_id
            )),
            "clicking retry button must emit CoreCommand::RetryOutbox, got {actions:?}"
        );
    }

    #[test]
    fn tick_animations_advances_1000ms_gif_in_single_tick() {
        let mut feed = ChatFeedState::new();
        let att_id = Uuid::new_v4();
        feed.gif_anims.insert(
            att_id,
            GifAnimState {
                frame_idx: 0,
                elapsed_ms: 0.0,
                uploaded_frame_idx: Some(0),
                frame_delays: vec![1000, 1000],
            },
        );
        feed.visible_animated_gifs.insert(att_id);

        assert_eq!(
            feed.next_animation_wake(),
            Some(std::time::Duration::from_millis(1000))
        );
        assert!(
            feed.tick_animations(1.0),
            "1.0s tick must advance a 1000ms GIF frame in a single step"
        );
        let anim = feed.gif_anims.get(&att_id).expect("gif anim must exist");
        assert_eq!(anim.frame_idx, 1);
    }

    #[test]
    fn status_banner_displays_when_local_error_is_none_and_can_be_dismissed() {
        let chat_id = Uuid::new_v4();
        let mut snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            status_banner: Some("Failed to import GIF: payload too large".to_string()),
            status_banner_seq: 1,
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snapshot);

        assert!(feed.local_error.is_none());
        let active = feed.active_status_banner(&snapshot);
        assert_eq!(active, Some("Failed to import GIF: payload too large"));

        let banner = crate::chat_overlays::composer_banner_info(
            feed.local_error.as_deref(),
            active,
            feed.editing_message_id,
            feed.reply_to,
            &snapshot,
            chat_id,
            0,
        );
        let (_, text, color) = banner.expect("status banner must be returned");
        assert_eq!(text, "Failed to import GIF: payload too large");
        assert_eq!(color, palette::ERROR);

        // Dismissing via BannerClose hides the current status_banner_seq.
        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);
        feed.layout.banner_close_rect = Some(Rect::new(600.0, 400.0, 20.0, 20.0));
        let _ = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: 610.0,
                y_dp: 410.0,
                modifiers: crate::Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert_eq!(feed.active_status_banner(&snapshot), None);

        // A new status banner with an incremented seq reappears.
        snapshot.status_banner_seq = 2;
        feed.sync_from_snapshot(&snapshot);
        assert_eq!(
            feed.active_status_banner(&snapshot),
            Some("Failed to import GIF: payload too large")
        );
    }

    #[test]
    fn prepend_anchor_compensates_measured_height_delta_when_scrolled_up() {
        let chat_id = Uuid::new_v4();
        let sender_a = Uuid::new_v4();
        let sender_b = Uuid::new_v4();
        let base_time = chrono::Utc::now();

        let make_msg = |seq: i64, sender_id: Uuid, attachments: Vec<AttachmentDto>| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: format!("message {seq}"),
            attachments,
            reactions: Vec::new(),
            created_at: base_time + chrono::Duration::minutes(seq * 10),
            edited_at: None,
            deleted_at: None,
        };
        let make_file_att = |idx: usize| AttachmentDto {
            id: Uuid::new_v4(),
            chat_id,
            uploader_id: sender_a,
            kind: AttachmentKind::File,
            original_filename: format!("doc_{idx}.pdf"),
            mime_type: "application/pdf".to_string(),
            size_bytes: 2048,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: base_time,
        };

        let initial_messages: Vec<MessageDto> = (10..22)
            .map(|seq| {
                let sender = if seq % 2 == 0 { sender_a } else { sender_b };
                make_msg(seq, sender, Vec::new())
            })
            .collect();
        let anchor_id = initial_messages[0].id;

        let mut snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: initial_messages,
            ..AppStateSnapshot::default()
        };

        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        let mut list = DrawList::new();
        let mut feed = ChatFeedState::new();

        let render_frame =
            |feed: &mut ChatFeedState,
             snapshot: &AppStateSnapshot,
             list: &mut DrawList,
             ts: &mut TextSystem,
             icons: &mut IconRasterizer,
             avatars: &mut crate::avatar_cache::AvatarTextureCache| {
                list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
                ts.begin_frame(list);
                let mut ctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars,
                };
                feed.render(&mut ctx, snapshot, area, viewport);
            };

        // Initial render + scroll near the top of the feed (disengaging stick_to_bottom).
        feed.sync_from_snapshot(&snapshot);
        render_frame(
            &mut feed,
            &snapshot,
            &mut list,
            &mut ts,
            &mut icons,
            &mut avatars,
        );
        assert!(
            feed.scroll.max_scroll_dp() > 40.0,
            "initial feed must be scrollable"
        );

        feed.stick_to_bottom = false;
        feed.pending_scroll_to_bottom = false;
        feed.scroll.jump_to(20.0);
        render_frame(
            &mut feed,
            &snapshot,
            &mut list,
            &mut ts,
            &mut icons,
            &mut avatars,
        );

        let anchor_screen_before = feed.y_offsets[0] - feed.scroll.offset_dp(1.0);

        // Prepend 3 older messages whose actual rendered height (4 file cards each)
        // significantly exceeds estimate_message_height (which adds file card height once).
        let mut prepended: Vec<MessageDto> = (7..10)
            .map(|seq| {
                let sender = if seq % 2 == 0 { sender_a } else { sender_b };
                let atts = (0..4).map(make_file_att).collect();
                make_msg(seq, sender, atts)
            })
            .collect();
        let last_prepended = prepended[2].clone();
        prepended.extend(snapshot.messages.iter().cloned());
        snapshot.messages = prepended;

        feed.sync_from_snapshot(&snapshot);
        assert_eq!(feed.pending_prepend_anchor, Some(anchor_id));

        // Frame after prepend: estimates shift scroll, then overscan renders and measures
        // prepended messages above the viewport, triggering above_viewport_delta compensation.
        render_frame(
            &mut feed,
            &snapshot,
            &mut list,
            &mut ts,
            &mut icons,
            &mut avatars,
        );
        assert!(
            feed.needs_extra_frame,
            "measuring prepended messages with non-zero height delta must request an extra frame"
        );

        let width_bucket = (feed.layout.feed_viewport_rect.w / 16.0).round().max(1.0) as u32;
        let sig = message_height_sig(&last_prepended, false);
        let measured = feed
            .cached_heights
            .get(&(last_prepended.id, width_bucket, false, sig))
            .copied()
            .expect("last prepended message must be measured and cached");
        let estimated = estimate_message_height(&last_prepended, false);
        assert!(
            (measured - estimated).abs() > 40.0,
            "test precondition: measured ({measured}) must diverge from estimate ({estimated})"
        );

        // Settlement frame: anchor screen position must match pre-prepend position with no jump.
        feed.needs_extra_frame = false;
        render_frame(
            &mut feed,
            &snapshot,
            &mut list,
            &mut ts,
            &mut icons,
            &mut avatars,
        );
        let anchor_idx = snapshot
            .messages
            .iter()
            .position(|m| m.id == anchor_id)
            .expect("anchor message must remain in snapshot");
        let anchor_screen_after = feed.y_offsets[anchor_idx] - feed.scroll.offset_dp(1.0);
        assert!(
            (anchor_screen_after - anchor_screen_before).abs() < 1.0,
            "anchor jumped after prepend height measurement: before={anchor_screen_before}, after={anchor_screen_after}"
        );
    }

    #[test]
    fn banner_close_cancels_edit_and_clears_composer() {
        let chat_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snapshot);
        feed.editing_message_id = Some(msg_id);
        feed.composer.set_value("Original message being edited");
        feed.layout.banner_close_rect = Some(Rect::new(600.0, 400.0, 20.0, 20.0));

        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);
        let _ = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: 610.0,
                y_dp: 410.0,
                modifiers: crate::Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );

        assert_eq!(feed.editing_message_id, None);
        assert!(
            feed.composer.value().is_empty(),
            "cancelling edit via banner close must clear composer text"
        );
    }

    #[test]
    fn switching_chat_while_editing_clears_composer_and_edit_state() {
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let snap_a = AppStateSnapshot {
            selected_chat_id: Some(chat_a),
            ..AppStateSnapshot::default()
        };
        let snap_b = AppStateSnapshot {
            selected_chat_id: Some(chat_b),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snap_a);
        feed.editing_message_id = Some(msg_id);
        feed.composer.set_value("Edited message from chat A");

        feed.sync_from_snapshot(&snap_b);

        assert_eq!(feed.editing_message_id, None);
        assert!(
            feed.composer.value().is_empty(),
            "switching chats while editing must clear composer text"
        );

        // Non-editing draft text is preserved across chat switch.
        feed.composer.set_value("Unsent draft");
        feed.sync_from_snapshot(&snap_a);
        assert_eq!(feed.composer.value(), "Unsent draft");
    }

    #[test]
    fn banner_close_cancels_reply_without_clearing_composer_draft() {
        let chat_id = Uuid::new_v4();
        let reply_msg_id = Uuid::new_v4();
        let snapshot = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snapshot);
        feed.reply_to = Some(reply_msg_id);
        feed.composer.set_value("My unsent draft");
        feed.layout.banner_close_rect = Some(Rect::new(600.0, 400.0, 20.0, 20.0));

        let mut ts = TextSystem::without_fallback();
        let area = Rect::new(0.0, 0.0, 640.0, 480.0);
        let viewport = Viewport::new(640, 480, 1.0);
        let _ = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: 610.0,
                y_dp: 410.0,
                modifiers: crate::Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );

        assert_eq!(feed.reply_to, None);
        assert_eq!(
            feed.composer.value(),
            "My unsent draft",
            "cancelling reply via banner close must preserve user draft"
        );
    }

    #[test]
    fn no_chat_selected_renders_local_error_banner_and_allows_dismiss() {
        let snapshot = AppStateSnapshot {
            selected_chat_id: None,
            ..AppStateSnapshot::default()
        };
        let mut feed = ChatFeedState::new();
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let viewport = Viewport::new(800, 600, 1.0);

        // Baseline render with no local_error: banner_close_rect must be None.
        let mut baseline_list = DrawList::new();
        baseline_list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
        ts.begin_frame(&mut baseline_list);
        {
            let mut ctx = RenderCtx {
                list: &mut baseline_list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snapshot, area, viewport);
        }
        assert!(feed.layout.banner_close_rect.is_none());

        // Set local_error (e.g. file drop rejected with no selected chat) and render.
        feed.local_error = Some("Выберите чат, чтобы отправить файл".to_string());
        let mut err_list = DrawList::new();
        err_list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
        ts.begin_frame(&mut err_list);
        {
            let mut ctx = RenderCtx {
                list: &mut err_list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snapshot, area, viewport);
        }
        let close_r = feed
            .layout
            .banner_close_rect
            .expect("no-chat view must render dismissible local_error banner");
        assert!(
            close_r.x >= area.x
                && close_r.y >= area.y
                && close_r.right() <= area.right()
                && close_r.bottom() <= area.bottom(),
            "error banner close button must lie within chat area: {close_r:?}"
        );

        // Clicking banner close dismisses local_error.
        let _ = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: close_r.x + close_r.w * 0.5,
                y_dp: close_r.y + close_r.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            area,
            viewport,
        );
        assert_eq!(feed.local_error, None);
    }

    #[test]
    fn chat_feed_survival_shows_thumbhash_size_badge_and_click_sends_user_initiated() {
        assert_eq!(
            format_survival_media_badge(true, 1_468_006),
            format!("GIF · {}", format_bytes(1_468_006))
        );
        assert_eq!(format_survival_media_badge(true, 0), "GIF · Загрузить");
        assert_eq!(format_survival_media_badge(false, 0), "Фото · Загрузить");

        let chat_id = Uuid::from_u128(0x20);
        let me_id = Uuid::from_u128(0x01);
        let att_id = Uuid::from_u128(0xA1);
        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Сергей".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: chrono::Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            effective_network_mode: EffectiveNetworkMode::Survival,
            ..AppStateSnapshot::default()
        };
        snap.chats.push(ChatSummaryView {
            id: chat_id,
            kind: rudis_proto::ChatKind::Dm,
            title: "Алексей".to_string(),
            raw_title: None,
            member_count: 2,
            unread_count: 0,
            last_msg_seq: 1,
            last_read_seq: 1,
            last_message_preview: None,
            last_message_at: None,
            muted_until: None,
            peer_user_id: Some(Uuid::from_u128(0x02)),
            peer_online: true,
            active_call_id: None,
            my_role: Some(ChatMemberRole::Member),
        });
        // Valid minimal thumbhash payload.
        let thumbhash_rgba = vec![0x80u8; 4 * 4 * 4];
        let thumb = rudis_media::encode_thumbhash(&thumbhash_rgba, 4, 4).ok();
        let peer_id = Uuid::from_u128(0x02);
        let now = chrono::Utc::now();
        snap.messages.push(MessageDto {
            id: Uuid::from_u128(0xB1),
            chat_id,
            seq: 1,
            sender_id: peer_id,
            body: "Смотри гифку".to_string(),
            client_msg_id: Uuid::from_u128(0xC1),
            reply_to_id: None,
            attachments: vec![AttachmentDto {
                id: att_id,
                chat_id,
                uploader_id: peer_id,
                kind: AttachmentKind::Image,
                mime_type: "image/gif".to_string(),
                original_filename: "cat.gif".to_string(),
                size_bytes: 1_468_006,
                width: Some(320),
                height: Some(240),
                thumbhash: thumb,
                sha256: None,
                source_gif_key: None,
                created_at: now,
            }],
            reactions: vec![],
            created_at: now,
            edited_at: None,
            deleted_at: None,
        });

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(2560, 1440, 1.333);
        let area = Rect::new(260.0, 0.0, 1200.0, 900.0);
        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snap, area, vp);
        }

        // Survival mode must pause auto-loading (no user_initiated: false commands).
        let auto_cmds = feed.drain_pending_commands();
        assert!(
            auto_cmds.is_empty(),
            "Survival mode must not auto-request image previews: {auto_cmds:?}"
        );
        let (_, img_rect) = feed
            .layout
            .image_hits
            .iter()
            .find(|(id, _)| *id == att_id)
            .copied()
            .expect("image hit rect must be recorded");

        // Click on the unloaded GIF card emits user_initiated: true.
        let (actions, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: img_rect.x + img_rect.w * 0.5,
                y_dp: img_rect.y + img_rect.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &mut ts,
            area,
            vp,
        );
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::RequestImagePreview {
                attachment_id: att_id,
                user_initiated: true,
            }))
        );
        assert!(
            feed.image_viewer_attachment.is_none(),
            "Survival tap-to-load should load inline before opening lightbox"
        );
    }

    #[test]
    fn chat_feed_renders_resumable_download_progress_percent() {
        assert_eq!(format_download_progress_label(Some(0)), "Загрузка 0%");
        assert_eq!(format_download_progress_label(Some(42)), "Загрузка 42%");
        assert_eq!(format_download_progress_label(Some(100)), "Загрузка 100%");
        assert_eq!(format_download_progress_label(Some(180)), "Загрузка 100%");
        assert_eq!(format_download_progress_label(None), "Загрузка…");

        let chat_id = Uuid::from_u128(0x21);
        let me_id = Uuid::from_u128(0x01);
        let img_id = Uuid::from_u128(0xA2);
        let file_id = Uuid::from_u128(0xA3);
        let file_over_id = Uuid::from_u128(0xA4);

        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Сергей".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: chrono::Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            effective_network_mode: EffectiveNetworkMode::Survival,
            ..AppStateSnapshot::default()
        };
        snap.chats.push(ChatSummaryView {
            id: chat_id,
            kind: rudis_proto::ChatKind::Dm,
            title: "Алексей".to_string(),
            raw_title: None,
            member_count: 2,
            unread_count: 0,
            last_msg_seq: 1,
            last_read_seq: 1,
            last_message_preview: None,
            last_message_at: None,
            muted_until: None,
            peer_user_id: Some(Uuid::from_u128(0x02)),
            peer_online: true,
            active_call_id: None,
            my_role: Some(ChatMemberRole::Member),
        });
        snap.attachment_states.insert(
            img_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(42),
            },
        );
        snap.attachment_states.insert(
            file_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(0),
            },
        );
        snap.attachment_states.insert(
            file_over_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(180),
            },
        );
        let peer_id = Uuid::from_u128(0x02);
        let now = chrono::Utc::now();
        snap.messages.push(MessageDto {
            id: Uuid::from_u128(0xB2),
            chat_id,
            seq: 1,
            sender_id: peer_id,
            body: "Загружаем вложения".to_string(),
            client_msg_id: Uuid::from_u128(0xC2),
            reply_to_id: None,
            attachments: vec![
                AttachmentDto {
                    id: img_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::Image,
                    mime_type: "image/webp".to_string(),
                    original_filename: "photo.webp".to_string(),
                    size_bytes: 512_000,
                    width: Some(320),
                    height: Some(200),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                },
                AttachmentDto {
                    id: file_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::File,
                    mime_type: "application/octet-stream".to_string(),
                    original_filename: "empty.bin".to_string(),
                    size_bytes: 0,
                    width: None,
                    height: None,
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                },
                AttachmentDto {
                    id: file_over_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::File,
                    mime_type: "application/zip".to_string(),
                    original_filename: "archive.zip".to_string(),
                    size_bytes: 2_400_000,
                    width: None,
                    height: None,
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                },
            ],
            reactions: vec![],
            created_at: now,
            edited_at: None,
            deleted_at: None,
        });

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(2560, 1440, 1.333);
        let area = Rect::new(260.0, 0.0, 1200.0, 900.0);
        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snap, area, vp);
        }
        assert!(feed.layout.image_hits.iter().any(|(id, _)| *id == img_id));
        assert!(
            feed.layout
                .file_hits
                .iter()
                .any(|(id, _, _)| *id == file_id)
        );
        assert!(
            feed.layout
                .file_hits
                .iter()
                .any(|(id, _, _)| *id == file_over_id)
        );
    }

    #[test]
    fn chat_feed_survival_promotes_degraded_gif_after_chat_switch_a_b_a() {
        let chat_a = Uuid::from_u128(0x31);
        let chat_b = Uuid::from_u128(0x32);
        let me_id = Uuid::from_u128(0x01);
        let peer_id = Uuid::from_u128(0x02);
        let degraded_gif_id = Uuid::from_u128(0xB1);
        let unloaded_gif_id = Uuid::from_u128(0xB2);
        let now = chrono::Utc::now();

        let make_chat = |id: Uuid, title: &str| ChatSummaryView {
            id,
            kind: rudis_proto::ChatKind::Dm,
            title: title.to_string(),
            raw_title: None,
            member_count: 2,
            unread_count: 0,
            last_msg_seq: 1,
            last_read_seq: 1,
            last_message_preview: None,
            last_message_at: None,
            muted_until: None,
            peer_user_id: Some(peer_id),
            peer_online: true,
            active_call_id: None,
            my_role: Some(ChatMemberRole::Member),
        };

        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Сергей".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: now,
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_a),
            effective_network_mode: EffectiveNetworkMode::Survival,
            ..AppStateSnapshot::default()
        };
        snap.chats.push(make_chat(chat_a, "Чат A"));
        snap.chats.push(make_chat(chat_b, "Чат B"));
        snap.messages.push(rudis_proto::MessageDto {
            id: Uuid::from_u128(0xC1),
            chat_id: chat_a,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::from_u128(0xC101),
            reply_to_id: None,
            body: String::new(),
            attachments: vec![
                AttachmentDto {
                    id: degraded_gif_id,
                    chat_id: chat_a,
                    uploader_id: peer_id,
                    kind: AttachmentKind::Image,
                    mime_type: "image/gif".to_string(),
                    original_filename: "degraded.gif".to_string(),
                    size_bytes: 256_000,
                    width: Some(320),
                    height: Some(240),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                },
                AttachmentDto {
                    id: unloaded_gif_id,
                    chat_id: chat_a,
                    uploader_id: peer_id,
                    kind: AttachmentKind::Image,
                    mime_type: "image/gif".to_string(),
                    original_filename: "unloaded.gif".to_string(),
                    size_bytes: 512_000,
                    width: Some(320),
                    height: Some(240),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                },
            ],
            reactions: vec![],
            created_at: now,
            edited_at: None,
            deleted_at: None,
        });
        snap.decoded_images.insert(
            degraded_gif_id,
            Arc::new(DecodedRgba {
                w: 2,
                h: 2,
                has_alpha: false,
                rgba: vec![255; 16],
                frames: Vec::new(),
            }),
        );
        snap.attachment_states.insert(
            degraded_gif_id,
            AttachmentLoadState::Ready { local_path: None },
        );

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(2560, 1440, 1.333);
        let area = Rect::new(260.0, 0.0, 1200.0, 900.0);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();

        let render_once =
            |feed: &mut ChatFeedState,
             snap: &AppStateSnapshot,
             ts: &mut TextSystem,
             icons: &mut IconRasterizer,
             avatars: &mut crate::avatar_cache::AvatarTextureCache| {
                let mut list = DrawList::new();
                list.begin(vp.width_px, vp.height_px, vp.scale, None);
                ts.begin_frame(&mut list);
                let mut ctx = RenderCtx {
                    list: &mut list,
                    ts,
                    icons,
                    avatars,
                };
                feed.render(&mut ctx, snap, area, vp);
                feed.drain_pending_commands()
            };

        // Chat A: degraded GIF emits PromoteStatic, unloaded GIF is NOT auto-requested.
        let cmds_a1 = render_once(&mut feed, &snap, &mut ts, &mut icons, &mut avatars);
        assert!(cmds_a1.contains(&CoreCommand::RequestImagePreview {
            attachment_id: degraded_gif_id,
            user_initiated: false,
        }));
        assert!(!cmds_a1.iter().any(|c| matches!(
            c,
            CoreCommand::RequestImagePreview { attachment_id, .. } if *attachment_id == unloaded_gif_id
        )));

        // Switch to Chat B.
        snap.selected_chat_id = Some(chat_b);
        let cmds_b = render_once(&mut feed, &snap, &mut ts, &mut icons, &mut avatars);
        assert!(cmds_b.is_empty());

        // Return to Chat A with GIF still degraded -> PromoteStatic must trigger again.
        snap.selected_chat_id = Some(chat_a);
        let cmds_a2 = render_once(&mut feed, &snap, &mut ts, &mut icons, &mut avatars);
        assert!(cmds_a2.contains(&CoreCommand::RequestImagePreview {
            attachment_id: degraded_gif_id,
            user_initiated: false,
        }));
        assert!(!cmds_a2.iter().any(|c| matches!(
            c,
            CoreCommand::RequestImagePreview { attachment_id, .. } if *attachment_id == unloaded_gif_id
        )));
    }

    #[test]
    fn sync_from_snapshot_clears_edit_and_composer_when_edited_message_is_deleted() {
        let chat_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        let now = chrono::Utc::now();

        let mut snap = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![MessageDto {
                id: msg_id,
                chat_id,
                seq: 1,
                sender_id,
                client_msg_id: Uuid::new_v4(),
                reply_to_id: None,
                body: "Исходный текст".to_string(),
                attachments: Vec::new(),
                reactions: Vec::new(),
                created_at: now,
                edited_at: None,
                deleted_at: None,
            }],
            ..AppStateSnapshot::default()
        };

        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snap);
        feed.editing_message_id = Some(msg_id);
        feed.composer.set_value("Редактируемый текст");

        // Still active while message is not deleted.
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.editing_message_id, Some(msg_id));
        assert_eq!(feed.composer.value(), "Редактируемый текст");

        // Deleting the edited message clears edit mode and composer text.
        snap.messages[0].deleted_at = Some(chrono::Utc::now());
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.editing_message_id, None);
        assert!(feed.composer.value().is_empty());
    }

    #[test]
    fn sync_from_snapshot_clears_reply_but_preserves_composer_text_when_replied_message_is_deleted()
    {
        let chat_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        let now = chrono::Utc::now();

        let mut snap = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![MessageDto {
                id: msg_id,
                chat_id,
                seq: 1,
                sender_id,
                client_msg_id: Uuid::new_v4(),
                reply_to_id: None,
                body: "Сообщение для ответа".to_string(),
                attachments: Vec::new(),
                reactions: Vec::new(),
                created_at: now,
                edited_at: None,
                deleted_at: None,
            }],
            ..AppStateSnapshot::default()
        };

        let mut feed = ChatFeedState::new();
        feed.sync_from_snapshot(&snap);
        feed.reply_to = Some(msg_id);
        feed.composer.set_value("Черновик ответа");

        // Still active while message is not deleted.
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.reply_to, Some(msg_id));
        assert_eq!(feed.composer.value(), "Черновик ответа");

        // Deleting the replied-to message clears reply_to while keeping composer text.
        snap.messages[0].deleted_at = Some(chrono::Utc::now());
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.reply_to, None);
        assert_eq!(feed.composer.value(), "Черновик ответа");
    }

    #[test]
    fn desktop_lightbox_requests_original_when_only_preview_is_decoded() {
        let chat_id = Uuid::from_u128(0x55);
        let me_id = Uuid::from_u128(0x01);
        let att_id = Uuid::from_u128(0xAA55);
        let now = chrono::Utc::now();

        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Me".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: now,
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            messages: vec![MessageDto {
                id: Uuid::from_u128(0xBB55),
                chat_id,
                seq: 1,
                sender_id: me_id,
                client_msg_id: Uuid::from_u128(0xCC55),
                reply_to_id: None,
                body: String::new(),
                attachments: vec![AttachmentDto {
                    id: att_id,
                    chat_id,
                    uploader_id: me_id,
                    kind: rudis_proto::AttachmentKind::Image,
                    original_filename: "photo.webp".to_string(),
                    mime_type: "image/webp".to_string(),
                    size_bytes: 250_000,
                    width: Some(1920),
                    height: Some(1080),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                }],
                reactions: Vec::new(),
                created_at: now,
                edited_at: None,
                deleted_at: None,
            }],
            ..AppStateSnapshot::default()
        };
        snap.decoded_images.insert(
            att_id,
            Arc::new(DecodedRgba {
                w: 480,
                h: 270,
                has_alpha: false,
                rgba: vec![255; 480 * 270 * 4],
                frames: Vec::new(),
            }),
        );
        snap.decoded_image_is_preview.insert(att_id);

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(800, 600, 1.0);
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snap, area, vp);
        }

        let (_, img_rect) = feed
            .layout
            .image_hits
            .iter()
            .find(|(id, _)| *id == att_id)
            .copied()
            .expect("image hit rect must be recorded");

        // Opening lightbox while only 480px preview is cached requests the full original.
        let (actions, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: img_rect.x + img_rect.w * 0.5,
                y_dp: img_rect.y + img_rect.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &mut ts,
            area,
            vp,
        );
        assert_eq!(feed.image_viewer_attachment, Some(att_id));
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::RequestImageOriginal {
                attachment_id: att_id,
            }))
        );

        // Once original is loaded (preview flag cleared), reopening lightbox does not re-request.
        feed.close_overlays();
        snap.decoded_image_is_preview.remove(&att_id);
        let (actions_full, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: img_rect.x + img_rect.w * 0.5,
                y_dp: img_rect.y + img_rect.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &mut ts,
            area,
            vp,
        );
        assert_eq!(feed.image_viewer_attachment, Some(att_id));
        assert!(
            !actions_full.contains(&UiAction::Core(CoreCommand::RequestImageOriginal {
                attachment_id: att_id,
            }))
        );
    }

    #[test]
    fn sync_from_snapshot_closes_image_viewer_on_chat_change() {
        let chat_a = Uuid::from_u128(0x61);
        let chat_b = Uuid::from_u128(0x62);
        let att_id = Uuid::from_u128(0x63);

        let mut feed = ChatFeedState::new();
        let mut snap = AppStateSnapshot {
            selected_chat_id: Some(chat_a),
            ..AppStateSnapshot::default()
        };
        feed.sync_from_snapshot(&snap);
        feed.image_viewer_attachment = Some(att_id);

        // Staying in the same chat preserves the open lightbox.
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.image_viewer_attachment, Some(att_id));

        // Switching to another chat closes the lightbox.
        snap.selected_chat_id = Some(chat_b);
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.image_viewer_attachment, None);

        // Clearing selected_chat_id (kick / chat deletion) also closes the lightbox.
        feed.image_viewer_attachment = Some(att_id);
        snap.selected_chat_id = None;
        feed.sync_from_snapshot(&snap);
        assert_eq!(feed.image_viewer_attachment, None);
    }

    #[test]
    fn survival_click_on_loading_image_emits_cancel_image_preview() {
        let chat_id = Uuid::from_u128(0x71);
        let me_id = Uuid::from_u128(0x01);
        let att_id = Uuid::from_u128(0x72);
        let now = chrono::Utc::now();
        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Me".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: now,
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            effective_network_mode: rudis_proto::EffectiveNetworkMode::Survival,
            messages: vec![MessageDto {
                id: Uuid::from_u128(0x73),
                chat_id,
                seq: 1,
                sender_id: me_id,
                client_msg_id: Uuid::from_u128(0xC073),
                reply_to_id: None,
                body: String::new(),
                attachments: vec![AttachmentDto {
                    id: att_id,
                    chat_id,
                    uploader_id: me_id,
                    kind: rudis_proto::AttachmentKind::Image,
                    original_filename: "photo.png".to_string(),
                    mime_type: "image/png".to_string(),
                    size_bytes: 120_000,
                    width: Some(800),
                    height: Some(600),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                }],
                reactions: Vec::new(),
                created_at: now,
                edited_at: None,
                deleted_at: None,
            }],
            ..AppStateSnapshot::default()
        };
        snap.attachment_states.insert(
            att_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(35),
            },
        );

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(2560, 1440, 1.333);
        let area = Rect::new(260.0, 0.0, 1200.0, 900.0);
        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snap, area, vp);
        }

        let (_, img_rect) = feed
            .layout
            .image_hits
            .iter()
            .find(|(id, _)| *id == att_id)
            .copied()
            .expect("image hit rect must be recorded");

        let (actions, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: img_rect.x + img_rect.w * 0.5,
                y_dp: img_rect.y + img_rect.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &mut ts,
            area,
            vp,
        );
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::CancelImagePreview {
                attachment_id: att_id,
            })),
            "clicking a Loading attachment must emit CancelImagePreview: {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::RequestImagePreview { attachment_id, .. })
                    if *attachment_id == att_id
            )),
            "clicking a Loading attachment must not emit a duplicate RequestImagePreview"
        );
        assert!(feed.image_viewer_attachment.is_none());
    }

    #[test]
    fn normal_click_on_loading_image_opens_lightbox_without_cancel() {
        let chat_id = Uuid::from_u128(0x74);
        let me_id = Uuid::from_u128(0x01);
        let att_id = Uuid::from_u128(0x75);
        let now = chrono::Utc::now();
        let mut snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("me".to_string()),
                display_name: "Me".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: now,
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            effective_network_mode: rudis_proto::EffectiveNetworkMode::Normal,
            messages: vec![MessageDto {
                id: Uuid::from_u128(0x76),
                chat_id,
                seq: 1,
                sender_id: me_id,
                client_msg_id: Uuid::from_u128(0xC076),
                reply_to_id: None,
                body: String::new(),
                attachments: vec![AttachmentDto {
                    id: att_id,
                    chat_id,
                    uploader_id: me_id,
                    kind: rudis_proto::AttachmentKind::Image,
                    original_filename: "photo.png".to_string(),
                    mime_type: "image/png".to_string(),
                    size_bytes: 120_000,
                    width: Some(800),
                    height: Some(600),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: now,
                }],
                reactions: Vec::new(),
                created_at: now,
                edited_at: None,
                deleted_at: None,
            }],
            ..AppStateSnapshot::default()
        };
        snap.attachment_states.insert(
            att_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(35),
            },
        );

        let mut feed = ChatFeedState::new();
        let vp = Viewport::new(2560, 1440, 1.333);
        let area = Rect::new(260.0, 0.0, 1200.0, 900.0);
        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = crate::avatar_cache::AvatarTextureCache::new();
        ts.begin_frame(&mut list);
        {
            let mut ctx = RenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                avatars: &mut avatars,
            };
            feed.render(&mut ctx, &snap, area, vp);
        }

        let (_, img_rect) = feed
            .layout
            .image_hits
            .iter()
            .find(|(id, _)| *id == att_id)
            .copied()
            .expect("image hit rect must be recorded");

        let (actions, _) = feed.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: img_rect.x + img_rect.w * 0.5,
                y_dp: img_rect.y + img_rect.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &mut ts,
            area,
            vp,
        );
        assert!(
            !actions.contains(&UiAction::Core(CoreCommand::CancelImagePreview {
                attachment_id: att_id,
            })),
            "clicking a Loading attachment in Normal mode must not emit CancelImagePreview: {actions:?}"
        );
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::RequestImagePreview {
                attachment_id: att_id,
                user_initiated: true,
            })),
            "clicking a Loading attachment in Normal mode must request preview: {actions:?}"
        );
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::RequestImageOriginal {
                attachment_id: att_id,
            })),
            "clicking a Loading attachment in Normal mode must request original: {actions:?}"
        );
        assert_eq!(feed.image_viewer_attachment, Some(att_id));
    }

    #[test]
    fn failed_attachment_center_pill_shows_error_retry_label() {
        let failed = AttachmentLoadState::Failed("network timeout".to_string());
        let label = format_attachment_center_pill_label(Some(&failed), false, 64_000);
        assert_eq!(label, "Ошибка · повторить");
        assert!(label.contains("Ошибка"));

        let gif_failed = format_attachment_center_pill_label(Some(&failed), true, 1_468_006);
        assert_eq!(gif_failed, "Ошибка · повторить");
    }
}
