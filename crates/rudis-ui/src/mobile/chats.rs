//! Mobile `Chats` screen (`ScreenId::Chats`, O1 layout `01-chats-list.png`) and
//! the `NewChatOrGroup` bottom sheet ("Новое ЛС / Новая группа").
//!
//! O1 invariants:
//! - Strictly NO bottom tab bar; profile avatar in top-right header opens `Settings`.
//! - Minimized active call renders a top green banner (`● <Чат> · MM:SS · N мс`,
//!   mute & hangup controls; tapping the banner opens `ScreenId::Call`).
//! - `ГРУППЫ` section renders active call participant tree capped at 6 rows + `+N ещё`,
//!   speaking dot, `LIVE` badge, and "Открыть" / "Войти" button.
//! - `ЛИЧНЫЕ СООБЩЕНИЯ` section renders online dots, unread badges (`99+`), and
//!   incoming call card with "Принять" button.
//! - All call join/accept buttons emit [`ShellEffect::RequestCallJoin`] (pre-flight
//!   `RECORD_AUDIO`/`CAMERA` gate) rather than sending `CoreCommand` directly.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rudis_core::ui_contract::{ActiveCallState, AppStateSnapshot, ChatSummaryView, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{CallKind, CallParticipantDto, CallStatus, CallSummaryDto, ChatKind};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_dm_peer_avatar,
    resolve_user_avatar_hash,
};
use crate::call_panel::active_group_banner_summary;
use crate::sidebar_voice::{
    MAX_VISIBLE_PARTICIPANTS, is_incoming_ringing_dm, is_self_in_call, joined_participant_count,
    joined_participants, resolve_participant_name,
};
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{GestureDrag, GestureNodeId, GestureTarget, safe_mobile_scale};
use super::icons::draw_icon;
use super::ime::{
    AutofillHint, COMPOSER_MIN_HEIGHT_DP, ImeAction, ImeFieldId, ImeFieldSpec, ImeInputType,
    ImeLayer,
};
use super::stack::{BottomSheetKind, OverlayKind, ScreenId, ScreenStack};
use super::{MobileInsets, ShellEffect};

#[path = "chats_sheet.rs"]
mod sheet;
#[cfg(test)]
#[path = "chats_tests.rs"]
mod tests;

pub(crate) const CHATS_NODE_MIN: u64 = 200;
pub(crate) const CHATS_NODE_MAX: u64 = 9999;

const NODE_HEADER_SEARCH: GestureNodeId = GestureNodeId(200);
const NODE_HEADER_ADD: GestureNodeId = GestureNodeId(201);
const NODE_HEADER_AVATAR: GestureNodeId = GestureNodeId(202);
const NODE_CALL_BANNER_OPEN: GestureNodeId = GestureNodeId(203);
const NODE_CALL_BANNER_MUTE: GestureNodeId = GestureNodeId(204);
const NODE_CALL_BANNER_LEAVE: GestureNodeId = GestureNodeId(205);
const NODE_SEARCH_FIELD: GestureNodeId = GestureNodeId(206);
const NODE_SHEET_SCRIM: GestureNodeId = GestureNodeId(300);
const NODE_SHEET_TAB_DM: GestureNodeId = GestureNodeId(301);
const NODE_SHEET_TAB_GROUP: GestureNodeId = GestureNodeId(302);
const NODE_SHEET_SEARCH_FIELD: GestureNodeId = GestureNodeId(303);
const NODE_SHEET_TITLE_FIELD: GestureNodeId = GestureNodeId(304);
const NODE_SHEET_CREATE_GROUP: GestureNodeId = GestureNodeId(305);
const NODE_SHEET_USER_BASE: u64 = 350;
const NODE_DYNAMIC_BASE: u64 = 1000;

/// Active tab inside the "Новое ЛС / Новая группа" bottom sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewChatSheetMode {
    #[default]
    DirectMessage,
    Group,
}

#[derive(Clone, Debug)]
enum ChatsHitAction {
    ToggleSearch,
    OpenNewChatSheet,
    OpenSettings,
    OpenActiveCall,
    ToggleActiveCallMute {
        currently_muted: bool,
    },
    LeaveActiveCall,
    FocusSearch,
    OpenChat(Uuid),
    RequestGroupCallJoin {
        chat_id: Uuid,
    },
    RequestDmCallAccept {
        chat_id: Uuid,
        call_id: Uuid,
        with_video: bool,
    },
}

#[derive(Clone, Debug)]
enum SheetHitAction {
    ScrimTap,
    SetMode(NewChatSheetMode),
    FocusSearch,
    FocusGroupTitle,
    PickUser(Uuid),
    SubmitCreateGroup,
}

/// Summary of rendered group call tree metadata for inspection and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedGroupCallTree {
    pub chat_id: Uuid,
    pub visible_participants: usize,
    pub overflow_count: usize,
    pub has_live_badge: bool,
    pub action_button_rect: Option<Rect>,
}

/// Summary of rendered incoming DM call button for inspection and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedDmAcceptButton {
    pub chat_id: Uuid,
    pub call_id: Uuid,
    pub rect: Rect,
}

/// Layout geometry recorded during the last render of [`MobileChatsScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileChatsLayout {
    /// Always `false` in O1 navigation (no bottom tab bar).
    pub has_bottom_tab_bar: bool,
    pub header_rect: Rect,
    pub header_search_rect: Rect,
    pub header_add_rect: Rect,
    pub header_avatar_rect: Rect,
    pub active_call_banner_rect: Option<Rect>,
    pub active_call_banner_text: Option<String>,
    pub active_call_mute_rect: Option<Rect>,
    pub active_call_leave_rect: Option<Rect>,
    pub search_bar_rect: Option<Rect>,
    pub group_call_trees: Vec<RenderedGroupCallTree>,
    pub dm_accept_buttons: Vec<RenderedDmAcceptButton>,
    pub sheet_rect: Option<Rect>,
    pub sheet_tab_dm_rect: Option<Rect>,
    pub sheet_tab_group_rect: Option<Rect>,
    pub sheet_search_rect: Option<Rect>,
    pub sheet_group_title_rect: Option<Rect>,
    pub sheet_create_button_rect: Option<Rect>,
    pub sheet_user_rects: Vec<(Uuid, Rect)>,
}

