//! Mobile `Chat` screen (`ScreenId::Chat(Uuid)`, O1 layout `02-chat-feed.png`).
//!
//! Features:
//! - Header: `←`, avatar, title, members/online subtitle, call button, `⋮` menu
//!   opening the «Участники и поиск по чату» bottom sheet.
//! - Virtualized single left-aligned message feed in [`Window<MobileMessageItem>`]
//!   with 5-minute grouping and strictly NO read checkmarks.
//! - Floating «↓ Вниз» button (strictly without numeric counter).
//! - Typing indicator (`<Имя> печатает…`), reply bar, and hybrid native-IME
//!   composer (`44..144 dp`).
//! - Pinned visible attachment & avatar IDs reported to `MobileUi` for
//!   `CoreCommand::TrimMemory`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use rudis_core::ui_contract::{AppStateSnapshot, AttachmentLoadState, CoreCommand, OutboxItemView};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::validation::MAX_ATTACHMENTS_PER_MSG;
use rudis_proto::{AttachmentDto, ChatKind, MessageDto};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_dm_peer_avatar,
};
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{GestureDrag, GestureNodeId, GestureTarget, safe_mobile_scale};
use super::icons::draw_icon;
use super::ime::{
    AutofillHint, COMPOSER_MAX_HEIGHT_DP, COMPOSER_MIN_HEIGHT_DP, ImeAction, ImeFieldId,
    ImeFieldSpec, ImeInputType, ImeLayer,
};
use super::media_viewer::MediaViewerItem;
use super::stack::{BottomSheetKind, OverlayKind, ScreenId, ScreenStack};
use super::window::{WORK_BUDGET_NS, Window};
use super::{ImageTextureCache, MobileInsets, ShellEffect};

#[path = "chat_feed.rs"]
mod chat_feed;
#[path = "chat_sheet.rs"]
mod chat_sheet;
#[cfg(test)]
#[path = "chat_tests.rs"]
mod tests;

pub use chat_feed::RenderedMessageRow;
use chat_feed::{
    FeedHitAction, FeedOverlayCtx, FeedOverlayOut, MobileMessageItem, build_feed_window,
    render_feed_overlays, resolve_sender_name, truncate_single_line,
};
use chat_sheet::SheetDrawArgs;

/// Reserved `GestureNodeId` range for `MobileChatScreen` and its bottom sheet.
pub(crate) const CHAT_NODE_MIN: u64 = 10_000;
pub(crate) const CHAT_NODE_MAX: u64 = 29_999;

const NODE_BACK: GestureNodeId = GestureNodeId(10_000);
const NODE_CALL: GestureNodeId = GestureNodeId(10_001);
const NODE_MENU: GestureNodeId = GestureNodeId(10_002);
const NODE_JUMP_BOTTOM: GestureNodeId = GestureNodeId(10_003);
const NODE_REPLY_CLOSE: GestureNodeId = GestureNodeId(10_004);
const NODE_ATTACH: GestureNodeId = GestureNodeId(10_005);
const NODE_COMPOSER_INPUT: GestureNodeId = GestureNodeId(10_006);
const NODE_PICKER_TOGGLE: GestureNodeId = GestureNodeId(10_007);
const NODE_SEND: GestureNodeId = GestureNodeId(10_008);
const CHAT_FEED_SCROLL_DRAG: GestureNodeId = GestureNodeId(10_099);
const NODE_PENDING_UPLOAD_BASE: u64 = 10_200;
const CHAT_SHEET_DRAG: u8 = 2;

pub(super) const NODE_SHEET_SCRIM: GestureNodeId = GestureNodeId(11_000);
pub(super) const NODE_SHEET_TAB_MEMBERS: GestureNodeId = GestureNodeId(11_001);
pub(super) const NODE_SHEET_TAB_SEARCH: GestureNodeId = GestureNodeId(11_002);
pub(super) const NODE_SHEET_SEARCH_FIELD: GestureNodeId = GestureNodeId(11_003);
pub(super) const NODE_SHEET_LEAVE_CHAT: GestureNodeId = GestureNodeId(11_004);
pub(super) const NODE_SHEET_BODY: GestureNodeId = GestureNodeId(11_005);
pub(super) const NODE_SHEET_ATTACH_PHOTO: GestureNodeId = GestureNodeId(11_006);
pub(super) const NODE_SHEET_ATTACH_FILE: GestureNodeId = GestureNodeId(11_007);
pub(super) const NODE_SHEET_DYNAMIC_BASE: u64 = 11_100;
const NODE_FEED_DYNAMIC_BASE: u64 = 12_000;

const JUMP_TO_BOTTOM_THRESHOLD_DP: f32 = 120.0;
const LOAD_OLDER_THRESHOLD_DP: f32 = 120.0;

/// Active tab inside the «Участники и поиск по чату» bottom sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatSheetTab {
    #[default]
    Members,
    Search,
}

/// State of the «Участники и поиск по чату» bottom sheet.
#[derive(Clone, Debug, Default)]
pub struct ChatSheetState {
    pub tab: ChatSheetTab,
}

impl ChatSheetState {
    pub fn reset(&mut self) {
        self.tab = ChatSheetTab::Members;
    }
}

#[derive(Clone, Debug)]
enum ChatHitAction {
    Back,
    StartCall,
    OpenMenuSheet,
    JumpToBottom,
    DismissReply,
    OpenAttach,
    FocusComposer,
    TogglePicker,
    SendMessage,
    RemovePendingUpload(Uuid),
}

#[derive(Clone, Debug)]
pub(super) enum SheetHitAction {
    ScrimTap,
    ConsumeSheetTap,
    SetTab(ChatSheetTab),
    FocusSearch,
    AddMember(Uuid),
    LeaveChat,
    JumpToResult { seq: i64 },
    PickPhotoAttachment,
    PickFileAttachment,
}

/// Recorded layout geometry from the last render of [`MobileChatScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileChatLayout {
    pub header_rect: Rect,
    pub back_rect: Rect,
    pub call_rect: Rect,
    pub menu_rect: Rect,
    pub feed_rect: Rect,
    pub rendered_rows: Vec<RenderedMessageRow>,
    pub jump_to_bottom_rect: Option<Rect>,
    pub jump_to_bottom_label: Option<String>,
    pub typing_text: Option<String>,
    pub reply_bar_rect: Option<Rect>,
    pub reply_bar_text: Option<String>,
    pub reply_bar_close_rect: Option<Rect>,
    pub pending_uploads_rect: Option<Rect>,
    pub pending_upload_remove_rects: Vec<(Uuid, Rect)>,
    pub composer_rect: Rect,
    pub attach_rect: Rect,
    pub input_rect: Rect,
    pub picker_toggle_rect: Rect,
    pub send_rect: Rect,
    pub sheet_rect: Option<Rect>,
    pub sheet_tab_members_rect: Option<Rect>,
    pub sheet_tab_search_rect: Option<Rect>,
    pub sheet_search_rect: Option<Rect>,
    pub sheet_search_result_rects: Vec<(i64, Rect)>,
    pub sheet_leave_rect: Option<Rect>,
    pub attach_sheet_photo_rect: Option<Rect>,
    pub attach_sheet_file_rect: Option<Rect>,
}

/// Outcome of handling a tap on [`MobileChatScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatTapOutcome {
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
    pub pop_chat: bool,
    pub open_sheet: Option<BottomSheetKind>,
    pub dismiss_sheet_scrim: bool,
    pub close_sheet: bool,
    pub clear_sheet_fields: bool,
    pub clear_composer: bool,
    pub toggle_picker: bool,
    pub open_reaction: Option<Uuid>,
    pub open_media: Option<MediaViewerItem>,
    pub focus_field: Option<Option<ImeFieldId>>,
}

/// Arguments for [`MobileChatScreen::render`].
pub(crate) struct ChatRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
    pub images: &'a mut ImageTextureCache,
    pub snapshot: &'a AppStateSnapshot,
    pub stack: &'a ScreenStack,
    pub chat_id: Uuid,
    pub ime_texts: &'a HashMap<ImeFieldId, String>,
    pub focused_field: Option<ImeFieldId>,
    pub native_ime_overlay: bool,
    pub bottom_reserved_px: i32,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

