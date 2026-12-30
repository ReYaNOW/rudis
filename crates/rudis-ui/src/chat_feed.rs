//! Virtualized center chat feed: header, message list with reply quotes,
//! markdown (`**bold**`, `` `code` ``, fenced code blocks), strict `http`/`https`
//! links, WebP image previews with ThumbHash & full-screen viewer, file cards,
//! emoji reactions, RBAC hover actions (Spec §4.3), composer with attachment
//! menu, and 64-emoji vendored picker.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rudis_core::ui_contract::{
    AppStateSnapshot, AttachmentLoadState, ChatSummaryView, CoreCommand,
};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_media::{DecodedRgba, decode_thumbhash_premul};
use rudis_proto::{
    AttachmentDto, AttachmentKind, AttachmentUploadMode, ChatMemberRole, LinkPreviewDto, MessageDto,
};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::chat_mentions::{
    MentionKeyOutcome, MentionMouseOutcome, MentionPopupState, apply_mention_insertion, mentions_me,
};
use crate::chat_overlays::{
    ChatButton, ComposerRenderState, OverlayDrawCtx, ViewerImage, chat_feed_desired_cursor,
    chat_overlays_desired_cursor, estimate_message_height, find_attachment, format_bytes,
    hit_attach_button, hit_chat_button, hit_empty_button, hit_viewer_button, image_preview_size,
    render_attach_menu, render_chat_header, render_composer_bar, render_file_card,
    render_image_viewer_shell, render_no_chat_selected,
};
pub use crate::chat_overlays::{
    InlineToken, MESSAGE_GROUP_WINDOW_SECS, MessageBlock, VENDORED_EMOJIS, can_delete_message,
    can_edit_message, is_message_grouped, is_safe_http_url, parse_message_blocks,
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
use crate::sidebar::{
    IconPillStyle, PROFILE_BAR_HEIGHT_DP, draw_avatar, draw_icon_pill, format_short_time,
};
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

/// Side-effect outcomes emitted by [`ChatFeedState`] for [`crate::UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatFeedOutcome {
    None,
    OpenSearch,
    ToggleMembers,
    OpenNewDm,
    OpenNewGroup,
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
    pub link_hits: Vec<(Rect, String)>,
    pub reaction_hits: Vec<(Uuid, String, Rect)>,
    pub image_hits: Vec<(Uuid, Rect)>,
    pub gif_star_hits: Vec<GifAttachmentStarHit>,
    pub file_hits: Vec<(Uuid, String, Rect)>,
    pub hover_actions: Vec<HoverActionHit>,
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

/// Local UI state for the center chat feed, composer, emoji picker, and viewer.
pub struct ChatFeedState {
    pub scroll: ScrollArea,
    pub composer: TextInput,
    pub reply_to: Option<Uuid>,
    pub editing_message_id: Option<Uuid>,
    pub local_error: Option<String>,
    pub attach_menu_open: bool,
    pub emoji_picker: Option<EmojiPickerTarget>,
    pub picker: GifEmojiPickerState,
    pub image_viewer_attachment: Option<Uuid>,
    pub mention_popup: MentionPopupState,
    pub hovered_message_id: Option<Uuid>,
    hovered_image_id: Option<Uuid>,
    hovered_gif_star_id: Option<Uuid>,
    hovered_btn: Option<ChatButton>,
    hovered_file_id: Option<Uuid>,
    last_chat_id: Option<Uuid>,
    last_load_older_seq: Option<i64>,
    cached_heights: HashMap<(Uuid, u32, bool, usize), f32>,
    y_offsets: Vec<f32>,
    next_tex_id: u32,
    thumbhash_textures: HashMap<Uuid, Option<CachedTexture>>,
    decoded_textures: HashMap<Uuid, (TextureId, usize)>,
    gif_anims: HashMap<Uuid, GifAnimState>,
    visible_animated_gifs: HashSet<Uuid>,
    pending_free_textures: Vec<TextureId>,
    requested_attachments: HashSet<Uuid>,
    requested_preview_urls: HashSet<String>,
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
            composer: TextInput::multiline("Написать сообщение...")
                .with_font_size(COMPOSER_FONT_SIZE)
                .with_padding(COMPOSER_TEXT_PAD_X, COMPOSER_TEXT_PAD_Y),
            reply_to: None,
            editing_message_id: None,
            local_error: None,
            attach_menu_open: false,
            emoji_picker: None,
            picker: GifEmojiPickerState::new(),
            image_viewer_attachment: None,
            mention_popup: MentionPopupState::default(),
            hovered_message_id: None,
            hovered_image_id: None,
            hovered_gif_star_id: None,
            hovered_btn: None,
            hovered_file_id: None,
            last_chat_id: None,
            last_load_older_seq: None,
            cached_heights: HashMap::new(),
            y_offsets: Vec::new(),
            next_tex_id: UI_TEX_BASE,
            thumbhash_textures: HashMap::new(),
            decoded_textures: HashMap::new(),
            gif_anims: HashMap::new(),
            visible_animated_gifs: HashSet::new(),
            pending_free_textures: Vec::new(),
            requested_attachments: HashSet::new(),
            requested_preview_urls: HashSet::new(),
            pending_commands: Vec::new(),
            last_rendered_messages: 0,
            layout: ChatFeedLayout::default(),
        }
    }

    pub fn layout(&self) -> &ChatFeedLayout {
        &self.layout
    }

    pub fn last_rendered_messages(&self) -> usize {
        self.last_rendered_messages
    }

    /// Advances smooth scroll, composer animations, and visible animated GIFs.
    /// Returns `true` if any animation progressed or a GIF frame changed.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        let scroll_active = self.scroll.tick(dt_secs);
        let composer_active = self.composer.tick_animations(dt_secs);
        let mut gif_frame_changed = false;
        if dt_secs.is_finite() && dt_secs > 0.0 && !self.visible_animated_gifs.is_empty() {
            let dt_ms = (dt_secs * 1000.0).min(500.0);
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
        scroll_active || composer_active || gif_frame_changed || picker_active
    }

    /// Returns `true` when smooth scroll, composer, picker, or any visible animated GIF is active.
    pub fn has_active_animations(&self) -> bool {
        self.scroll.is_animating()
            || self.composer.is_animating()
            || !self.visible_animated_gifs.is_empty()
            || self.picker.has_active_animations()
    }

    /// Returns the delay until the next animation wake-up is needed, or `None` when idle.
    pub fn next_animation_wake(&self) -> Option<std::time::Duration> {
        if self.scroll.is_animating() || self.composer.is_animating() {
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
        chat_feed_desired_cursor(&self.layout, pointer)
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

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        if self.last_chat_id != snapshot.selected_chat_id {
            self.last_chat_id = snapshot.selected_chat_id;
            self.last_load_older_seq = None;
            self.reply_to = None;
            self.editing_message_id = None;
            self.local_error = None;
            self.attach_menu_open = false;
            self.emoji_picker = None;
            self.picker.on_close();
            self.mention_popup.clear();
            self.hovered_message_id = None;
            self.hovered_image_id = None;
            self.hovered_gif_star_id = None;
            self.cached_heights.clear();
            self.gif_anims.clear();
            self.visible_animated_gifs.clear();
            self.requested_preview_urls.clear();
            self.reclaim_all_attachment_textures();
            self.scroll.set_offset_dp(0.0, 1.0);
        } else {
            self.prune_evicted_decoded_textures(snapshot);
            if self.requested_preview_urls.len() > 512 {
                self.requested_preview_urls.clear();
            }
        }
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
        let recent_imgs = snapshot
            .messages
            .iter()
            .rev()
            .filter(|m| m.chat_id == chat_id && m.deleted_at.is_none())
            .flat_map(|m| m.attachments.iter().rev())
            .filter(|a| a.kind == AttachmentKind::Image && a.mime_type.starts_with("image/"))
            .take(20);
        for att in recent_imgs {
            let st = snapshot.attachment_states.get(&att.id);
            let idle = st.is_none() || st == Some(&AttachmentLoadState::Idle);
            if idle
                && !snapshot.decoded_images.contains_key(&att.id)
                && self.requested_attachments.insert(att.id)
            {
                let attachment_id = att.id;
                self.pending_commands
                    .push(CoreCommand::RequestImagePreview { attachment_id });
            }
        }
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
        self.hovered_btn = None;
        self.hovered_file_id = None;
        self.last_chat_id = None;
        self.last_load_older_seq = None;
        self.cached_heights.clear();
        self.y_offsets.clear();
        self.gif_anims.clear();
        self.visible_animated_gifs.clear();
        self.requested_attachments.clear();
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
        self.gif_anims
            .retain(|att_id, _| snapshot.decoded_images.contains_key(att_id));
    }

    fn oldest_message_seq(snapshot: &AppStateSnapshot, chat_id: Uuid) -> Option<i64> {
        snapshot
            .messages
            .iter()
            .filter(|m| m.chat_id == chat_id)
            .map(|m| m.seq)
            .min()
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

        if let UiInputEvent::FilePicked {
            mode,
            filename,
            mime_type,
            bytes,
        } = event
        {
            self.local_error = None;
            if let Some(chat_id) = snapshot.selected_chat_id {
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
            }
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
                }
                PickerEventOutcome::GifSent => {
                    self.reply_to = None;
                    self.emoji_picker = None;
                    self.picker.on_close();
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
                                next_settings,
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
                                next_settings,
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
                    let new_offset = self.scroll.offset_dp(s);
                    if prev_offset > 1.0 && new_offset <= 1.0 {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                    }
                    return (actions, outcome);
                }
                if rect_contains(self.layout.feed_viewport_rect, *x_dp, *y_dp) {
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
                } else {
                    self.hovered_image_id = None;
                    self.hovered_gif_star_id = None;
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
                    if *delta_y_dp < 0.0
                        && (self.scroll.offset_dp(s) <= 1.0 || self.scroll.target_dp() <= 1.0)
                    {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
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
                ..
            } => {
                match self.mention_popup.handle_mouse_down(*x_dp, *y_dp) {
                    MentionMouseOutcome::Insert(trigger, cand) => {
                        let (new_val, new_cursor) =
                            apply_mention_insertion(self.composer.value(), &trigger, &cand);
                        self.composer.set_value(new_val);
                        self.composer.set_selection(new_cursor, new_cursor);
                        self.composer.set_focused(true);
                        actions.push(UiAction::Core(CoreCommand::SendTyping { chat_id }));
                        return (actions, outcome);
                    }
                    MentionMouseOutcome::Consumed => return (actions, outcome),
                    MentionMouseOutcome::Ignored => {}
                }
                if !rect_contains(self.layout.composer_input_rect, *x_dp, *y_dp) {
                    self.mention_popup.clear();
                }
                let prev_offset = self.scroll.offset_dp(s);
                if self
                    .scroll
                    .handle_mouse_down(*x_dp, *y_dp, self.layout.feed_viewport_rect, s)
                {
                    let new_offset = self.scroll.offset_dp(s);
                    if prev_offset > 1.0 && new_offset <= 1.0 {
                        self.maybe_request_load_older(snapshot, chat_id, &mut actions);
                    }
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
                            actions.push(UiAction::Core(CoreCommand::ToggleFavoriteGif {
                                gif_key: format!("att:{}", hit.attachment_id),
                                title: hit.title.clone(),
                                attachment_id: Some(hit.attachment_id),
                                gif_url: String::new(),
                                preview_url: String::new(),
                                width: hit.width,
                                height: hit.height,
                            }));
                            return (actions, outcome);
                        }
                    }

                    // Image previews.
                    for (att_id, r) in &self.layout.image_hits {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            self.image_viewer_attachment = Some(*att_id);
                            if !snapshot.decoded_images.contains_key(att_id) {
                                actions.push(UiAction::Core(CoreCommand::RequestImagePreview {
                                    attachment_id: *att_id,
                                }));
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
                }

                // Banner close (local error / reply / edit).
                if self
                    .layout
                    .banner_close_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    if self.local_error.is_some() {
                        self.local_error = None;
                    } else {
                        self.reply_to = None;
                        self.editing_message_id = None;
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
                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
            }
            UiInputEvent::FocusChanged(false) => {
                self.scroll.handle_mouse_up();
                self.composer
                    .handle_event(event, self.layout.composer_input_rect, ts, s);
                self.mention_popup.clear();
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
                            self.sync_mention_popup(snapshot, chat_id);
                        }
                        TextInputOutcome::Consumed => {
                            self.sync_mention_popup(snapshot, chat_id);
                        }
                        TextInputOutcome::Submitted => {
                            self.submit_composer(chat_id, snapshot, &mut actions);
                        }
                        TextInputOutcome::CopyToClipboard(t) => {
                            actions.push(UiAction::CopyToClipboard(t));
                        }
                        TextInputOutcome::RequestPaste => {
                            actions.push(UiAction::RequestPaste);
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
            .map(|a| a.id)
            .collect();
        if body.is_empty() && att_ids.is_empty() {
            return;
        }
        actions.push(UiAction::Core(CoreCommand::SendMessage {
            chat_id,
            body,
            reply_to_id: self.reply_to,
            attachment_ids: att_ids,
        }));
        self.reply_to = None;
        self.composer.set_value("");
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
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        area_rect: Rect,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        let area = snap_rect(area_rect, s);
        self.layout = ChatFeedLayout {
            area_rect: area,
            ..ChatFeedLayout::default()
        };
        self.last_rendered_messages = 0;
        self.visible_animated_gifs.clear();
        self.prune_evicted_decoded_textures(snapshot);
        self.flush_pending_texture_frees(list);

        list.rect(area, palette::BG);

        let Some(chat_id) = snapshot.selected_chat_id else {
            render_no_chat_selected(&mut self.layout, self.hovered_btn, list, ts, icons, area);
            return;
        };
        let chat = snapshot.chats.iter().find(|c| c.id == chat_id);

        render_chat_header(
            &mut self.layout,
            self.hovered_btn,
            OverlayDrawCtx { list, ts, icons },
            snapshot,
            chat,
            area,
        );

        let has_banner = self.local_error.is_some()
            || self.reply_to.is_some()
            || self.editing_message_id.is_some()
            || snapshot
                .pending_uploads
                .iter()
                .any(|a| a.chat_id == chat_id);
        let banner_h = if has_banner { 32.0 } else { 0.0 };
        let composer_body_h = self.measure_composer_body_height(ts, area.w, s);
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

        self.render_messages(list, ts, icons, snapshot, chat, feed_rect);

        if typing_h > 0.0 {
            let typing_rect = snap_rect(Rect::new(area.x, feed_rect.bottom(), area.w, typing_h), s);
            render_typing_bar(list, ts, typing_users, typing_rect);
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
                reply_to: self.reply_to,
                editing_message_id: self.editing_message_id,
                attach_menu_open: self.attach_menu_open,
                gif_picker_open: self.emoji_picker == Some(EmojiPickerTarget::Composer)
                    && self.picker.active_tab == PickerTab::Gifs,
                emoji_picker_open: self.emoji_picker == Some(EmojiPickerTarget::Composer)
                    && self.picker.active_tab == PickerTab::Emojis,
                hovered_btn: self.hovered_btn,
            },
            list,
            ts,
            icons,
            snapshot,
            chat_id,
            composer_rect,
        );
    }

    /// Renders popovers (attach menu, emoji picker, full-screen image viewer)
    /// above all panels.
    pub fn render_overlays(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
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
            self.mention_popup.render(list, ts, anchor);
        }
        if self.attach_menu_open {
            render_attach_menu(&mut self.layout, self.hovered_btn, list, ts, icons);
        }
        if let Some(target) = self.emoji_picker {
            let anchor = self.layout.emoji_btn_rect;
            self.picker.render(
                list,
                ts,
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
                let tex_id = self.ensure_decoded_texture(list, att_id, dec);
                Some(ViewerImage {
                    tex_id,
                    src_w: dec.w,
                    src_h: dec.h,
                    allow_upscale: false,
                })
            } else if let Some(a) = att {
                self.ensure_thumbhash_texture_with_dims(list, a)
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
                OverlayDrawCtx { list, ts, icons },
                name,
                img,
                viewport,
            );
        }
    }

    fn render_messages(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        chat: Option<&ChatSummaryView>,
        vp: Rect,
    ) {
        let s = safe_scale(list.scale());
        if snapshot.messages.is_empty() && snapshot.outbox.is_empty() {
            let mut ep = Paragraph::new(Wrap::Words);
            ep.push(
                "В этом чате пока нет сообщений. Напишите первое сообщение ниже.",
                TextStyle::sans(13.5, palette::TEXT_MUTED),
            );
            ep.layout(ts, (vp.w - 64.0).max(80.0), s);
            let ex = round_px(vp.x + (vp.w - ep.max_line_width_px() / s) * 0.5, s) / s;
            let ey = round_px(vp.y + (vp.h - ep.height_px() as f32 / s) * 0.5, s) / s;
            ts.draw_paragraph(list, &ep, ex, ey);
            return;
        }

        let width_bucket = (vp.w / 16.0).round().max(1.0) as u32;
        self.y_offsets.clear();
        self.y_offsets.reserve(snapshot.messages.len() + 1);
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
            total_h += h;
        }
        self.y_offsets.push(total_h);
        total_h += 16.0;

        self.scroll.set_bounds(vp.h, total_h, s);
        let scroll_off = self.scroll.offset_dp(s);
        let vis_top = (scroll_off - OVERSCAN_DP).max(0.0);
        let vis_bot = scroll_off + vp.h + OVERSCAN_DP;

        // Binary search first potentially visible message.
        let first_idx = self
            .y_offsets
            .partition_point(|&y| y < vis_top)
            .saturating_sub(1);

        list.push_clip(vp);
        let my_role = chat.and_then(|c| c.my_role);

        let mut cursor_y_content = self.y_offsets.get(first_idx).copied().unwrap_or(16.0);
        let mut height_delta = 0.0f32;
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
                list,
                ts,
                icons,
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
            height_delta += measured_h - prev_h;
            cursor_y_content += measured_h;
            self.last_rendered_messages += 1;
        }
        if height_delta.abs() > 0.01 {
            self.scroll
                .set_bounds(vp.h, (total_h + height_delta).max(0.0), s);
        }

        self.scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }

    fn render_single_message(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        msg: &MessageDto,
        ctx: MessageRenderCtx<'_>,
    ) -> f32 {
        let s = safe_scale(list.scale());
        let my_role = ctx.my_role;
        let origin = ctx.origin;
        let is_grouped = ctx.is_grouped;
        let hovered = self.hovered_message_id == Some(msg.id);
        let highlighted = snapshot.around_seq == Some(msg.seq);
        let av_size = 38.0;
        let av_gap = 14.0;
        let content_x = snap_dp(origin.x + av_size + av_gap, s);
        let content_w = (origin.w - av_size - av_gap).max(80.0);

        let mut cy = snap_dp(origin.y + if is_grouped { 2.0 } else { 4.0 }, s);

        if !is_grouped {
            // Reply quote line.
            if let Some(reply_id) = msg.reply_to_id {
                let reply_text = snapshot
                    .messages
                    .iter()
                    .find(|m| m.id == reply_id)
                    .map(|m| {
                        let who = resolve_sender_name(snapshot, msg.chat_id, m.sender_id);
                        format!("{who}: {}", m.body)
                    })
                    .unwrap_or_else(|| "Ответ на сообщение".to_string());
                let bar = snap_rect(Rect::new(content_x, cy + 2.0, 2.0, 16.0), s);
                list.rect(bar, palette::ACCENT);
                let mut rp = Paragraph::new(Wrap::Words);
                rp.push(
                    &reply_text,
                    TextStyle::sans(12.0, palette::TEXT_MUTED).ellipsis(),
                );
                rp.layout(ts, (content_w - 10.0).max(40.0), s);
                ts.draw_paragraph(list, &rp, snap_dp(content_x + 8.0, s), snap_dp(cy, s));
                cy = snap_dp(cy + 22.0, s);
            }

            let sender_name = resolve_sender_name(snapshot, msg.chat_id, msg.sender_id);
            let av_rect = snap_rect(Rect::new(origin.x, cy, av_size, av_size), s);
            draw_avatar(list, ts, av_rect, &sender_name, msg.sender_id, false, s);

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
            for block in blocks {
                match block {
                    MessageBlock::Text(tokens) => {
                        cy = self.render_inline_tokens(
                            list,
                            ts,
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
                        let bh = (cp.height_px() as f32 / s).max(21.0) + pad * 2.0;
                        let box_r =
                            snap_rect(Rect::new(content_x, cy, content_w.min(580.0), bh), s);
                        draw_card_with_fill(list, box_r, 8.0, palette::CODE_BG, palette::BORDER, s);
                        ts.draw_paragraph(
                            list,
                            &cp,
                            snap_dp(box_r.x + pad, s),
                            snap_dp(box_r.y + pad, s),
                        );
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
                        render_file_card(
                            list,
                            ts,
                            icons,
                            att,
                            rect,
                            self.hovered_file_id == Some(att.id),
                        );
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

        let min_row_h = if is_grouped { 24.0 } else { av_size + 8.0 };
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
            let bar_w = btns.len() as f32 * (bsz + 2.0) + 6.0;
            let bar_r = snap_rect(
                Rect::new(
                    row_rect.right() - bar_w - 6.0,
                    row_rect.y + 4.0,
                    bar_w,
                    28.0,
                ),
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
        ts.draw_paragraph(list, &para, snap_dp(x, s), snap_dp(y, s));

        if !link_urls.is_empty() {
            let link_rect = snap_rect(
                Rect::new(x, y, (para.max_line_width_px() / s).min(max_w).max(20.0), h),
                s,
            );
            for url in link_urls {
                self.layout.link_hits.push((link_rect, url));
            }
        }
        snap_dp(y + h + 4.0, s)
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

        if let Some(tid) = tex_id {
            list.image(rect, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
        } else {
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
            let att_key = format!("att:{}", att.id);
            let is_fav = snapshot
                .gif_favorites
                .iter()
                .any(|f| f.gif_key == att_key || f.attachment_id == Some(att.id));
            let card_hovered = self.hovered_image_id == Some(att.id);
            let star_hovered = self.hovered_gif_star_id == Some(att.id);
            if is_fav || card_hovered || star_hovered {
                draw_gif_star_badge(list, ts, star_rect, is_fav, card_hovered, star_hovered, s);
            }
        }

        // Bottom caption strip.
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
    let base = estimate_message_height(msg, grouped);
    match preview {
        Some(dto) => {
            let content_w = (viewport_w - 32.0 - 38.0 - 14.0).max(80.0);
            base + LINK_PREVIEW_GAP_DP + link_preview_card_height(dto, content_w, s) + 6.0
        }
        None => base,
    }
}