/// Outcome of handling a tap on the `Chats` screen or `NewChatOrGroup` sheet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatsTapOutcome {
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
    pub push_screen: Option<ScreenId>,
    pub open_sheet: Option<BottomSheetKind>,
    pub dismiss_sheet_scrim: bool,
    pub close_sheet: bool,
    pub focus_field: Option<Option<ImeFieldId>>,
    pub clear_sheet_fields: bool,
}

/// State of the "Новое ЛС / Новая группа" bottom sheet.
#[derive(Clone, Debug, Default)]
pub struct NewChatSheetState {
    pub mode: NewChatSheetMode,
    pub selected_member_ids: HashSet<Uuid>,
    pub local_error: Option<String>,
}

impl NewChatSheetState {
    pub fn reset(&mut self) {
        self.mode = NewChatSheetMode::DirectMessage;
        self.selected_member_ids.clear();
        self.local_error = None;
    }
}

/// Per-frame render arguments for [`MobileChatsScreen::render`].
pub struct ChatsRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
    pub snapshot: &'a AppStateSnapshot,
    pub stack: &'a ScreenStack,
    pub ime_texts: &'a HashMap<ImeFieldId, String>,
    pub focused_field: Option<ImeFieldId>,
    pub native_ime_overlay: bool,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

struct DrawEnv<'a> {
    list: &'a mut DrawList,
    text: &'a mut TextSystem,
    icons: &'a mut IconRasterizer,
    avatars: &'a mut AvatarTextureCache,
    snapshot: &'a AppStateSnapshot,
    native_ime_overlay: bool,
    s: f32,
}

impl DrawEnv<'_> {
    fn r(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        snap_rect(Rect::new(x, y, w, h), self.s)
    }

    fn fill(&mut self, r: Rect, rad: f32, c: Color) {
        self.list.rounded_rect(r, [rad; 4], c);
    }

    fn outlined(&mut self, r: Rect, rad: f32, fill: Color, border: Color) {
        self.list.rounded_rect(r, [rad; 4], fill);
        self.list.rounded_rect_border(r, [rad; 4], 1.0, border);
    }

    fn line(&mut self, x: f32, y: f32, w: f32, msg: &str, style: TextStyle) {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(msg, style.ellipsis());
        p.layout(self.text, w.max(1.0), self.s);
        let (rx, ry) = (round_px(x, self.s) / self.s, round_px(y, self.s) / self.s);
        self.text.draw_paragraph(self.list, &p, rx, ry);
    }

    fn icon(&mut self, r: Rect, icon: Icon, size_dp: f32, color: Color) {
        draw_icon(self.list, self.text, self.icons, icon, r, size_dp, color);
    }

    fn vline(&mut self, r: Rect, msg: &str, style: TextStyle) -> f32 {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(msg, style);
        p.layout(self.text, r.w.max(1.0), self.s);
        let py = round_px(r.y + ((r.h - p.height_dp()) * 0.5).max(0.0), self.s) / self.s;
        self.text
            .draw_paragraph(self.list, &p, round_px(r.x, self.s) / self.s, py);
        (p.max_line_width_px() / self.s).ceil()
    }

    fn centered(&mut self, r: Rect, label: &str, style: TextStyle) {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(label, style);
        p.layout(self.text, r.w.max(1.0), self.s);
        let lx = round_px(
            r.x + ((r.w - p.max_line_width_px() / self.s) * 0.5).max(0.0),
            self.s,
        );
        let ly = round_px(r.y + ((r.h - p.height_dp()) * 0.5).max(0.0), self.s);
        self.text
            .draw_paragraph(self.list, &p, lx / self.s, ly / self.s);
    }

    fn avatar(&mut self, rect: Rect, name: &str, uid: Uuid, hash: Option<&str>, is_group: bool) {
        let spec = UserAvatarSpec {
            rect,
            display_name: name,
            user_id: uid,
            avatar_hash: hash,
            is_group,
            scale: self.s,
        };
        draw_user_avatar(self.list, self.text, self.avatars, self.snapshot, spec);
    }

    fn input_box(&mut self, r: Rect, fill: Color, val: &str, ph: &str, focused: bool) {
        let border = if focused {
            palette::ACCENT_FOCUS
        } else {
            palette::BORDER
        };
        self.outlined(r, 10.0, fill, border);
        if self.native_ime_overlay {
            return;
        }
        let (shown, col) = if val.is_empty() {
            (ph, palette::TEXT_MUTED)
        } else {
            (val, palette::TEXT)
        };
        let inner = Rect::new(r.x + 12.0, r.y, (r.w - 24.0).max(40.0), r.h);
        self.vline(
            inner,
            &truncate_chars(shown, 42),
            TextStyle::sans(14.0, col),
        );
    }

    fn section_header(&mut self, title: &str, count: usize, x: f32, y: f32, w: f32) -> f32 {
        self.line(
            x,
            y,
            (w - 40.0).max(40.0),
            title,
            TextStyle::sans_bold(11.5, palette::TEXT_MUTED),
        );
        let mut right = Paragraph::new(Wrap::Words);
        right.push(
            &count.to_string(),
            TextStyle::sans(12.0, palette::TEXT_MUTED),
        );
        right.layout(self.text, 40.0, self.s);
        let rx = round_px(x + w - right.max_line_width_px() / self.s, self.s) / self.s;
        self.text
            .draw_paragraph(self.list, &right, rx, round_px(y, self.s) / self.s);
        (y + 22.0).round()
    }

    fn time_and_unread(&mut self, chat: &ChatSummaryView, card: Rect) {
        if let Some(ts) = chat.last_message_at {
            let mut tp = Paragraph::new(Wrap::Words);
            tp.push(
                &ts.format("%H:%M").to_string(),
                TextStyle::sans(11.5, palette::TEXT_MUTED),
            );
            tp.layout(self.text, 48.0, self.s);
            let tx = round_px(
                card.right() - 12.0 - tp.max_line_width_px() / self.s,
                self.s,
            );
            let ty = round_px(card.y + 13.0, self.s);
            self.text
                .draw_paragraph(self.list, &tp, tx / self.s, ty / self.s);
        }
        if chat.unread_count > 0 {
            let txt = format_unread_count(chat.unread_count);
            let bw = if txt.len() >= 3 { 32.0 } else { 22.0 };
            let r = self.r(card.right() - 12.0 - bw, card.y + 35.0, bw, 20.0);
            self.fill(r, 10.0, palette::ACCENT);
            self.centered(r, &txt, TextStyle::sans_bold(11.0, palette::TEXT));
        }
    }
}