type SavedFeedAnchor = (usize, [Option<Uuid>; 3], f32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FeedSyncMeta {
    chat_id: Option<Uuid>,
    me_id: Option<Uuid>,
    scale_bits: u32,
    revision: u64,
}

/// Stateful controller for the mobile `Chat` screen.
pub struct MobileChatScreen {
    window: Window<MobileMessageItem>,
    sync_meta: FeedSyncMeta,
    older_load_requested_oldest_seq: Option<i64>,
    scroll_y_px: f32,
    max_scroll_px: i32,
    pending_top_shift_px: i64,
    pinned_to_bottom: bool,
    reply_to_id: Option<Uuid>,
    sheet: ChatSheetState,
    hits: Vec<(GestureNodeId, Rect, ChatHitAction)>,
    feed_hits: Vec<(GestureNodeId, Rect, FeedHitAction)>,
    feed_long_hits: Vec<(GestureNodeId, Rect, Uuid)>,
    sheet_hits: Vec<(GestureNodeId, Rect, SheetHitAction)>,
    has_newer_or_around: bool,
    attachment_local_paths: HashMap<Uuid, String>,
    pending_open_attachment_id: Option<Uuid>,
    pending_open_attachment_mime: String,
    pending_upload_ids: Vec<Uuid>,
    dismissed_pending_uploads: HashSet<Uuid>,
    pinned_image_ids: HashSet<Uuid>,
    pinned_avatar_ids: HashSet<Uuid>,
    measured_composer_height_px: Option<f32>,
    layout: MobileChatLayout,
}

impl Default for MobileChatScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileChatScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            window: Window::new(Vec::new()),
            sync_meta: FeedSyncMeta::default(),
            older_load_requested_oldest_seq: None,
            scroll_y_px: 0.0,
            max_scroll_px: 0,
            pending_top_shift_px: 0,
            pinned_to_bottom: true,
            reply_to_id: None,
            sheet: ChatSheetState::default(),
            hits: Vec::new(),
            feed_hits: Vec::new(),
            feed_long_hits: Vec::new(),
            sheet_hits: Vec::new(),
            has_newer_or_around: false,
            attachment_local_paths: HashMap::new(),
            pending_open_attachment_id: None,
            pending_open_attachment_mime: String::new(),
            pending_upload_ids: Vec::new(),
            dismissed_pending_uploads: HashSet::new(),
            pinned_image_ids: HashSet::new(),
            pinned_avatar_ids: HashSet::new(),
            measured_composer_height_px: None,
            layout: MobileChatLayout::default(),
        }
    }

    pub fn reset(&mut self) {
        self.window = Window::new(Vec::new());
        self.sync_meta = FeedSyncMeta::default();
        self.older_load_requested_oldest_seq = None;
        self.scroll_y_px = 0.0;
        self.max_scroll_px = 0;
        self.pending_top_shift_px = 0;
        self.pinned_to_bottom = true;
        self.reply_to_id = None;
        self.sheet.reset();
        self.hits.clear();
        self.feed_hits.clear();
        self.feed_long_hits.clear();
        self.sheet_hits.clear();
        self.has_newer_or_around = false;
        self.attachment_local_paths.clear();
        self.pending_open_attachment_id = None;
        self.pending_open_attachment_mime.clear();
        self.pending_upload_ids.clear();
        self.dismissed_pending_uploads.clear();
        self.pinned_image_ids.clear();
        self.pinned_avatar_ids.clear();
        self.measured_composer_height_px = None;
        self.layout = MobileChatLayout::default();
    }

    /// Updates the native `EditText`-measured composer height (clamped to
    /// `44 dp..=144 dp` in physical pixels). Pass `None` to fall back to line
    /// count estimation.
    pub fn set_measured_composer_height_px(&mut self, height_px: Option<f32>, scale: f32) {
        let s = safe_mobile_scale(scale);
        let min_px = (COMPOSER_MIN_HEIGHT_DP * s).round();
        let max_px = (COMPOSER_MAX_HEIGHT_DP * s).round();
        self.measured_composer_height_px = height_px
            .filter(|h| h.is_finite() && *h > 0.0)
            .map(|h| h.clamp(min_px, max_px).round());
    }

    /// Clears the measured composer height (e.g. after sending or clearing text).
    pub fn clear_measured_composer_height(&mut self) {
        self.measured_composer_height_px = None;
    }

    #[must_use]
    pub fn measured_composer_height_px(&self) -> Option<f32> {
        self.measured_composer_height_px
    }

    #[must_use]
    pub fn layout(&self) -> &MobileChatLayout {
        &self.layout
    }

    #[must_use]
    pub fn sheet(&self) -> &ChatSheetState {
        &self.sheet
    }

    pub fn sheet_mut(&mut self) -> &mut ChatSheetState {
        &mut self.sheet
    }

    #[must_use]
    pub fn reply_to_id(&self) -> Option<Uuid> {
        self.reply_to_id
    }

    pub fn set_reply_to(&mut self, message_id: Option<Uuid>) {
        self.reply_to_id = message_id;
    }

    #[must_use]
    pub fn scroll_y_px(&self) -> f32 {
        self.scroll_y_px
    }

    #[must_use]
    pub fn max_scroll_px(&self) -> i32 {
        self.max_scroll_px
    }

    pub(crate) fn take_scroll_origin_shift_px(&mut self) -> i64 {
        std::mem::take(&mut self.pending_top_shift_px)
    }

    pub(crate) fn needs_background_frame(&self) -> bool {
        !self.window.is_empty() && (!self.window.complete() || self.window.prefetch_pending())
    }

    #[cfg(test)]
    pub(crate) fn window_layouts(&self) -> u64 {
        self.window.layouts
    }

    #[must_use]
    pub fn pinned_image_ids(&self) -> &HashSet<Uuid> {
        &self.pinned_image_ids
    }

    #[must_use]
    pub fn pinned_avatar_ids(&self) -> &HashSet<Uuid> {
        &self.pinned_avatar_ids
    }

    pub fn scroll_by_px(&mut self, dy_px: f32) {
        if !dy_px.is_finite() {
            return;
        }
        let max_y = self.max_scroll_px.max(0) as f32;
        let min_y = if self.window.at_start() {
            0.0
        } else {
            f32::NEG_INFINITY
        };
        self.scroll_y_px = (self.scroll_y_px + dy_px).clamp(min_y, max_y).round();
        self.pinned_to_bottom = (max_y - self.scroll_y_px) <= 4.0;
    }

    pub fn set_scroll_y_px(&mut self, y_px: f32) {
        if !y_px.is_finite() {
            return;
        }
        let max_y = self.max_scroll_px.max(0) as f32;
        self.scroll_y_px = y_px.clamp(0.0, max_y).round();
        self.pinned_to_bottom = (max_y - self.scroll_y_px) <= 4.0;
    }

    /// Emits `CoreCommand::SearchMessages` for non-empty trimmed queries in the
    /// chat search sheet; ignores empty/whitespace-only queries.
    #[must_use]
    pub fn on_sheet_search_edited(&self, chat_id: Uuid, query: &str) -> Option<CoreCommand> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(CoreCommand::SearchMessages {
                chat_id,
                query: trimmed.to_owned(),
            })
        }
    }

    /// Hit-tests `(x_px, y_px)` in physical pixels.
    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32, sheet_open: bool) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let x = x_px / s;
        let y = y_px / s;
        if sheet_open {
            for (id, rect, _) in self.sheet_hits.iter().rev() {
                if rect_contains(*rect, x, y) {
                    return GestureTarget {
                        tap: Some(*id),
                        drag: GestureDrag::Sheet(CHAT_SHEET_DRAG),
                        ..GestureTarget::default()
                    };
                }
            }
            return GestureTarget {
                drag: GestureDrag::Sheet(CHAT_SHEET_DRAG),
                ..GestureTarget::default()
            };
        }
        for (id, rect, _) in self.hits.iter().rev() {
            if rect_contains(*rect, x, y) {
                return GestureTarget {
                    tap: Some(*id),
                    ..GestureTarget::default()
                };
            }
        }
        let in_feed = rect_contains(self.layout.feed_rect, x, y);
        let long_node = if in_feed {
            self.feed_long_hits
                .iter()
                .rev()
                .find(|(_, rect, _)| rect_contains(*rect, x, y))
                .map(|(id, _, _)| *id)
        } else {
            None
        };
        if in_feed {
            for (id, rect, _) in self.feed_hits.iter().rev() {
                if rect_contains(*rect, x, y) {
                    return GestureTarget {
                        tap: Some(*id),
                        long: long_node,
                        drag: GestureDrag::Scroll(CHAT_FEED_SCROLL_DRAG),
                        ..GestureTarget::default()
                    };
                }
            }
            return GestureTarget {
                long: long_node,
                drag: GestureDrag::Scroll(CHAT_FEED_SCROLL_DRAG),
                ..GestureTarget::default()
            };
        }
        GestureTarget::default()
    }

    /// Handles a long-press on a chat message row, returning `open_reaction`
    /// for server-confirmed, non-deleted messages.
    pub fn handle_long_press(
        &mut self,
        node_id: GestureNodeId,
        sheet_open: bool,
    ) -> ChatTapOutcome {
        if sheet_open {
            return ChatTapOutcome::default();
        }
        if let Some((_, _, message_id)) =
            self.feed_long_hits.iter().find(|(id, _, _)| *id == node_id)
        {
            return ChatTapOutcome {
                open_reaction: Some(*message_id),
                ..ChatTapOutcome::default()
            };
        }
        ChatTapOutcome::default()
    }

    /// Handles a tap on `Chat` controls, feed items, or the members/search sheet.
    pub fn handle_tap(
        &mut self,
        node_id: GestureNodeId,
        chat_id: Uuid,
        ime_texts: &HashMap<ImeFieldId, String>,
        sheet_open: bool,
    ) -> ChatTapOutcome {
        if sheet_open {
            return self.handle_sheet_tap(node_id, chat_id);
        }
        if let Some(action) = self
            .hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        {
            return self.apply_chrome_tap(action, chat_id, ime_texts);
        }
        if let Some(action) = self
            .feed_hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        {
            return self.apply_feed_tap(action, chat_id);
        }
        ChatTapOutcome::default()
    }

    fn apply_chrome_tap(
        &mut self,
        action: ChatHitAction,
        chat_id: Uuid,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> ChatTapOutcome {
        let mut out = ChatTapOutcome::default();
        match action {
            ChatHitAction::Back => out.pop_chat = true,
            ChatHitAction::StartCall => {
                out.shell_effects.push(ShellEffect::RequestCallJoin {
                    chat_id,
                    with_video: false,
                    accept_call_id: None,
                });
            }
            ChatHitAction::OpenMenuSheet => {
                out.open_sheet = Some(BottomSheetKind::ChatMembersAndSearch);
            }
            ChatHitAction::JumpToBottom => {
                self.pinned_to_bottom = true;
                self.scroll_y_px = self.max_scroll_px.max(0) as f32;
                if self.has_newer_or_around {
                    out.commands.push(CoreCommand::JumpToLatest { chat_id });
                }
            }
            ChatHitAction::DismissReply => {
                self.reply_to_id = None;
            }
            ChatHitAction::OpenAttach => {
                out.open_sheet = Some(BottomSheetKind::ChatAttachPicker);
            }
            ChatHitAction::FocusComposer => {
                out.focus_field = Some(Some(ImeFieldId::ChatComposer));
            }
            ChatHitAction::TogglePicker => {
                out.toggle_picker = true;
            }
            ChatHitAction::RemovePendingUpload(att_id) => {
                self.dismissed_pending_uploads.insert(att_id);
                self.pending_upload_ids.retain(|id| *id != att_id);
                out.commands.push(CoreCommand::RemovePendingUpload {
                    attachment_id: att_id,
                });
            }
            ChatHitAction::SendMessage => {
                let raw = ime_texts
                    .get(&ImeFieldId::ChatComposer)
                    .map(String::as_str)
                    .unwrap_or("");
                let trimmed = raw.trim();
                let att_ids = std::mem::take(&mut self.pending_upload_ids);
                if !trimmed.is_empty() || !att_ids.is_empty() {
                    self.dismissed_pending_uploads
                        .extend(att_ids.iter().copied());
                    out.commands.push(CoreCommand::SendMessage {
                        chat_id,
                        body: trimmed.to_owned(),
                        reply_to_id: self.reply_to_id.take(),
                        attachment_ids: att_ids,
                    });
                    self.measured_composer_height_px = None;
                    out.clear_composer = true;
                }
            }
        }
        out
    }

    fn apply_feed_tap(&mut self, action: FeedHitAction, chat_id: Uuid) -> ChatTapOutcome {
        let mut out = ChatTapOutcome::default();
        match action {
            FeedHitAction::JumpToReply { seq } => {
                out.commands
                    .push(CoreCommand::JumpAroundSeq { chat_id, seq });
                self.pinned_to_bottom = false;
            }
            FeedHitAction::OpenMedia(att) => {
                let local_path = self.attachment_local_paths.get(&att.id).cloned();
                out.open_media = Some(MediaViewerItem {
                    attachment_id: Some(att.id),
                    gif_key: att.source_gif_key.clone(),
                    filename: att.original_filename,
                    mime_type: att.mime_type,
                    local_path,
                    width: att.width,
                    height: att.height,
                });
            }
            FeedHitAction::LoadImagePreview(attachment_id) => {
                out.commands.push(CoreCommand::RequestImagePreview {
                    attachment_id,
                    user_initiated: true,
                });
            }
            FeedHitAction::CancelImagePreview(attachment_id) => {
                out.commands
                    .push(CoreCommand::CancelImagePreview { attachment_id });
            }
            FeedHitAction::DownloadFile {
                attachment_id,
                mime_type,
            } => {
                if let Some(local_path) = self.attachment_local_paths.get(&attachment_id).cloned() {
                    self.pending_open_attachment_id = None;
                    self.pending_open_attachment_mime.clear();
                    out.shell_effects.push(ShellEffect::OpenFile {
                        local_path,
                        mime: mime_type,
                    });
                } else {
                    self.pending_open_attachment_id = Some(attachment_id);
                    self.pending_open_attachment_mime = mime_type;
                    out.commands.push(CoreCommand::DownloadAttachment {
                        attachment_id,
                        save_path: None,
                    });
                }
            }
            FeedHitAction::ToggleFavoriteGif {
                gif_key,
                attachment_id,
                title,
                width,
                height,
            } => {
                out.commands.push(CoreCommand::ToggleFavoriteGif {
                    gif_key,
                    title,
                    attachment_id: Some(attachment_id),
                    gif_url: String::new(),
                    preview_url: String::new(),
                    width,
                    height,
                });
            }
            FeedHitAction::ToggleReaction { message_id, emoji } => {
                out.commands.push(CoreCommand::ToggleReaction {
                    chat_id,
                    message_id,
                    emoji,
                });
            }
            FeedHitAction::ReplyToMessage(message_id) => {
                self.reply_to_id = Some(message_id);
            }
            FeedHitAction::RetryOutbox(client_msg_id) => {
                out.commands
                    .push(CoreCommand::RetryOutbox { client_msg_id });
            }
        }
        out
    }

    /// Collects layer-scoped native `EditText` descriptors for `Chat` and its sheet.
    #[must_use]
    pub fn collect_ime_fields(
        &self,
        chat_id: Uuid,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        let s = safe_mobile_scale(scale);
        let mut out = Vec::new();
        let ir = self.layout.input_rect;
        let pr = self.layout.picker_toggle_rect;
        let ime_w = if pr.w > 0.0 && pr.x > ir.x {
            (pr.x - ir.x).min(ir.w)
        } else {
            ir.w
        };
        let ime_r = Rect::new(ir.x, ir.y, ime_w, ir.h);
        if ime_r.w > 0.0 && ime_r.h > 0.0 {
            let mut rect_px = scale_rect_px(ime_r, s);
            if pr.w > 0.0 {
                let picker_left_px = (pr.x * s).round();
                if rect_px.x + rect_px.w > picker_left_px {
                    rect_px.w = (picker_left_px - rect_px.x).max(0.0);
                }
            }
            out.push(ImeFieldSpec {
                id: ImeFieldId::ChatComposer,
                layer: ImeLayer::Screen(ScreenId::Chat(chat_id)),
                rect_px,
                text: ime_texts
                    .get(&ImeFieldId::ChatComposer)
                    .cloned()
                    .unwrap_or_default(),
                placeholder: "Сообщение...".to_owned(),
                input_type: ImeInputType::MultilineMessage,
                ime_action: ImeAction::None,
                autofill_hint: AutofillHint::None,
                focused: focused == Some(ImeFieldId::ChatComposer),
                multiline: true,
                min_height_px: (COMPOSER_MIN_HEIGHT_DP * s).round() as i32,
                max_height_px: (COMPOSER_MAX_HEIGHT_DP * s).round() as i32,
            });
        }
        if let Some(sr) = self.layout.sheet_search_rect {
            let h_px = (COMPOSER_MIN_HEIGHT_DP * s).round() as i32;
            out.push(ImeFieldSpec {
                id: ImeFieldId::SheetChatSearch,
                layer: ImeLayer::BottomSheet(BottomSheetKind::ChatMembersAndSearch),
                rect_px: scale_rect_px(sr, s),
                text: ime_texts
                    .get(&ImeFieldId::SheetChatSearch)
                    .cloned()
                    .unwrap_or_default(),
                placeholder: "Поиск по чату...".to_owned(),
                input_type: ImeInputType::Search,
                ime_action: ImeAction::Search,
                autofill_hint: AutofillHint::None,
                focused: focused == Some(ImeFieldId::SheetChatSearch),
                multiline: false,
                min_height_px: h_px,
                max_height_px: h_px,
            });
        }
        out
    }

    /// Emits [`ShellEffect::OpenFile`] once if a queued file download just
    /// transitioned to [`AttachmentLoadState::Ready`].
    pub fn sync_pending_open(&mut self, snapshot: &AppStateSnapshot) -> Option<ShellEffect> {
        let att_id = self.pending_open_attachment_id?;
        match snapshot.attachment_states.get(&att_id) {
            Some(AttachmentLoadState::Ready {
                local_path: Some(path),
            }) => {
                self.pending_open_attachment_id = None;
                let mime = std::mem::take(&mut self.pending_open_attachment_mime);
                Some(ShellEffect::OpenFile {
                    local_path: path.clone(),
                    mime,
                })
            }
            Some(AttachmentLoadState::Failed(_)) => {
                self.pending_open_attachment_id = None;
                self.pending_open_attachment_mime.clear();
                None
            }
            _ => None,
        }
    }

    /// Renders the `Chat` screen and returns any lazy media preview commands.
    pub(crate) fn render(&mut self, mut args: ChatRenderArgs<'_>) -> Vec<CoreCommand> {
        self.hits.clear();
        self.feed_hits.clear();
        self.feed_long_hits.clear();
        self.sheet_hits.clear();
        self.pinned_image_ids.clear();
        self.pinned_avatar_ids.clear();
        self.layout = MobileChatLayout::default();
        self.has_newer_or_around =
            args.snapshot.has_newer_messages || args.snapshot.around_seq.is_some();
        self.attachment_local_paths.clear();
        for (id, st) in &args.snapshot.attachment_states {
            if let AttachmentLoadState::Ready {
                local_path: Some(p),
            } = st
            {
                self.attachment_local_paths.insert(*id, p.clone());
            }
        }

        let mut commands = Vec::new();
        let s = safe_mobile_scale(args.scale);
        let vw = (args.viewport_px.0 as f32 / s).round();
        let vh = (args.viewport_px.1 as f32 / s).round();
        let top_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bottom_dp = (args.bottom_reserved_px.max(0) as f32 / s).round();

        args.list
            .rounded_rect(Rect::new(0.0, 0.0, vw, vh), [0.0; 4], palette::BG);

        let header_h = 56.0;
        let header_rect = snap_rect(Rect::new(0.0, top_dp, vw, header_h), s);
        self.render_header(&mut args, header_rect, s);

        let composer_text = args
            .ime_texts
            .get(&ImeFieldId::ChatComposer)
            .map(String::as_str)
            .unwrap_or("");
        let input_h = if let Some(measured_px) = self.measured_composer_height_px {
            (measured_px / s)
                .clamp(COMPOSER_MIN_HEIGHT_DP, COMPOSER_MAX_HEIGHT_DP)
                .round()
        } else {
            let base_lines = composer_text.lines().count();
            let trailing_nl = usize::from(composer_text.ends_with('\n'));
            let line_count = (base_lines + trailing_nl).clamp(1, 5);
            (COMPOSER_MIN_HEIGHT_DP + (line_count.saturating_sub(1) as f32) * 20.0)
                .clamp(COMPOSER_MIN_HEIGHT_DP, COMPOSER_MAX_HEIGHT_DP)
                .round()
        };
        let composer_h = (input_h + 16.0).round();
        let composer_y = (vh - bottom_dp - composer_h)
            .max(header_rect.bottom())
            .round();
        let composer_rect = snap_rect(Rect::new(0.0, composer_y, vw, composer_h), s);

        self.dismissed_pending_uploads
            .retain(|id| args.snapshot.pending_uploads.iter().any(|u| u.id == *id));
        let active_pending: Vec<AttachmentDto> = args
            .snapshot
            .pending_uploads
            .iter()
            .filter(|a| {
                a.chat_id == args.chat_id && !self.dismissed_pending_uploads.contains(&a.id)
            })
            .take(MAX_ATTACHMENTS_PER_MSG)
            .cloned()
            .collect();
        self.pending_upload_ids = active_pending.iter().map(|a| a.id).collect();

        let mut feed_bottom = composer_rect.y;
        let pending_uploads_rect = (!active_pending.is_empty()).then(|| {
            let tray_h = 40.0;
            let pr = snap_rect(
                Rect::new(0.0, (feed_bottom - tray_h).round(), vw, tray_h),
                s,
            );
            feed_bottom = pr.y;
            pr
        });
        if let Some(reply_id) = self.reply_to_id
            && args
                .snapshot
                .messages
                .iter()
                .any(|m| m.id == reply_id && m.deleted_at.is_some())
        {
            self.reply_to_id = None;
        }
        let reply_bar_rect = self.reply_to_id.map(|_| {
            let reply_h = 44.0;
            let rr = snap_rect(
                Rect::new(0.0, (feed_bottom - reply_h).round(), vw, reply_h),
                s,
            );
            feed_bottom = rr.y;
            rr
        });
        let typing_line = format_typing_indicator(args.snapshot, args.chat_id);
        let typing_rect = typing_line.as_ref().map(|_| {
            let th = 22.0;
            let tr = snap_rect(
                Rect::new(16.0, (feed_bottom - th).round(), vw - 32.0, th),
                s,
            );
            feed_bottom = tr.y;
            tr
        });

        let feed_h = (feed_bottom - header_rect.bottom()).max(0.0).round();
        let feed_rect = snap_rect(Rect::new(0.0, header_rect.bottom(), vw, feed_h), s);
        self.layout.feed_rect = feed_rect;
        self.render_feed(&mut args, feed_rect, s, &mut commands);

        let dist_from_bottom_dp =
            ((self.max_scroll_px as f32 - self.scroll_y_px).max(0.0) / s).round();
        if feed_h >= 46.0
            && (dist_from_bottom_dp > JUMP_TO_BOTTOM_THRESHOLD_DP
                || args.snapshot.has_newer_messages)
        {
            let btn_w = 88.0;
            let btn_h = 34.0;
            let br = snap_rect(
                Rect::new(
                    (vw - btn_w - 16.0).round(),
                    (feed_rect.bottom() - btn_h - 12.0).round(),
                    btn_w,
                    btn_h,
                ),
                s,
            );
            let label = "↓ Вниз".to_owned();
            args.list.rounded_rect(br, [17.0; 4], palette::BTN_NEUTRAL);
            args.list
                .rounded_rect_border(br, [17.0; 4], 1.0, palette::BORDER);
            draw_centered_text(args.list, args.text, br, &label, 13.0, palette::TEXT, s);
            self.layout.jump_to_bottom_rect = Some(br);
            self.layout.jump_to_bottom_label = Some(label);
            self.hits
                .push((NODE_JUMP_BOTTOM, br, ChatHitAction::JumpToBottom));
        }

        if let (Some(line), Some(tr)) = (typing_line, typing_rect) {
            draw_left_text(
                args.list,
                args.text,
                tr,
                &line,
                12.0,
                palette::TEXT_MUTED,
                s,
            );
            self.layout.typing_text = Some(line);
        }
        if let (Some(reply_id), Some(rr)) = (self.reply_to_id, reply_bar_rect) {
            self.render_reply_bar(&mut args, reply_id, rr, s);
        }
        if let Some(pr) = pending_uploads_rect {
            self.render_pending_uploads_tray(&mut args, &active_pending, pr, s);
        }
        self.render_composer(&mut args, composer_rect, input_h, s);

        if let Some(overlay) = args.stack.top_interactive_overlay()
            && let OverlayKind::BottomSheet {
                kind,
                drag_offset_px,
                ..
            } = overlay.kind
        {
            let drag_dp = (drag_offset_px / s).round();
            match kind {
                BottomSheetKind::ChatMembersAndSearch => {
                    self.draw_members_search_sheet(SheetDrawArgs {
                        list: args.list,
                        text: args.text,
                        avatars: args.avatars,
                        snapshot: args.snapshot,
                        chat_id: args.chat_id,
                        ime_texts: args.ime_texts,
                        focused: args.focused_field,
                        native_ime_overlay: args.native_ime_overlay,
                        insets: args.insets,
                        vp: (vw, vh),
                        drag_dp,
                        s,
                    });
                }
                BottomSheetKind::ChatAttachPicker => {
                    self.draw_attach_picker_sheet(
                        args.list,
                        args.text,
                        args.insets,
                        (vw, vh),
                        drag_dp,
                        s,
                    );
                }
                _ => {}
            }
        }

        commands
    }

    fn render_header(&mut self, args: &mut ChatRenderArgs<'_>, rect: Rect, s: f32) {
        let list = &mut *args.list;
        let ts = &mut *args.text;
        let avatars = &mut *args.avatars;
        let snapshot = args.snapshot;
        let chat_id = args.chat_id;
        list.rounded_rect(rect, [0.0; 4], palette::BG_PANEL);
        list.rounded_rect(
            Rect::new(rect.x, rect.bottom() - 1.0, rect.w, 1.0),
            [0.0; 4],
            palette::BORDER,
        );

        let back_r = snap_rect(Rect::new(8.0, rect.y + 6.0, 44.0, 44.0), s);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Back,
            back_r,
            20.0,
            palette::TEXT,
        );
        self.hits.push((NODE_BACK, back_r, ChatHitAction::Back));

        let menu_r = snap_rect(Rect::new(rect.w - 48.0, rect.y + 6.0, 44.0, 44.0), s);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::More,
            menu_r,
            20.0,
            palette::TEXT,
        );
        self.hits
            .push((NODE_MENU, menu_r, ChatHitAction::OpenMenuSheet));

        let call_r = snap_rect(Rect::new(menu_r.x - 46.0, rect.y + 6.0, 44.0, 44.0), s);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Phone,
            call_r,
            19.0,
            palette::TEXT,
        );
        self.hits
            .push((NODE_CALL, call_r, ChatHitAction::StartCall));

        let chat = snapshot.chats.iter().find(|c| c.id == chat_id);
        let title = chat
            .map(|c| c.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or("Чат");
        let av_r = snap_rect(
            Rect::new(back_r.right() + 4.0, rect.y + 10.0, 36.0, 36.0),
            s,
        );

        let subtitle = if let Some(c) = chat {
            if c.kind == ChatKind::Dm {
                let (peer_id, peer_hash) = resolve_dm_peer_avatar(snapshot, c);
                self.pinned_avatar_ids.insert(peer_id);
                let online = snapshot.online_user_ids.contains(&peer_id);
                draw_user_avatar(
                    list,
                    ts,
                    avatars,
                    snapshot,
                    UserAvatarSpec {
                        user_id: peer_id,
                        display_name: title,
                        avatar_hash: peer_hash,
                        rect: av_r,
                        is_group: false,
                        scale: s,
                    },
                );
                if online {
                    "В сети".to_owned()
                } else {
                    "Не в сети".to_owned()
                }
            } else {
                draw_group_badge(list, ts, av_r, title, s);
                let members = snapshot
                    .chat_members
                    .get(&chat_id)
                    .map(Vec::len)
                    .unwrap_or(0);
                let online = snapshot
                    .chat_members
                    .get(&chat_id)
                    .map(|ms| ms.iter().filter(|m| m.online).count())
                    .unwrap_or(0);
                if online > 0 {
                    format!("{members} участников · {online} в сети")
                } else if members > 0 {
                    format!("{members} участников")
                } else {
                    "Группа".to_owned()
                }
            }
        } else {
            draw_group_badge(list, ts, av_r, title, s);
            String::new()
        };

        let tx = av_r.right() + 10.0;
        let tw = (call_r.x - tx - 8.0).max(60.0);
        let mut p = Paragraph::new(Wrap::Words);
        let title_line = format!("{}\n", truncate_single_line(title, 28));
        p.push(&title_line, TextStyle::sans_bold(15.0, palette::TEXT));
        if !subtitle.is_empty() {
            p.push(&subtitle, TextStyle::sans(12.0, palette::TEXT_SECONDARY));
        }
        p.layout(ts, tw, s);
        let ty = round_px(rect.y + (rect.h - p.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &p, round_px(tx, s) / s, ty);

        self.layout.header_rect = rect;
        self.layout.back_rect = back_r;
        self.layout.call_rect = call_r;
        self.layout.menu_rect = menu_r;
    }

    fn render_reply_bar(
        &mut self,
        args: &mut ChatRenderArgs<'_>,
        reply_id: Uuid,
        rect: Rect,
        s: f32,
    ) {
        let list = &mut *args.list;
        let ts = &mut *args.text;
        let snapshot = args.snapshot;
        let chat_id = args.chat_id;
        list.rounded_rect(rect, [0.0; 4], palette::BG_PANEL);
        list.rounded_rect(
            Rect::new(rect.x, rect.y, rect.w, 1.0),
            [0.0; 4],
            palette::BORDER,
        );
        let bar = snap_rect(Rect::new(12.0, rect.y + 8.0, 3.0, rect.h - 16.0), s);
        list.rounded_rect(bar, [1.5; 4], palette::ACCENT);

        let close_r = snap_rect(Rect::new(rect.w - 44.0, rect.y, 44.0, rect.h), s);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Close,
            close_r,
            16.0,
            palette::TEXT_SECONDARY,
        );
        self.hits
            .push((NODE_REPLY_CLOSE, close_r, ChatHitAction::DismissReply));

        let (author, snippet) = snapshot
            .messages
            .iter()
            .find(|m| m.id == reply_id)
            .map(|m| {
                let a = if snapshot.me.as_ref().map(|me| me.id) == Some(m.sender_id) {
                    "Вы".to_owned()
                } else {
                    resolve_sender_name(snapshot, chat_id, m.sender_id)
                };
                (a, truncate_single_line(&m.body, 56))
            })
            .unwrap_or_else(|| ("Сообщение".to_owned(), String::new()));
        let header_line = format!("Ответ на {author}");
        let mut p = Paragraph::new(Wrap::Words);
        let hdr = format!("{header_line}\n");
        p.push(&hdr, TextStyle::sans_bold(12.0, palette::ACCENT_FOCUS));
        p.push(&snippet, TextStyle::sans(12.0, palette::TEXT_SECONDARY));
        p.layout(ts, (close_r.x - 24.0).max(60.0), s);
        ts.draw_paragraph(
            list,
            &p,
            round_px(22.0, s) / s,
            round_px(rect.y + 6.0, s) / s,
        );

        self.layout.reply_bar_rect = Some(rect);
        self.layout.reply_bar_text = Some(header_line);
        self.layout.reply_bar_close_rect = Some(close_r);
    }

    fn render_pending_uploads_tray(
        &mut self,
        args: &mut ChatRenderArgs<'_>,
        pending: &[AttachmentDto],
        rect: Rect,
        s: f32,
    ) {
        let list = &mut *args.list;
        let ts = &mut *args.text;
        list.rounded_rect(rect, [0.0; 4], palette::BG_PANEL);
        list.rounded_rect(
            Rect::new(rect.x, rect.y, rect.w, 1.0),
            [0.0; 4],
            palette::BORDER,
        );
        self.layout.pending_uploads_rect = Some(rect);
        let mut cx = 10.0f32;
        let chip_h = 28.0;
        let chip_y = (rect.y + (rect.h - chip_h) * 0.5).round();
        let max_x = (rect.right() - 10.0).max(cx);
        for (idx, att) in pending.iter().enumerate() {
            let label = truncate_single_line(&att.original_filename, 18);
            let chip_w = ((label.chars().count() as f32 * 6.8) + 36.0)
                .clamp(72.0, 168.0)
                .round();
            if cx + chip_w > max_x && idx > 0 {
                let remaining = pending.len().saturating_sub(idx);
                let more = format!("+{remaining}");
                let more_w = 34.0;
                if cx + more_w <= max_x {
                    let mr = snap_rect(Rect::new(cx, chip_y, more_w, chip_h), s);
                    list.rounded_rect(mr, [10.0; 4], palette::SURFACE);
                    list.rounded_rect_border(mr, [10.0; 4], 1.0, palette::BORDER);
                    draw_centered_text(list, ts, mr, &more, 11.5, palette::TEXT_SECONDARY, s);
                }
                break;
            }
            let chip_r = snap_rect(Rect::new(cx, chip_y, chip_w.min(max_x - cx), chip_h), s);
            list.rounded_rect(chip_r, [10.0; 4], palette::SURFACE);
            list.rounded_rect_border(chip_r, [10.0; 4], 1.0, palette::BORDER);

            let close_r = snap_rect(
                Rect::new((chip_r.right() - 24.0).round(), chip_r.y, 24.0, chip_r.h),
                s,
            );
            let text_r = Rect::new(
                chip_r.x + 8.0,
                chip_r.y,
                (close_r.x - chip_r.x - 10.0).max(20.0),
                chip_r.h,
            );
            draw_left_text(list, ts, text_r, &label, 12.0, palette::TEXT, s);
            draw_icon(
                list,
                ts,
                args.icons,
                Icon::Close,
                close_r,
                13.0,
                palette::TEXT_SECONDARY,
            );
            self.hits.push((
                GestureNodeId(NODE_PENDING_UPLOAD_BASE + idx as u64),
                close_r,
                ChatHitAction::RemovePendingUpload(att.id),
            ));
            self.layout
                .pending_upload_remove_rects
                .push((att.id, close_r));
            cx = (chip_r.right() + 6.0).round();
        }
    }

    fn render_composer(&mut self, args: &mut ChatRenderArgs<'_>, rect: Rect, input_h: f32, s: f32) {
        let list = &mut *args.list;
        let ts = &mut *args.text;
        let text = args
            .ime_texts
            .get(&ImeFieldId::ChatComposer)
            .map(String::as_str)
            .unwrap_or("");
        let focused = args.focused_field == Some(ImeFieldId::ChatComposer);
        list.rounded_rect(rect, [0.0; 4], palette::BG_PANEL);
        list.rounded_rect(
            Rect::new(rect.x, rect.y, rect.w, 1.0),
            [0.0; 4],
            palette::BORDER,
        );
        let btn_y = (rect.bottom() - 8.0 - COMPOSER_MIN_HEIGHT_DP).round();
        let attach_r = snap_rect(Rect::new(10.0, btn_y, 44.0, COMPOSER_MIN_HEIGHT_DP), s);
        list.rounded_rect(attach_r, [12.0; 4], palette::BTN_NEUTRAL);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Plus,
            attach_r,
            20.0,
            palette::TEXT,
        );
        self.hits
            .push((NODE_ATTACH, attach_r, ChatHitAction::OpenAttach));

        let send_r = snap_rect(
            Rect::new(rect.w - 54.0, btn_y, 44.0, COMPOSER_MIN_HEIGHT_DP),
            s,
        );
        let send_bg = if text.trim().is_empty() && self.pending_upload_ids.is_empty() {
            palette::BTN_NEUTRAL
        } else {
            palette::ACCENT
        };
        list.rounded_rect(send_r, [12.0; 4], send_bg);
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Send,
            send_r,
            19.0,
            palette::TEXT,
        );
        self.hits
            .push((NODE_SEND, send_r, ChatHitAction::SendMessage));

        let input_x = (attach_r.right() + 8.0).round();
        let input_w = (send_r.x - input_x - 8.0).max(80.0).round();
        let input_r = snap_rect(
            Rect::new(input_x, (rect.y + 8.0).round(), input_w, input_h),
            s,
        );
        list.rounded_rect(input_r, [12.0; 4], palette::BG);
        let border = if focused {
            palette::ACCENT_FOCUS
        } else {
            palette::BORDER
        };
        list.rounded_rect_border(input_r, [12.0; 4], 1.0, border);

        let picker_r = snap_rect(
            Rect::new(input_r.right() - 40.0, btn_y + 4.0, 36.0, 36.0),
            s,
        );
        draw_icon(
            list,
            ts,
            args.icons,
            Icon::Smile,
            picker_r,
            19.0,
            palette::TEXT_SECONDARY,
        );
        self.hits
            .push((NODE_PICKER_TOGGLE, picker_r, ChatHitAction::TogglePicker));

        let suppress_composer_text =
            args.native_ime_overlay && !args.stack.has_interactive_overlay();
        if !suppress_composer_text {
            let text_r = Rect::new(
                input_r.x + 12.0,
                input_r.y,
                (picker_r.x - input_r.x - 16.0).max(40.0),
                input_r.h,
            );
            let (shown, color) = if text.is_empty() {
                ("Сообщение...", palette::TEXT_MUTED)
            } else {
                (text, palette::TEXT)
            };
            draw_left_text(list, ts, text_r, shown, 14.5, color, s);
        }
        let input_tap_r = Rect::new(
            input_r.x,
            input_r.y,
            (picker_r.x - input_r.x).max(0.0),
            input_r.h,
        );
        self.hits.push((
            NODE_COMPOSER_INPUT,
            input_tap_r,
            ChatHitAction::FocusComposer,
        ));

        self.layout.composer_rect = rect;
        self.layout.attach_rect = attach_r;
        self.layout.input_rect = input_r;
        self.layout.picker_toggle_rect = picker_r;
        self.layout.send_rect = send_r;
    }

    fn sync_feed_window(
        &mut self,
        ts: &mut TextSystem,
        chat_id: Uuid,
        snapshot: &AppStateSnapshot,
        s: f32,
    ) -> (bool, Option<SavedFeedAnchor>) {
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let scale_bits = s.to_bits();
        let same_context = self.sync_meta.chat_id == Some(chat_id)
            && self.sync_meta.me_id == me_id
            && self.sync_meta.scale_bits == scale_bits;

        if same_context && snapshot.revision != 0 && self.sync_meta.revision == snapshot.revision {
            return (false, None);
        }

        if self.sync_meta.chat_id != Some(chat_id) {
            self.older_load_requested_oldest_seq = None;
        }

        let msgs: Vec<&MessageDto> = snapshot
            .messages
            .iter()
            .filter(|m| m.chat_id == chat_id)
            .collect();
        let outbox_items: Vec<&OutboxItemView> = snapshot
            .outbox
            .iter()
            .filter(|o| o.chat_id == chat_id)
            .collect();
        let old_len = self.window.len();
        let new_len = msgs.len() + outbox_items.len();

        let save_anchor = |win: &Window<MobileMessageItem>,
                           pinned: bool,
                           scroll_y_px: f32|
         -> Option<SavedFeedAnchor> {
            if pinned || win.is_empty() || win.width() <= 0 {
                return None;
            }
            let y = win.content_top() + scroll_y_px.round() as i64;
            let (anchor_idx, frac) = win.anchor(y);
            let anchor_ids = [
                win.items().get(anchor_idx).map(|m| m.id),
                win.items().get(anchor_idx + 1).map(|m| m.id),
                anchor_idx
                    .checked_sub(1)
                    .and_then(|i| win.items().get(i))
                    .map(|m| m.id),
            ];
            Some((anchor_idx, anchor_ids, frac))
        };

        self.sync_meta = FeedSyncMeta {
            chat_id: Some(chat_id),
            me_id,
            scale_bits,
            revision: snapshot.revision,
        };

        if !same_context || old_len == 0 || new_len == 0 {
            let anchor = if same_context {
                save_anchor(&self.window, self.pinned_to_bottom, self.scroll_y_px)
            } else {
                None
            };
            self.window = build_feed_window(chat_id, snapshot, s);
            return (true, anchor);
        }

        let reply_lookup: HashMap<Uuid, &MessageDto> = msgs.iter().map(|m| (m.id, *m)).collect();
        let entry_id = |idx: usize| -> Uuid {
            if idx < msgs.len() {
                msgs[idx].id
            } else {
                outbox_items[idx - msgs.len()].client_msg_id
            }
        };
        let entry_matches = |item: &MobileMessageItem, idx: usize| -> bool {
            if idx < msgs.len() {
                let prev = idx.checked_sub(1).map(|p| msgs[p]);
                item.matches_dto(msgs[idx], prev, snapshot, &reply_lookup)
            } else {
                item.matches_outbox(outbox_items[idx - msgs.len()], snapshot)
            }
        };
        let build_entry = |idx: usize| -> MobileMessageItem {
            if idx < msgs.len() {
                let prev = idx.checked_sub(1).map(|p| msgs[p]);
                MobileMessageItem::from_dto(msgs[idx], prev, snapshot, &reply_lookup, s)
            } else {
                MobileMessageItem::from_outbox(outbox_items[idx - msgs.len()], snapshot, s)
            }
        };

        // Case 1: same prefix, zero or more entries appended at the end.
        if new_len >= old_len
            && self.window.item(0).id == entry_id(0)
            && self.window.item(old_len - 1).id == entry_id(old_len - 1)
        {
            for i in 0..old_len {
                if !entry_matches(self.window.item(i), i) {
                    let item = build_entry(i);
                    self.window.replace_item(ts, i, item);
                }
            }
            for i in old_len..new_len {
                let item = build_entry(i);
                self.window.push(ts, item);
            }
            return (false, None);
        }

        // Case 2: older messages prepended to the front.
        if new_len > old_len {
            let prepended = new_len - old_len;
            if self.window.item(0).id == entry_id(prepended)
                && self.window.item(old_len - 1).id == entry_id(new_len - 1)
            {
                let mut front = Vec::with_capacity(prepended);
                for i in 0..prepended {
                    front.push(build_entry(i));
                }
                self.window.insert_front(front);
                for i in prepended..new_len {
                    if !entry_matches(self.window.item(i), i) {
                        let item = build_entry(i);
                        self.window.replace_item(ts, i, item);
                    }
                }
                return (false, None);
            }
        }

        // Case 3: shared prefix with replaced tail (e.g. optimistic message confirmed/removed).
        let common = old_len.min(new_len);
        let mut diff_idx = 0usize;
        while diff_idx < common && self.window.item(diff_idx).id == entry_id(diff_idx) {
            diff_idx += 1;
        }
        if diff_idx > 0 {
            for i in 0..diff_idx {
                if !entry_matches(self.window.item(i), i) {
                    let item = build_entry(i);
                    self.window.replace_item(ts, i, item);
                }
            }
            let mut tail = Vec::with_capacity(new_len - diff_idx);
            for i in diff_idx..new_len {
                tail.push(build_entry(i));
            }
            self.window.replace_tail(ts, diff_idx, tail);
            return (false, None);
        }

        // Case 4: disjoint list (e.g. JumpAroundSeq) -> full rebuild with anchor preservation.
        let anchor = save_anchor(&self.window, self.pinned_to_bottom, self.scroll_y_px);
        self.window = build_feed_window(chat_id, snapshot, s);
        (true, anchor)
    }

    fn render_feed(
        &mut self,
        args: &mut ChatRenderArgs<'_>,
        feed_rect: Rect,
        s: f32,
        commands: &mut Vec<CoreCommand>,
    ) {
        let list = &mut *args.list;
        let ts = &mut *args.text;
        let avatars = &mut *args.avatars;
        let images = &mut *args.images;
        let snapshot = args.snapshot;
        let chat_id = args.chat_id;
        let (rebuilt, saved_anchor) = self.sync_feed_window(ts, chat_id, snapshot, s);

        if self.window.is_empty() {
            self.max_scroll_px = 0;
            self.scroll_y_px = 0.0;
            self.pending_top_shift_px = 0;
            self.older_load_requested_oldest_seq = None;
            if feed_rect.h >= 24.0 {
                draw_centered_text(
                    list,
                    ts,
                    feed_rect,
                    "Сообщений пока нет",
                    14.5,
                    palette::TEXT_MUTED,
                    s,
                );
            }
            return;
        }

        if !snapshot.has_older_messages {
            self.older_load_requested_oldest_seq = None;
        } else if let (Some(req_seq), Some(first)) = (
            self.older_load_requested_oldest_seq,
            self.window.items().first(),
        ) && first.seq < req_seq
        {
            self.older_load_requested_oldest_seq = None;
        }

        let feed_w_px = (feed_rect.w * s).round().max(1.0) as i64;
        let feed_h_px = (feed_rect.h * s).round().max(1.0) as i64;
        if self.window.width() != feed_w_px {
            let restored_anchor = if let Some((old_idx, anchor_ids, frac)) = saved_anchor {
                let resolved = anchor_ids
                    .iter()
                    .enumerate()
                    .find_map(|(attempt, id_opt)| {
                        let id = (*id_opt)?;
                        let idx = self.window.items().iter().position(|m| m.id == id)?;
                        let f = if attempt == 0 { frac } else { 0.0 };
                        Some((idx, f))
                    })
                    .unwrap_or_else(|| (old_idx.min(self.window.len().saturating_sub(1)), 0.0));
                Some(resolved)
            } else if !self.pinned_to_bottom && self.window.width() > 0 {
                let y = self.window.content_top() + self.scroll_y_px.round() as i64;
                Some(self.window.anchor(y))
            } else {
                None
            };
            let anchor_idx = restored_anchor
                .map(|(idx, _)| idx)
                .unwrap_or_else(|| self.window.len().saturating_sub(1));
            self.window.set_width(ts, feed_w_px, anchor_idx);
            if let Some((idx, frac)) = restored_anchor {
                let restored_y = self.window.scroll_for(idx, frac);
                self.scroll_y_px = (restored_y - self.window.content_top() as f64).round() as f32;
            }
        }

        let prev_top = self.window.content_top();
        let (target_y0, target_y1) = if self.pinned_to_bottom {
            let y1 = self.window.content_bottom();
            (y1 - feed_h_px, y1)
        } else {
            let y0 = prev_top + self.scroll_y_px.round() as i64;
            (y0, y0 + feed_h_px)
        };
        let cover_margin = feed_h_px.saturating_mul(2);
        self.window.set_viewport_window(target_y0, target_y1);
        self.window.ensure_cover(
            ts,
            target_y0.saturating_sub(cover_margin),
            target_y1.saturating_add(cover_margin),
        );

        let work_start = Instant::now();
        let budget_ns = u128::from(WORK_BUDGET_NS);
        while !self.window.complete() {
            let _ = self.window.background_step(ts, 4);
            if work_start.elapsed().as_nanos() >= budget_ns {
                break;
            }
        }
        if self.window.complete() {
            while work_start.elapsed().as_nanos() < budget_ns && self.window.prefetch(ts, 4) {}
        }

        let new_top = self.window.content_top();
        if !self.pinned_to_bottom && new_top != prev_top {
            let delta = prev_top - new_top;
            self.scroll_y_px += delta as f32;
            if !rebuilt {
                self.pending_top_shift_px = self.pending_top_shift_px.saturating_add(delta);
            }
        }

        let content_h_px = (self.window.content_bottom() - new_top).max(0);
        let max_scroll = (content_h_px - feed_h_px).max(0);
        self.max_scroll_px = max_scroll.min(i64::from(i32::MAX)) as i32;
        if self.pinned_to_bottom {
            self.scroll_y_px = self.max_scroll_px as f32;
        } else {
            self.scroll_y_px = self
                .scroll_y_px
                .clamp(0.0, self.max_scroll_px as f32)
                .round();
        }

        // Request older message page when scrolled near the top of loaded history.
        let load_older_threshold_px = (LOAD_OLDER_THRESHOLD_DP * s).round();
        if self.window.at_start()
            && !self.pinned_to_bottom
            && self.scroll_y_px <= load_older_threshold_px
            && snapshot.has_older_messages
            && let Some(oldest_seq) = self.window.items().first().map(|m| m.seq)
            && oldest_seq > 0
            && self.older_load_requested_oldest_seq != Some(oldest_seq)
        {
            self.older_load_requested_oldest_seq = Some(oldest_seq);
            commands.push(CoreCommand::LoadOlderMessages { chat_id });
        }

        if feed_rect.h <= 0.0 {
            return;
        }

        let view_y0 = new_top + self.scroll_y_px.round() as i64;
        let view_y1 = view_y0 + feed_h_px;
        self.window.set_viewport_window(view_y0, view_y1);
        self.window.ensure_cover(ts, view_y0, view_y1);
        let (vis_a, vis_b) = self.window.visible(view_y0, view_y1);
        self.window.materialize(ts, vis_a, vis_b);
        self.window.trim();

        let feed_top_px = (feed_rect.y * s).round() as i64;
        let draw_y0_px = feed_top_px - view_y0;

        list.push_clip(feed_rect);
        self.window.draw(ts, list, vis_a, vis_b, draw_y0_px);
        let mut next_node = NODE_FEED_DYNAMIC_BASE;
        let mut overlay_ctx = FeedOverlayCtx {
            list,
            text: ts,
            avatars,
            images,
            snapshot,
            feed_vp: feed_rect,
            y0_px: draw_y0_px,
            scale: s,
        };
        let mut overlay_out = FeedOverlayOut {
            next_node: &mut next_node,
            hits: &mut self.feed_hits,
            long_hits: &mut self.feed_long_hits,
            rendered_rows: &mut self.layout.rendered_rows,
            pinned_images: &mut self.pinned_image_ids,
            pinned_avatars: &mut self.pinned_avatar_ids,
            commands,
        };
        render_feed_overlays(
            &self.window,
            vis_a,
            vis_b,
            &mut overlay_ctx,
            &mut overlay_out,
        );
        list.pop_clip();
    }
}