/// Mobile `Chats` screen (O1) and `NewChatOrGroup` bottom sheet controller.
#[derive(Clone, Debug)]
pub struct MobileChatsScreen {
    search_open: bool,
    scroll_y_px: f32,
    content_height_px: f32,
    viewport_height_px: f32,
    needs_scroll_redraw: bool,
    sheet: NewChatSheetState,
    layout: MobileChatsLayout,
    hits: Vec<(GestureNodeId, Rect, ChatsHitAction)>,
    sheet_hits: Vec<(GestureNodeId, Rect, SheetHitAction)>,
    rendered_avatar_ids: HashSet<Uuid>,
}

impl Default for MobileChatsScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileChatsScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            search_open: false,
            scroll_y_px: 0.0,
            content_height_px: 0.0,
            viewport_height_px: 0.0,
            needs_scroll_redraw: false,
            sheet: NewChatSheetState::default(),
            layout: MobileChatsLayout::default(),
            hits: Vec::with_capacity(32),
            sheet_hits: Vec::with_capacity(24),
            rendered_avatar_ids: HashSet::new(),
        }
    }

    #[must_use]
    pub fn layout(&self) -> &MobileChatsLayout {
        &self.layout
    }

    #[must_use]
    pub fn sheet(&self) -> &NewChatSheetState {
        &self.sheet
    }

    pub fn sheet_mut(&mut self) -> &mut NewChatSheetState {
        &mut self.sheet
    }

    #[must_use]
    pub const fn is_search_open(&self) -> bool {
        self.search_open
    }

    pub fn set_search_open(&mut self, open: bool) {
        self.search_open = open;
    }

    #[must_use]
    pub fn rendered_avatar_ids(&self) -> &HashSet<Uuid> {
        &self.rendered_avatar_ids
    }

    pub fn on_logout(&mut self) {
        self.search_open = false;
        self.scroll_y_px = 0.0;
        self.needs_scroll_redraw = false;
        self.sheet.reset();
        self.hits.clear();
        self.sheet_hits.clear();
        self.rendered_avatar_ids.clear();
    }

    pub fn take_scroll_redraw_needed(&mut self) -> bool {
        std::mem::take(&mut self.needs_scroll_redraw)
    }

    pub fn scroll_by_px(&mut self, dy_px: f32) {
        if dy_px.is_finite() {
            let max_s = (self.content_height_px - self.viewport_height_px).max(0.0);
            self.scroll_y_px = (self.scroll_y_px + dy_px).clamp(0.0, max_s).round();
        }
    }

    pub fn set_scroll_y_px(&mut self, pos_px: f32) {
        if pos_px.is_finite() {
            let max_s = (self.content_height_px - self.viewport_height_px).max(0.0);
            self.scroll_y_px = pos_px.clamp(0.0, max_s).round();
        }
    }

    #[must_use]
    pub fn max_scroll_px(&self) -> i32 {
        (self.content_height_px - self.viewport_height_px)
            .max(0.0)
            .round() as i32
    }

    #[must_use]
    pub fn scroll_y_px(&self) -> f32 {
        self.scroll_y_px
    }

    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32, sheet_open: bool) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let (x, y) = (x_px / s, y_px / s);
        if sheet_open {
            let tap = self
                .sheet_hits
                .iter()
                .rev()
                .find(|(_, r, _)| rect_contains(*r, x, y))
                .map(|(id, _, _)| *id);
            let drag = if self
                .layout
                .sheet_rect
                .is_some_and(|r| rect_contains(r, x, y))
            {
                GestureDrag::Sheet(1)
            } else {
                GestureDrag::None
            };
            return GestureTarget {
                tap,
                drag,
                ..GestureTarget::default()
            };
        }
        let tap = self
            .hits
            .iter()
            .rev()
            .find(|(_, r, _)| rect_contains(*r, x, y))
            .map(|(id, _, _)| *id);
        GestureTarget {
            tap,
            drag: GestureDrag::Scroll(GestureNodeId(CHATS_NODE_MIN)),
            ..GestureTarget::default()
        }
    }

    pub fn handle_tap(
        &mut self,
        node_id: GestureNodeId,
        ime_texts: &HashMap<ImeFieldId, String>,
        sheet_open: bool,
    ) -> ChatsTapOutcome {
        if sheet_open {
            return self.handle_sheet_tap(node_id, ime_texts);
        }
        let Some(action) = self
            .hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return ChatsTapOutcome::default();
        };
        let mut out = ChatsTapOutcome::default();
        match action {
            ChatsHitAction::ToggleSearch => {
                self.search_open = !self.search_open;
                out.focus_field = Some(self.search_open.then_some(ImeFieldId::ChatsSearch));
            }
            ChatsHitAction::OpenNewChatSheet => {
                self.sheet.reset();
                out.open_sheet = Some(BottomSheetKind::NewChatOrGroup);
                out.commands.push(CoreCommand::LoadUsers);
                out.focus_field = Some(Some(ImeFieldId::SheetNewChatSearch));
            }
            ChatsHitAction::OpenSettings => {
                out.push_screen = Some(ScreenId::Settings);
                out.focus_field = Some(None);
            }
            ChatsHitAction::OpenActiveCall => {
                out.push_screen = Some(ScreenId::Call);
                out.focus_field = Some(None);
            }
            ChatsHitAction::ToggleActiveCallMute { currently_muted } => {
                out.commands.push(CoreCommand::SetMuted(!currently_muted));
            }
            ChatsHitAction::LeaveActiveCall => out.commands.push(CoreCommand::LeaveCall),
            ChatsHitAction::FocusSearch => out.focus_field = Some(Some(ImeFieldId::ChatsSearch)),
            ChatsHitAction::OpenChat(chat_id) => {
                out.commands.push(CoreCommand::SelectChat {
                    chat_id: Some(chat_id),
                });
                out.push_screen = Some(ScreenId::Chat(chat_id));
                out.focus_field = Some(None);
            }
            ChatsHitAction::RequestGroupCallJoin { chat_id } => {
                out.shell_effects.push(ShellEffect::RequestCallJoin {
                    chat_id,
                    with_video: false,
                    accept_call_id: None,
                });
            }
            ChatsHitAction::RequestDmCallAccept {
                chat_id,
                call_id,
                with_video,
            } => {
                out.shell_effects.push(ShellEffect::RequestCallJoin {
                    chat_id,
                    with_video,
                    accept_call_id: Some(call_id),
                });
            }
        }
        out
    }

    /// Renders the `Chats` screen (O1) and optional `NewChatOrGroup` bottom sheet.
    pub fn render(&mut self, args: ChatsRenderArgs<'_>) {
        let s = safe_mobile_scale(args.scale);
        let (vw, vh) = (args.viewport_px.0 as f32 / s, args.viewport_px.1 as f32 / s);
        self.hits.clear();
        self.sheet_hits.clear();
        self.rendered_avatar_ids.clear();
        self.layout = MobileChatsLayout {
            has_bottom_tab_bar: false,
            ..MobileChatsLayout::default()
        };

        let mut env = DrawEnv {
            list: args.list,
            text: args.text,
            icons: args.icons,
            avatars: args.avatars,
            snapshot: args.snapshot,
            native_ime_overlay: args.native_ime_overlay,
            s,
        };
        env.fill(Rect::new(0.0, 0.0, vw, vh), 0.0, palette::BG);

        let top_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bottom_dp = (args.insets.bottom_px.max(0) as f32 / s).round();
        let mut cy = self.draw_header(&mut env, vw, top_dp);
        if let Some(ac) = env.snapshot.active_call.as_ref() {
            cy = self.draw_active_call_banner(&mut env, ac, vw, cy);
        }
        if self.search_open {
            let prev_overlay = env.native_ime_overlay;
            env.native_ime_overlay =
                args.native_ime_overlay && !args.stack.has_interactive_overlay();
            cy = self.draw_search_bar(&mut env, args.ime_texts, args.focused_field, vw, cy);
            env.native_ime_overlay = prev_overlay;
        }

        let chrome_hits_len = self.hits.len();
        let list_top = cy;
        let list_h = (vh - list_top).max(0.0);
        let clip = env.r(0.0, list_top, vw, list_h);
        env.list.push_clip(clip);
        let query = if self.search_open {
            args.ime_texts
                .get(&ImeFieldId::ChatsSearch)
                .map(String::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase()
        } else {
            String::new()
        };
        let scroll_dp = self.scroll_y_px.round() / s;
        let end_y = self.draw_chat_sections(
            &mut env,
            &query,
            vw,
            list_top,
            vh,
            (list_top + 10.0 - scroll_dp).round(),
        );
        env.list.pop_clip();

        // Clip scrolled list hit-targets to the list viewport and place header/banner/search hits
        // after body hits so scrolled cards can never intercept header taps.
        let mut clipped_hits = Vec::with_capacity(self.hits.len());
        for (id, rect, action) in self.hits.drain(chrome_hits_len..) {
            if let Some(clipped) = intersect_rect(rect, clip) {
                clipped_hits.push((id, clipped, action));
            }
        }
        let chrome_hits: Vec<_> = self.hits.drain(..).collect();
        self.hits = clipped_hits;
        self.hits.extend(chrome_hits);

        self.content_height_px = ((end_y + scroll_dp - list_top + bottom_dp + 20.0) * s).round();
        self.viewport_height_px = (list_h * s).round();
        let max_s = (self.content_height_px - self.viewport_height_px).max(0.0);
        if self.scroll_y_px > max_s {
            let prev = self.scroll_y_px;
            self.scroll_y_px = max_s.round();
            if (self.scroll_y_px - prev).abs() > 0.5 {
                self.needs_scroll_redraw = true;
            }
        }

        if let Some(drag_px) = active_new_chat_sheet_drag(args.stack) {
            self.draw_new_chat_sheet(
                &mut env,
                args.ime_texts,
                args.focused_field,
                args.insets,
                (vw, vh),
                drag_px / s,
            );
        }
    }

    fn draw_header(&mut self, env: &mut DrawEnv<'_>, vw: f32, top_dp: f32) -> f32 {
        let h = 56.0;
        let hdr = env.r(0.0, top_dp, vw, h);
        self.layout.header_rect = hdr;
        env.fill(hdr, 0.0, palette::BG);
        let sep = env.r(0.0, hdr.bottom() - 1.0, vw, 1.0);
        env.fill(sep, 0.0, palette::BORDER);

        let badge = env.r(16.0, top_dp + 12.0, 32.0, 32.0);
        env.fill(badge, 9.0, palette::ACCENT);
        env.centered(badge, "R", TextStyle::sans_bold(16.0, palette::TEXT));
        env.vline(
            Rect::new(badge.right() + 10.0, top_dp, 120.0, h),
            "Rudis",
            TextStyle::sans_bold(19.0, palette::TEXT),
        );

        let (btn, by) = (36.0, top_dp + (h - 36.0) * 0.5);
        let av_r = env.r(vw - 16.0 - btn, by, btn, btn);
        let add_r = env.r(av_r.x - 10.0 - btn, by, btn, btn);
        let srch_r = env.r(add_r.x - 8.0 - btn, by, btn, btn);
        self.layout.header_search_rect = srch_r;
        self.layout.header_add_rect = add_r;
        self.layout.header_avatar_rect = av_r;

        if self.search_open {
            env.fill(srch_r, 10.0, palette::ACCENT);
        }
        env.icon(
            srch_r,
            Icon::Search,
            18.0,
            if self.search_open {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            },
        );
        self.hits
            .push((NODE_HEADER_SEARCH, srch_r, ChatsHitAction::ToggleSearch));

        env.fill(add_r, 10.0, palette::BTN_NEUTRAL);
        env.icon(add_r, Icon::Plus, 18.0, palette::TEXT);
        self.hits
            .push((NODE_HEADER_ADD, add_r, ChatsHitAction::OpenNewChatSheet));

        let (me_id, me_name, me_hash) = env
            .snapshot
            .me
            .as_ref()
            .map(|m| (m.id, m.display_name.as_str(), m.avatar_hash.as_deref()))
            .unwrap_or((Uuid::nil(), "Профиль", None));
        self.rendered_avatar_ids.insert(me_id);
        env.avatar(av_r, me_name, me_id, me_hash, false);
        let dot = env.r(av_r.right() - 9.0, av_r.bottom() - 9.0, 9.0, 9.0);
        env.outlined(dot, 4.5, palette::SUCCESS, palette::BG);
        self.hits
            .push((NODE_HEADER_AVATAR, av_r, ChatsHitAction::OpenSettings));
        hdr.bottom()
    }

    fn draw_active_call_banner(
        &mut self,
        env: &mut DrawEnv<'_>,
        ac: &ActiveCallState,
        vw: f32,
        cy: f32,
    ) -> f32 {
        let bh = 46.0;
        let rect = env.r(0.0, cy, vw, bh);
        env.fill(rect, 0.0, palette::BG_PANEL);
        env.fill(rect, 0.0, palette::SUCCESS.with_alpha(0.16));
        let sep = env.r(0.0, rect.bottom() - 1.0, vw, 1.0);
        env.fill(sep, 0.0, palette::SUCCESS.with_alpha(0.35));

        let dot = env.r(16.0, cy + (bh - 8.0) * 0.5, 8.0, 8.0);
        env.fill(dot, 4.0, palette::SUCCESS);

        let title = env
            .snapshot
            .chats
            .iter()
            .find(|c| c.id == ac.chat_id)
            .map(|c| c.title.as_str())
            .unwrap_or("Звонок");
        let elapsed = format_call_elapsed(ac.started_at);
        let label = match env.snapshot.connection_quality.rtt_ms {
            Some(ms) => format!("{} · {} · {} мс", truncate_chars(title, 22), elapsed, ms),
            None => format!("{} · {}", truncate_chars(title, 26), elapsed),
        };

        let (btn, by) = (32.0, cy + (bh - 32.0) * 0.5);
        let leave_r = env.r(vw - 16.0 - btn, by, btn, btn);
        let mute_r = env.r(leave_r.x - 8.0 - btn, by, btn, btn);
        let tx = dot.right() + 10.0;
        env.vline(
            Rect::new(tx, cy, (mute_r.x - 8.0 - tx).max(40.0), bh),
            &label,
            TextStyle::sans_bold(13.5, palette::TEXT),
        );

        let muted = env.snapshot.local_muted;
        env.fill(
            mute_r,
            8.0,
            if muted {
                palette::ERROR.with_alpha(0.28)
            } else {
                palette::BTN_NEUTRAL
            },
        );
        env.icon(
            mute_r,
            if muted { Icon::MicOff } else { Icon::Mic },
            15.0,
            if muted { palette::ERROR } else { palette::TEXT },
        );
        env.fill(leave_r, 8.0, palette::ERROR);
        env.icon(leave_r, Icon::PhoneOff, 15.0, palette::TEXT);

        self.layout.active_call_banner_rect = Some(rect);
        self.layout.active_call_banner_text = Some(label);
        self.layout.active_call_mute_rect = Some(mute_r);
        self.layout.active_call_leave_rect = Some(leave_r);
        self.hits
            .push((NODE_CALL_BANNER_OPEN, rect, ChatsHitAction::OpenActiveCall));
        self.hits.push((
            NODE_CALL_BANNER_MUTE,
            mute_r,
            ChatsHitAction::ToggleActiveCallMute {
                currently_muted: muted,
            },
        ));
        self.hits.push((
            NODE_CALL_BANNER_LEAVE,
            leave_r,
            ChatsHitAction::LeaveActiveCall,
        ));
        rect.bottom()
    }

    fn draw_search_bar(
        &mut self,
        env: &mut DrawEnv<'_>,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        vw: f32,
        cy: f32,
    ) -> f32 {
        let rect = env.r(16.0, cy + 8.0, (vw - 32.0).max(80.0), 40.0);
        let q = ime_texts
            .get(&ImeFieldId::ChatsSearch)
            .map(String::as_str)
            .unwrap_or("");
        env.input_box(
            rect,
            palette::BG_PANEL,
            q,
            "Поиск чатов...",
            focused == Some(ImeFieldId::ChatsSearch),
        );
        self.layout.search_bar_rect = Some(rect);
        self.hits
            .push((NODE_SEARCH_FIELD, rect, ChatsHitAction::FocusSearch));
        (rect.bottom() + 4.0).round()
    }

    fn draw_chat_sections(
        &mut self,
        env: &mut DrawEnv<'_>,
        query: &str,
        vw: f32,
        list_top: f32,
        vh: f32,
        mut cy: f32,
    ) -> f32 {
        let (pad, card_w) = (16.0, (vw - 32.0).max(160.0));
        let matches = |c: &ChatSummaryView| -> bool {
            query.is_empty()
                || c.title.to_lowercase().contains(query)
                || c.last_message_preview
                    .as_deref()
                    .is_some_and(|p| p.to_lowercase().contains(query))
        };
        let groups: Vec<&ChatSummaryView> = env
            .snapshot
            .chats
            .iter()
            .filter(|c| c.kind == ChatKind::Group && matches(c))
            .collect();
        let dms: Vec<&ChatSummaryView> = env
            .snapshot
            .chats
            .iter()
            .filter(|c| c.kind == ChatKind::Dm && matches(c))
            .collect();

        if groups.is_empty() && dms.is_empty() {
            let msg = if query.is_empty() {
                "Чатов пока нет. Нажмите +, чтобы начать беседу."
            } else {
                "Ничего не найдено"
            };
            env.centered(
                Rect::new(pad, cy + 28.0, card_w, 32.0),
                msg,
                TextStyle::sans(14.0, palette::TEXT_MUTED),
            );
            return (cy + 64.0).round();
        }

        let mut next = NODE_DYNAMIC_BASE;
        if !groups.is_empty() {
            if cy + 22.0 >= list_top && cy <= vh {
                cy = env.section_header("ГРУППЫ", groups.len(), pad, cy, card_w);
            } else {
                cy = (cy + 22.0).round();
            }
            for chat in groups {
                let est_h = estimate_group_card_height(env.snapshot, chat.id);
                if cy + est_h < list_top || cy > vh {
                    cy = (cy + est_h + 8.0).round();
                    continue;
                }
                cy = (self.draw_group_card(env, chat, Rect::new(pad, cy, card_w, 68.0), &mut next)
                    + 8.0)
                    .round();
            }
            cy = (cy + 8.0).round();
        }
        if !dms.is_empty() {
            if cy + 22.0 >= list_top && cy <= vh {
                cy = env.section_header("ЛИЧНЫЕ СООБЩЕНИЯ", dms.len(), pad, cy, card_w);
            } else {
                cy = (cy + 22.0).round();
            }
            for chat in dms {
                if cy + 66.0 < list_top || cy > vh {
                    cy = (cy + 66.0 + 6.0).round();
                    continue;
                }
                cy = (self.draw_dm_row(env, chat, Rect::new(pad, cy, card_w, 66.0), &mut next)
                    + 6.0)
                    .round();
            }
        }
        cy
    }

    fn draw_group_card(
        &mut self,
        env: &mut DrawEnv<'_>,
        chat: &ChatSummaryView,
        b: Rect,
        next: &mut u64,
    ) -> f32 {
        let call = resolve_group_call_summary(env.snapshot, chat.id);
        let in_call = env
            .snapshot
            .active_call
            .as_ref()
            .is_some_and(|ac| ac.chat_id == chat.id)
            || call.is_some_and(|c| is_self_in_call(env.snapshot, c));
        let joined_count = call.map(joined_participant_count).unwrap_or(0);

        let card = snap_rect(b, env.s);
        if in_call {
            env.fill(card, 12.0, palette::BG_PANEL);
            env.outlined(
                card,
                12.0,
                palette::SUCCESS.with_alpha(0.08),
                palette::SUCCESS.with_alpha(0.35),
            );
        } else {
            env.outlined(card, 12.0, palette::SURFACE, palette::BORDER);
        }
        self.hits
            .push((alloc_node(next), card, ChatsHitAction::OpenChat(chat.id)));

        let av = env.r(b.x + 12.0, b.y + 13.0, 42.0, 42.0);
        env.avatar(av, &chat.title, chat.id, None, true);

        let tx = av.right() + 12.0;
        let tw = (card.right() - 12.0 - if in_call { 86.0 } else { 52.0 } - tx).max(60.0);
        env.line(
            tx,
            b.y + 13.0,
            tw,
            &truncate_chars(&chat.title, 28),
            TextStyle::sans_bold(15.0, palette::TEXT),
        );

        let (sub, col) = if in_call {
            let n = env
                .snapshot
                .active_call
                .as_ref()
                .filter(|a| a.chat_id == chat.id)
                .map(|a| a.participants.len())
                .unwrap_or(joined_count)
                .max(1);
            (
                format!("В звонке · {n} {}", plural_participants(n)),
                palette::SUCCESS,
            )
        } else {
            (
                truncate_chars(
                    chat.last_message_preview
                        .as_deref()
                        .unwrap_or("Нет сообщений"),
                    64,
                ),
                palette::TEXT_MUTED,
            )
        };
        env.line(tx, b.y + 36.0, tw, &sub, TextStyle::sans(13.0, col));

        let mut open_btn = None;
        if in_call {
            let btn = env.r(card.right() - 90.0, b.y + 18.0, 78.0, 32.0);
            env.fill(btn, 8.0, palette::ACCENT);
            env.centered(btn, "Открыть", TextStyle::sans_bold(13.0, palette::TEXT));
            self.hits
                .push((alloc_node(next), btn, ChatsHitAction::OpenActiveCall));
            open_btn = Some(btn);
        } else {
            env.time_and_unread(chat, card);
        }

        let mut bottom = card.bottom();
        if let Some(summary) = call
            && joined_count > 0
        {
            bottom = self.draw_group_call_tree(
                env,
                summary,
                in_call,
                open_btn,
                Rect::new(b.x, (bottom + 6.0).round(), b.w, 0.0),
                next,
            );
        }
        bottom
    }

    fn draw_group_call_tree(
        &mut self,
        env: &mut DrawEnv<'_>,
        summary: &CallSummaryDto,
        in_call: bool,
        open_btn: Option<Rect>,
        origin: Rect,
        next: &mut u64,
    ) -> f32 {
        let chat_id = summary.chat_id;
        let joined = joined_participants(summary);
        let visible = joined.len().min(MAX_VISIBLE_PARTICIPANTS);
        let overflow = joined.len().saturating_sub(MAX_VISIBLE_PARTICIPANTS);
        let (mut cy, start_y, rx, rw) = (
            origin.y,
            origin.y,
            origin.x + 32.0,
            (origin.w - 32.0).max(80.0),
        );

        let mut action_btn = open_btn;
        if !in_call {
            let dot = env.r(rx + 4.0, cy + 12.0, 8.0, 8.0);
            env.fill(dot, 4.0, palette::SUCCESS);
            env.vline(
                Rect::new(dot.right() + 8.0, cy, (rw - 92.0).max(40.0), 32.0),
                &format!("Идёт звонок · {}", joined.len().max(1)),
                TextStyle::sans_bold(13.0, palette::SUCCESS),
            );
            let jr = env.r(rx + rw - 68.0, cy + 2.0, 68.0, 28.0);
            env.fill(jr, 8.0, palette::BTN_NEUTRAL);
            env.centered(jr, "Войти", TextStyle::sans_bold(12.5, palette::TEXT));
            self.hits.push((
                alloc_node(next),
                jr,
                ChatsHitAction::RequestGroupCallJoin { chat_id },
            ));
            action_btn = Some(jr);
            cy = (cy + 36.0).round();
        }

        let mut has_live = false;
        for part in joined.iter().take(visible) {
            has_live |= self.draw_call_tree_row(env, chat_id, part, Rect::new(rx, cy, rw, 30.0));
            cy = (cy + 32.0).round();
        }
        if overflow > 0 {
            env.line(
                rx + 18.0,
                cy + 3.0,
                rw,
                &format!("+{overflow} ещё"),
                TextStyle::sans(12.5, palette::TEXT_MUTED),
            );
            cy = (cy + 22.0).round();
        }
        let th = (cy - start_y - 4.0).max(0.0);
        if th > 0.0 {
            let line_r = env.r(origin.x + 20.0, start_y, 2.0, th);
            env.fill(line_r, 1.0, palette::BORDER);
        }

        self.layout.group_call_trees.push(RenderedGroupCallTree {
            chat_id,
            visible_participants: visible,
            overflow_count: overflow,
            has_live_badge: has_live,
            action_button_rect: action_btn,
        });
        cy
    }

    fn draw_call_tree_row(
        &mut self,
        env: &mut DrawEnv<'_>,
        chat_id: Uuid,
        part: &CallParticipantDto,
        row: Rect,
    ) -> bool {
        let live = env
            .snapshot
            .active_call
            .as_ref()
            .filter(|a| a.chat_id == chat_id)
            .and_then(|a| a.participants.iter().find(|p| p.user_id == part.user_id));
        let speaking = live.is_some_and(|p| p.speaking);
        let sharing = live.is_some_and(|p| p.screen_sharing);

        if speaking {
            env.fill(
                snap_rect(row, env.s),
                8.0,
                palette::SUCCESS.with_alpha(0.12),
            );
            let sp = env.r(row.x + 6.0, row.y + 11.0, 6.0, 6.0);
            env.fill(sp, 3.0, palette::SUCCESS);
        }

        let av = env.r(row.x + 18.0, row.y + 4.0, 22.0, 22.0);
        let name = if env
            .snapshot
            .me
            .as_ref()
            .is_some_and(|m| m.id == part.user_id)
        {
            "Вы".to_owned()
        } else {
            resolve_participant_name(env.snapshot, chat_id, part.user_id)
        };
        let hash = resolve_user_avatar_hash(env.snapshot, Some(chat_id), part.user_id);
        self.rendered_avatar_ids.insert(part.user_id);
        env.avatar(av, &name, part.user_id, hash, false);

        let nx = av.right() + 8.0;
        let nw = env.vline(
            Rect::new(nx, row.y, (row.w - 110.0).max(40.0), row.h),
            &truncate_chars(&name, 22),
            TextStyle::sans(13.0, palette::TEXT),
        );
        if sharing {
            let lr = env.r(nx + nw + 8.0, row.y + 6.0, 38.0, 18.0);
            env.outlined(lr, 4.0, palette::ERROR.with_alpha(0.28), palette::ERROR);
            env.centered(lr, "LIVE", TextStyle::sans_bold(10.0, palette::TEXT));
        }
        let col = if part.muted {
            palette::ERROR
        } else if speaking {
            palette::SUCCESS
        } else {
            palette::TEXT_MUTED
        };
        let icon = if part.muted {
            Icon::MicOff
        } else if part.camera_on {
            Icon::Video
        } else {
            Icon::Mic
        };
        let ir = env.r(row.right() - 24.0, row.y + 4.0, 20.0, 22.0);
        env.icon(ir, icon, 14.0, col);
        sharing
    }

    fn draw_dm_row(
        &mut self,
        env: &mut DrawEnv<'_>,
        chat: &ChatSummaryView,
        b: Rect,
        next: &mut u64,
    ) -> f32 {
        let incoming = incoming_dm_call_for_chat(env.snapshot, chat.id);
        let row = snap_rect(b, env.s);
        if incoming.is_some() {
            env.fill(row, 12.0, palette::BG_PANEL);
            env.outlined(
                row,
                12.0,
                palette::SUCCESS.with_alpha(0.10),
                palette::SUCCESS.with_alpha(0.45),
            );
        } else {
            env.fill(row, 12.0, palette::SURFACE);
        }
        self.hits
            .push((alloc_node(next), row, ChatsHitAction::OpenChat(chat.id)));

        let av = env.r(b.x + 12.0, b.y + 12.0, 42.0, 42.0);
        let (peer_id, peer_hash) = resolve_dm_peer_avatar(env.snapshot, chat);
        self.rendered_avatar_ids.insert(peer_id);
        env.avatar(av, &chat.title, peer_id, peer_hash, false);

        let dot = env.r(av.right() - 10.0, av.bottom() - 10.0, 10.0, 10.0);
        let online = chat.peer_online || env.snapshot.online_user_ids.contains(&peer_id);
        env.outlined(
            dot,
            5.0,
            if online {
                palette::SUCCESS
            } else {
                palette::TEXT_MUTED
            },
            palette::SURFACE,
        );

        let tx = av.right() + 12.0;
        let tw = (row.right() - 12.0 - if incoming.is_some() { 92.0 } else { 56.0 } - tx).max(60.0);
        env.line(
            tx,
            b.y + 12.0,
            tw,
            &truncate_chars(&chat.title, 28),
            TextStyle::sans_bold(15.0, palette::TEXT),
        );

        if let Some((call_id, with_video)) = incoming {
            env.line(
                tx,
                b.y + 36.0,
                tw,
                "Входящий звонок...",
                TextStyle::sans(13.0, palette::SUCCESS),
            );
            let acc = env.r(row.right() - 94.0, b.y + 17.0, 82.0, 32.0);
            env.outlined(
                acc,
                8.0,
                palette::SUCCESS.with_alpha(0.24),
                palette::SUCCESS,
            );
            env.centered(acc, "Принять", TextStyle::sans_bold(13.0, palette::TEXT));
            self.hits.push((
                alloc_node(next),
                acc,
                ChatsHitAction::RequestDmCallAccept {
                    chat_id: chat.id,
                    call_id,
                    with_video,
                },
            ));
            self.layout.dm_accept_buttons.push(RenderedDmAcceptButton {
                chat_id: chat.id,
                call_id,
                rect: acc,
            });
        } else {
            let prev = chat
                .last_message_preview
                .as_deref()
                .unwrap_or("Нет сообщений");
            env.line(
                tx,
                b.y + 36.0,
                tw,
                &truncate_chars(prev, 64),
                TextStyle::sans(13.0, palette::TEXT_MUTED),
            );
            env.time_and_unread(chat, row);
        }
        row.bottom()
    }

    /// Collects IME field candidates for `Chats` and the `NewChatOrGroup` bottom sheet.
    #[must_use]
    pub fn collect_ime_fields(
        &self,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        let s = safe_mobile_scale(scale);
        let h_px = (COMPOSER_MIN_HEIGHT_DP * s).round() as i32;
        let make = |id, layer, r: Rect, ph: &str, ty, action| ImeFieldSpec {
            id,
            layer,
            rect_px: r.scaled(s).snapped(),
            text: ime_texts.get(&id).cloned().unwrap_or_default(),
            placeholder: ph.to_owned(),
            input_type: ty,
            ime_action: action,
            autofill_hint: AutofillHint::None,
            focused: focused == Some(id),
            multiline: false,
            min_height_px: h_px,
            max_height_px: h_px,
        };
        let mut fields = Vec::new();
        if self.search_open
            && let Some(r) = self.layout.search_bar_rect
        {
            fields.push(make(
                ImeFieldId::ChatsSearch,
                ImeLayer::Screen(ScreenId::Chats),
                r,
                "Поиск чатов...",
                ImeInputType::Search,
                ImeAction::Search,
            ));
        }
        if let Some(r) = self.layout.sheet_search_rect {
            fields.push(make(
                ImeFieldId::SheetNewChatSearch,
                ImeLayer::BottomSheet(BottomSheetKind::NewChatOrGroup),
                r,
                "Поиск людей...",
                ImeInputType::Search,
                ImeAction::Search,
            ));
        }
        if self.sheet.mode == NewChatSheetMode::Group
            && let Some(r) = self.layout.sheet_group_title_rect
        {
            fields.push(make(
                ImeFieldId::SheetNewGroupTitle,
                ImeLayer::BottomSheet(BottomSheetKind::NewChatOrGroup),
                r,
                "Название группы",
                ImeInputType::Text,
                ImeAction::Done,
            ));
        }
        fields
    }
}

fn estimate_group_card_height(snapshot: &AppStateSnapshot, chat_id: Uuid) -> f32 {
    let mut h = 68.0_f32;
    let Some(call) = resolve_group_call_summary(snapshot, chat_id) else {
        return h;
    };
    let joined_count = joined_participant_count(call);
    if joined_count == 0 {
        return h;
    }
    let in_call = snapshot
        .active_call
        .as_ref()
        .is_some_and(|ac| ac.chat_id == chat_id)
        || is_self_in_call(snapshot, call);
    let visible = joined_count.min(MAX_VISIBLE_PARTICIPANTS);
    let overflow = joined_count.saturating_sub(MAX_VISIBLE_PARTICIPANTS);
    h += 6.0;
    if !in_call {
        h += 36.0;
    }
    h += visible as f32 * 32.0;
    if overflow > 0 {
        h += 22.0;
    }
    h
}

fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

fn active_new_chat_sheet_drag(stack: &ScreenStack) -> Option<f32> {
    match stack.top_interactive_overlay()?.kind {
        OverlayKind::BottomSheet {
            kind: BottomSheetKind::NewChatOrGroup,
            drag_offset_px,
            ..
        } => Some(drag_offset_px),
        _ => None,
    }
}

fn resolve_group_call_summary(
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
) -> Option<&CallSummaryDto> {
    if let Some(summary) = active_group_banner_summary(snapshot)
        && summary.chat_id == chat_id
    {
        return Some(summary);
    }
    let summary = snapshot.active_calls_by_chat.get(&chat_id)?;
    (summary.kind == CallKind::Group && summary.status == CallStatus::Active).then_some(summary)
}