fn format_typing_indicator(snapshot: &AppStateSnapshot, chat_id: Uuid) -> Option<String> {
    let typers = snapshot.typing_users.get(&chat_id)?;
    match typers.as_slice() {
        [] => None,
        [one] => Some(format!("{one} печатает…")),
        [a, b] => Some(format!("{a}, {b} печатают…")),
        [a, b, rest @ ..] => Some(format!("{a}, {b} и ещё {} печатают…", rest.len())),
    }
}

fn draw_group_badge(list: &mut DrawList, ts: &mut TextSystem, rect: Rect, title: &str, s: f32) {
    let r = snap_rect(rect, s);
    list.rounded_rect(r, [r.w * 0.5; 4], palette::ACCENT);
    let initials: String = title
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    let label = if initials.is_empty() {
        "?".to_owned()
    } else {
        initials
    };
    draw_centered_text(list, ts, r, &label, 13.0, palette::TEXT, s);
}

fn scale_rect_px(r: Rect, s: f32) -> Rect {
    Rect::new(
        (r.x * s).round(),
        (r.y * s).round(),
        (r.w * s).round(),
        (r.h * s).round(),
    )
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

#[cfg(test)]
mod wave7_tests {
    use super::*;

    #[test]
    fn test_file_tap_opens_immediately_when_ready() {
        let mut screen = MobileChatScreen::new();
        let chat_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();
        screen
            .attachment_local_paths
            .insert(att_id, "/cache/report.pdf".to_owned());

        let out = screen.apply_feed_tap(
            FeedHitAction::DownloadFile {
                attachment_id: att_id,
                mime_type: "application/pdf".to_owned(),
            },
            chat_id,
        );
        assert!(out.commands.is_empty());
        assert_eq!(
            out.shell_effects,
            vec![ShellEffect::OpenFile {
                local_path: "/cache/report.pdf".to_owned(),
                mime: "application/pdf".to_owned(),
            }]
        );
        assert_eq!(screen.pending_open_attachment_id, None);
    }

    #[test]
    fn test_file_tap_downloads_then_opens_once_on_ready_and_clears_on_reset() {
        let mut screen = MobileChatScreen::new();
        let chat_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();

        let out = screen.apply_feed_tap(
            FeedHitAction::DownloadFile {
                attachment_id: att_id,
                mime_type: "application/pdf".to_owned(),
            },
            chat_id,
        );
        assert!(out.shell_effects.is_empty());
        assert!(out.commands.iter().any(|cmd| matches!(
            cmd,
            CoreCommand::DownloadAttachment {
                attachment_id,
                save_path: None
            } if *attachment_id == att_id
        )));
        assert_eq!(screen.pending_open_attachment_id, Some(att_id));

        let mut snap = AppStateSnapshot::default();
        snap.attachment_states.insert(
            att_id,
            AttachmentLoadState::Ready {
                local_path: Some("/cache/report.pdf".to_owned()),
            },
        );
        assert_eq!(
            screen.sync_pending_open(&snap),
            Some(ShellEffect::OpenFile {
                local_path: "/cache/report.pdf".to_owned(),
                mime: "application/pdf".to_owned(),
            })
        );
        // Must fire only once.
        assert_eq!(screen.sync_pending_open(&snap), None);

        // Reset clears pending open state.
        let att2 = Uuid::new_v4();
        let _ = screen.apply_feed_tap(
            FeedHitAction::DownloadFile {
                attachment_id: att2,
                mime_type: "text/plain".to_owned(),
            },
            chat_id,
        );
        assert_eq!(screen.pending_open_attachment_id, Some(att2));
        screen.reset();
        assert_eq!(screen.pending_open_attachment_id, None);
    }

    #[test]
    fn test_remove_pending_upload_emits_core_command() {
        let mut screen = MobileChatScreen::new();
        let chat_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();
        screen.pending_upload_ids.push(att_id);
        let node = GestureNodeId(9002);
        screen.hits.push((
            node,
            Rect::new(0.0, 0.0, 24.0, 24.0),
            ChatHitAction::RemovePendingUpload(att_id),
        ));

        let out = screen.handle_tap(node, chat_id, &HashMap::new(), false);
        assert!(screen.dismissed_pending_uploads.contains(&att_id));
        assert!(!screen.pending_upload_ids.contains(&att_id));
        assert!(out.commands.iter().any(|cmd| matches!(
            cmd,
            CoreCommand::RemovePendingUpload { attachment_id } if *attachment_id == att_id
        )));
    }
}

#[cfg(test)]
mod wave8_tests {
    use chrono::Utc;

    use super::*;

    fn make_test_msg(chat_id: Uuid, seq: i64, sender_id: Uuid, deleted: bool) -> MessageDto {
        let now = Utc::now();
        MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: format!("message {seq}"),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: now,
            edited_at: None,
            deleted_at: deleted.then_some(now),
        }
    }

    #[test]
    fn test_deleted_message_has_no_reply_hit_and_clears_active_reply_preserving_draft() {
        let mut screen = MobileChatScreen::new();
        let chat_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        let active_msg = make_test_msg(chat_id, 1, sender_id, false);
        let deleted_msg = make_test_msg(chat_id, 2, sender_id, true);
        let active_id = active_msg.id;
        let deleted_id = deleted_msg.id;

        let mut snap = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![active_msg, deleted_msg],
            ..AppStateSnapshot::default()
        };
        let stack = ScreenStack::new(ScreenId::Chat(chat_id));
        let mut ime_texts = HashMap::new();
        ime_texts.insert(ImeFieldId::ChatComposer, "my draft".to_owned());
        screen.set_reply_to(Some(active_id));

        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(2.0);
        let mut avatars = AvatarTextureCache::new();
        let mut images = ImageTextureCache::new();
        list.begin(1000, 2000, 2.0, None);
        let _ = screen.render(ChatRenderArgs {
            list: &mut list,
            text: &mut text,
            icons: &mut icons,
            avatars: &mut avatars,
            images: &mut images,
            snapshot: &snap,
            stack: &stack,
            chat_id,
            ime_texts: &ime_texts,
            focused_field: Some(ImeFieldId::ChatComposer),
            native_ime_overlay: false,
            bottom_reserved_px: 0,
            insets: MobileInsets::default(),
            viewport_px: (1000, 2000),
            scale: 2.0,
        });

        assert!(screen.feed_hits.iter().any(|(_, _, a)| matches!(
            a,
            FeedHitAction::ReplyToMessage(id) if *id == active_id
        )));
        assert!(!screen.feed_hits.iter().any(|(_, _, a)| matches!(
            a,
            FeedHitAction::ReplyToMessage(id) if *id == deleted_id
        )));
        assert_eq!(screen.reply_to_id(), Some(active_id));
        assert!(screen.layout().reply_bar_rect.is_some());

        // Deleting the reply target clears reply_to_id and hides reply bar while keeping draft.
        snap.messages[0].deleted_at = Some(Utc::now());
        list.begin(1000, 2000, 2.0, None);
        let _ = screen.render(ChatRenderArgs {
            list: &mut list,
            text: &mut text,
            icons: &mut icons,
            avatars: &mut avatars,
            images: &mut images,
            snapshot: &snap,
            stack: &stack,
            chat_id,
            ime_texts: &ime_texts,
            focused_field: Some(ImeFieldId::ChatComposer),
            native_ime_overlay: false,
            bottom_reserved_px: 0,
            insets: MobileInsets::default(),
            viewport_px: (1000, 2000),
            scale: 2.0,
        });

        assert_eq!(screen.reply_to_id(), None);
        assert!(screen.layout().reply_bar_rect.is_none());
        assert_eq!(
            ime_texts.get(&ImeFieldId::ChatComposer).map(String::as_str),
            Some("my draft")
        );
    }
}