fn incoming_dm_call_for_chat(snapshot: &AppStateSnapshot, chat_id: Uuid) -> Option<(Uuid, bool)> {
    if let Some(inc) = snapshot.incoming_call.as_ref()
        && inc.chat_id == chat_id
    {
        return Some((inc.call_id, inc.with_video));
    }
    let summary = snapshot.active_calls_by_chat.get(&chat_id)?;
    is_incoming_ringing_dm(snapshot, summary).then_some((summary.id, false))
}

fn alloc_node(next_node: &mut u64) -> GestureNodeId {
    let id = *next_node;
    *next_node = next_node.saturating_add(1).min(CHATS_NODE_MAX);
    GestureNodeId(id)
}

fn format_unread_count(n: u64) -> String {
    if n > 99 {
        "99+".to_owned()
    } else {
        n.to_string()
    }
}

fn format_call_elapsed(started_at: DateTime<Utc>) -> String {
    let secs = Utc::now()
        .signed_duration_since(started_at)
        .num_seconds()
        .max(0);
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn plural_participants(n: usize) -> &'static str {
    let (m100, m10) = (n % 100, n % 10);
    if (11..=14).contains(&m100) {
        "участников"
    } else if m10 == 1 {
        "участник"
    } else if (2..=4).contains(&m10) {
        "участника"
    } else {
        "участников"
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
