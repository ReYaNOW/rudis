//! Collapsible right members panel (~240 dp), in-chat search modal with
//! `around_seq` jump, and Create DM / Create Group / Rename Group / Add Member
//! modals with strict RBAC enforcement (Spec §4.3).

use std::collections::HashSet;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{ChatKind, ChatMemberDto, ChatMemberRole, MessageDto, UserKind};
use rudis_text::{Icon, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{RenderCtx, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash};
use crate::sidebar::{IconPillStyle, draw_icon_pill, draw_section_header};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, ScrollArea, TextInput, TextInputOutcome,
    apply_pointer_cursor, apply_text_cursor, draw_button, draw_card_with_fill, rect_contains,
    round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

#[path = "confirm_modal.rs"]
mod confirm_modal;

pub(crate) use confirm_modal::resolve_sender_name;
pub use confirm_modal::{
    ConfirmModalLayout, PendingMemberRemoval, can_kick_member, can_leave_group,
};

/// Default logical width of the collapsible right members panel.
pub const MEMBERS_PANEL_WIDTH_DP: f32 = 240.0;

const PANEL_HEADER_H: f32 = 52.0;
const MEMBER_ROW_H: f32 = 46.0;
const SECTION_HEADER_H: f32 = 26.0;
const SEARCH_DEBOUNCE_SECS: f32 = 0.18;
const SERVER_SEARCH_PENDING_SECS: f32 = 0.7;
const LOCAL_SEARCH_LIMIT: usize = 50;

/// RBAC §4.3: renaming a group or adding members is allowed only for group owners.
pub fn can_manage_group(chat: &ChatSummaryView) -> bool {
    chat.kind == ChatKind::Group && chat.my_role == Some(ChatMemberRole::Owner)
}

/// Active modal managed by [`MembersSearchState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveModal {
    None,
    Search,
    CreateDm,
    CreateGroup,
    RenameGroup { chat_id: Uuid },
    AddMember { chat_id: Uuid },
}

/// Action hit-box on a single member row in the right panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberRowAction {
    Kick(Uuid),
    Leave(Uuid),
}

/// Recorded hit-boxes for the right members panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MembersPanelLayout {
    pub panel_rect: Rect,
    pub rename_group_rect: Option<Rect>,
    pub add_member_rect: Option<Rect>,
    pub list_viewport_rect: Rect,
    pub member_actions: Vec<(MemberRowAction, Rect)>,
}

/// Recorded hit-boxes for the active modal overlay.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModalLayout {
    pub card_rect: Rect,
    pub close_rect: Rect,
    pub primary_input_rect: Option<Rect>,
    pub submit_rect: Option<Rect>,
    pub list_viewport_rect: Option<Rect>,
    pub search_result_rows: Vec<(Uuid, i64, Rect)>,
    pub user_rows: Vec<(Uuid, Rect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelButton {
    RenameGroup,
    AddMember,
    MemberAction(MemberRowAction),
}

/// Combined state for the collapsible right members panel and chat modals.
#[derive(Clone, Debug)]
pub struct MembersSearchState {
    pub panel_open: bool,
    pub modal: ActiveModal,
    pub search_input: TextInput,
    pub search_scroll: ScrollArea,
    pub title_input: TextInput,
    pub user_filter_input: TextInput,
    pub selected_member_ids: HashSet<Uuid>,
    pub members_scroll: ScrollArea,
    pub modal_list_scroll: ScrollArea,
    search_debounce_secs: Option<f32>,
    last_submitted_query: Option<String>,
    last_submitted_chat_id: Option<Uuid>,
    server_search_pending_secs: Option<f32>,
    last_server_results_sig: Vec<Uuid>,
    hovered_search_row: Option<usize>,
    hovered_user_row: Option<Uuid>,
    hovered_panel_btn: Option<PanelButton>,
    hovered_modal_close: bool,
    hovered_modal_submit: bool,
    pending_jumped_seq: Option<(Uuid, i64)>,
    panel_layout: MembersPanelLayout,
    modal_layout: ModalLayout,
    confirm_modal: confirm_modal::ConfirmModalState,
}

impl Default for MembersSearchState {
    fn default() -> Self {
        Self::new()
    }
}

impl MembersSearchState {
    pub fn new() -> Self {
        Self {
            panel_open: true,
            modal: ActiveModal::None,
            search_input: TextInput::single_line("Поиск по сообщениям...").with_font_size(14.0),
            search_scroll: ScrollArea::new(),
            title_input: TextInput::single_line("Название группы").with_font_size(14.0),
            user_filter_input: TextInput::single_line("Фильтр пользователей...")
                .with_font_size(13.0),
            selected_member_ids: HashSet::new(),
            members_scroll: ScrollArea::new(),
            modal_list_scroll: ScrollArea::new(),
            search_debounce_secs: None,
            last_submitted_query: None,
            last_submitted_chat_id: None,
            server_search_pending_secs: None,
            last_server_results_sig: Vec::new(),
            hovered_search_row: None,
            hovered_user_row: None,
            hovered_panel_btn: None,
            hovered_modal_close: false,
            hovered_modal_submit: false,
            pending_jumped_seq: None,
            panel_layout: MembersPanelLayout::default(),
            modal_layout: ModalLayout::default(),
            confirm_modal: confirm_modal::ConfirmModalState::default(),
        }
    }

    pub fn panel_layout(&self) -> &MembersPanelLayout {
        &self.panel_layout
    }

    pub fn modal_layout(&self) -> &ModalLayout {
        &self.modal_layout
    }

    pub fn confirm_modal_layout(&self) -> &ConfirmModalLayout {
        self.confirm_modal.layout()
    }

    pub fn pending_member_removal(&self) -> Option<&PendingMemberRemoval> {
        self.confirm_modal.pending()
    }

    pub fn has_open_modal(&self) -> bool {
        self.modal != ActiveModal::None || self.confirm_modal.is_open()
    }

    pub fn take_jumped_seq(&mut self) -> Option<(Uuid, i64)> {
        self.pending_jumped_seq.take()
    }

    fn reset_search_tracking(&mut self) {
        self.search_debounce_secs = None;
        self.last_submitted_query = None;
        self.last_submitted_chat_id = None;
        self.server_search_pending_secs = None;
        self.last_server_results_sig.clear();
    }

    pub fn close_modal(&mut self) {
        self.modal = ActiveModal::None;
        self.confirm_modal.close();
        self.search_input.set_focused(false);
        self.title_input.set_focused(false);
        self.user_filter_input.set_focused(false);
        self.hovered_modal_close = false;
        self.hovered_modal_submit = false;
        self.modal_layout = ModalLayout::default();
        self.reset_search_tracking();
    }

    /// Clears all session-bound modal, search, filter, selection, and scroll state.
    pub fn reset_session(&mut self) {
        self.close_modal();
        self.search_input.set_value("");
        self.title_input.set_value("");
        self.user_filter_input.set_value("");
        self.selected_member_ids.clear();
        self.pending_jumped_seq = None;
        self.search_scroll = ScrollArea::new();
        self.members_scroll = ScrollArea::new();
        self.modal_list_scroll = ScrollArea::new();
        self.hovered_search_row = None;
        self.hovered_user_row = None;
        self.hovered_panel_btn = None;
        self.panel_layout = MembersPanelLayout::default();
    }

    pub fn open_search(&mut self) {
        self.modal = ActiveModal::Search;
        self.search_input.set_focused(true);
        self.search_scroll.set_offset_dp(0.0, 1.0);
        self.reset_search_tracking();
        if !self.search_input.value().trim().is_empty() {
            self.search_debounce_secs = Some(SEARCH_DEBOUNCE_SECS);
        }
    }

    pub fn on_chat_changed(&mut self) {
        self.confirm_modal.close();
        if matches!(
            self.modal,
            ActiveModal::RenameGroup { .. } | ActiveModal::AddMember { .. }
        ) {
            self.close_modal();
        }
        self.reset_search_tracking();
        self.search_scroll.set_offset_dp(0.0, 1.0);
        self.hovered_search_row = None;
        if self.modal == ActiveModal::Search && !self.search_input.value().trim().is_empty() {
            self.search_debounce_secs = Some(SEARCH_DEBOUNCE_SECS);
        }
    }

    pub fn effective_search_results<'a>(
        &self,
        state: &'a AppStateSnapshot,
        query: &str,
    ) -> Vec<&'a MessageDto> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let mut results = local_search_messages(&state.messages, trimmed, LOCAL_SEARCH_LIMIT);
        if let Some(chat_id) = state.selected_chat_id {
            results.retain(|msg| msg.chat_id == chat_id);
        }
        let server_results_ready = self.server_search_pending_secs.is_none()
            || search_results_sig(&state.search_results) != self.last_server_results_sig;
        if server_results_ready
            && self.last_submitted_query.as_deref() == Some(trimmed)
            && let Some(chat_id) = state.selected_chat_id
            && self.last_submitted_chat_id == Some(chat_id)
        {
            let tokens = query_tokens(trimmed);
            let mut seen: HashSet<Uuid> = results.iter().map(|m| m.id).collect();
            for msg in &state.search_results {
                if msg.chat_id == chat_id
                    && msg.deleted_at.is_none()
                    && message_matches_tokens(msg, &tokens)
                    && seen.insert(msg.id)
                {
                    results.push(msg);
                }
            }
            results.sort_by_key(|b| std::cmp::Reverse(b.seq));
        }
        results
    }

    pub fn search_empty_state_text(&self, state: &AppStateSnapshot) -> Option<&'static str> {
        let trimmed = self.search_input.value().trim();
        if trimmed.is_empty() {
            return Some("Введите запрос для поиска по сообщениям");
        }
        if !self.effective_search_results(state, trimmed).is_empty() {
            return None;
        }
        let results_changed =
            search_results_sig(&state.search_results) != self.last_server_results_sig;
        let server_pending = self.server_search_pending_secs.is_some() && !results_changed;
        let in_flight = self.search_debounce_secs.is_some()
            || server_pending
            || self.last_submitted_query.as_deref() != Some(trimmed)
            || self.last_submitted_chat_id != state.selected_chat_id;
        if in_flight {
            Some("Поиск...")
        } else {
            Some("Совпадений не найдено")
        }
    }

    pub fn tick_search_debounce(
        &mut self,
        dt_secs: f32,
        state: &AppStateSnapshot,
    ) -> Option<UiAction> {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            0.0
        };

        if self.last_submitted_chat_id.is_some()
            && self.last_submitted_chat_id != state.selected_chat_id
        {
            self.on_chat_changed();
        }

        let current_sig = search_results_sig(&state.search_results);
        if current_sig != self.last_server_results_sig {
            self.last_server_results_sig = current_sig;
            self.server_search_pending_secs = None;
        }

        if let Some(rem) = self.server_search_pending_secs {
            let next = rem - dt;
            if next <= 0.0 {
                self.server_search_pending_secs = None;
            } else {
                self.server_search_pending_secs = Some(next);
            }
        }

        if self.modal != ActiveModal::Search {
            self.search_debounce_secs = None;
            return None;
        }

        let rem = self.search_debounce_secs?;
        let next = rem - dt;
        if next > 0.0 {
            self.search_debounce_secs = Some(next);
            return None;
        }
        self.search_debounce_secs = None;

        let trimmed = self.search_input.value().trim();
        let chat_id = state.selected_chat_id?;
        if trimmed.is_empty() {
            return None;
        }
        if self.last_submitted_query.as_deref() == Some(trimmed)
            && self.last_submitted_chat_id == Some(chat_id)
        {
            return None;
        }

        self.last_submitted_query = Some(trimmed.to_string());
        self.last_submitted_chat_id = Some(chat_id);
        self.last_server_results_sig = search_results_sig(&state.search_results);
        self.server_search_pending_secs = Some(SERVER_SEARCH_PENDING_SECS);

        Some(UiAction::Core(CoreCommand::SearchMessages {
            chat_id,
            query: trimmed.to_string(),
        }))
    }

    pub fn next_search_wake_ms(&self) -> Option<u64> {
        if self.modal != ActiveModal::Search {
            return None;
        }
        let rem_secs = match (self.search_debounce_secs, self.server_search_pending_secs) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let ms = (rem_secs.max(0.0) * 1000.0).ceil() as u64;
        Some(ms.clamp(16, 250))
    }

    pub fn open_create_dm(&mut self) {
        self.modal = ActiveModal::CreateDm;
        self.user_filter_input.set_value("");
        self.user_filter_input.set_focused(true);
        self.modal_list_scroll.set_offset_dp(0.0, 1.0);
    }

    pub fn open_create_group(&mut self) {
        self.modal = ActiveModal::CreateGroup;
        self.title_input.set_value("");
        self.title_input.set_focused(true);
        self.user_filter_input.set_value("");
        self.user_filter_input.set_focused(false);
        self.selected_member_ids.clear();
        self.modal_list_scroll.set_offset_dp(0.0, 1.0);
    }

    pub fn open_rename_group(&mut self, chat_id: Uuid, current_title: &str) {
        self.modal = ActiveModal::RenameGroup { chat_id };
        self.title_input.set_value(current_title);
        self.title_input.set_focused(true);
    }

    pub fn open_add_member(&mut self, chat_id: Uuid) {
        self.modal = ActiveModal::AddMember { chat_id };
        self.user_filter_input.set_value("");
        self.user_filter_input.set_focused(true);
        self.modal_list_scroll.set_offset_dp(0.0, 1.0);
    }

    pub fn toggle_panel(&mut self) {
        self.panel_open = !self.panel_open;
    }

    pub fn desired_panel_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        let mut cursor = UiCursor::Default;
        if !self.panel_open || self.panel_layout.panel_rect.w <= 0.0 {
            return cursor;
        }
        if self.members_scroll.is_hovered() || self.members_scroll.is_dragging() {
            return UiCursor::Pointer;
        }
        if let Some(rect) = self.panel_layout.rename_group_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if let Some(rect) = self.panel_layout.add_member_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if pointer.is_some_and(|(x, y)| rect_contains(self.panel_layout.list_viewport_rect, x, y)) {
            for (_, rect) in &self.panel_layout.member_actions {
                apply_pointer_cursor(*rect, pointer, false, &mut cursor);
            }
        }
        cursor
    }

    pub fn desired_modal_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        if self.confirm_modal.is_open() {
            return self.confirm_modal.desired_cursor(pointer);
        }
        let mut cursor = UiCursor::Default;
        if !self.has_open_modal() {
            return cursor;
        }
        let modal_scroll_active = if self.modal == ActiveModal::Search {
            self.search_scroll.is_hovered() || self.search_scroll.is_dragging()
        } else {
            self.modal_list_scroll.is_hovered() || self.modal_list_scroll.is_dragging()
        };
        if modal_scroll_active {
            return UiCursor::Pointer;
        }
        apply_pointer_cursor(self.modal_layout.close_rect, pointer, false, &mut cursor);
        if let Some(rect) = self.modal_layout.primary_input_rect {
            apply_text_cursor(rect, pointer, &mut cursor);
        }
        if let Some(rect) = self.modal_layout.submit_rect {
            let disabled = matches!(
                self.modal,
                ActiveModal::CreateGroup | ActiveModal::RenameGroup { .. }
            ) && self.title_input.value().trim().is_empty();
            apply_pointer_cursor(rect, pointer, disabled, &mut cursor);
        }
        if let Some(vp) = self.modal_layout.list_viewport_rect
            && pointer.is_some_and(|(x, y)| rect_contains(vp, x, y))
        {
            for (_, _, rect) in &self.modal_layout.search_result_rows {
                apply_pointer_cursor(*rect, pointer, false, &mut cursor);
            }
            for (_, rect) in &self.modal_layout.user_rows {
                apply_pointer_cursor(*rect, pointer, false, &mut cursor);
            }
        }
        cursor
    }

    /// Computes hit-boxes for the right members panel.
    pub fn compute_panel_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        panel_rect: Rect,
        scale: f32,
    ) -> &MembersPanelLayout {
        let s = safe_scale(scale);
        let panel = snap_rect(panel_rect, s);
        let selected_chat = selected_chat(snapshot);
        let can_manage = selected_chat.is_some_and(can_manage_group);

        let btn_sz = 26.0;
        let btn_y = snap_dp(panel.y + (PANEL_HEADER_H - btn_sz) * 0.5, s);
        let (rename_group_rect, add_member_rect) = if can_manage {
            let add_r = snap_rect(
                Rect::new(panel.right() - 10.0 - btn_sz, btn_y, btn_sz, btn_sz),
                s,
            );
            let ren_r = snap_rect(Rect::new(add_r.x - 4.0 - btn_sz, btn_y, btn_sz, btn_sz), s);
            (Some(ren_r), Some(add_r))
        } else {
            (None, None)
        };

        let list_vp = snap_rect(
            Rect::new(
                panel.x,
                panel.y + PANEL_HEADER_H,
                panel.w,
                (panel.h - PANEL_HEADER_H).max(0.0),
            ),
            s,
        );

        let members = active_members(snapshot);
        let (online, offline) = split_online_offline(members, snapshot);
        let mut content_h = 6.0;
        if !online.is_empty() {
            content_h += SECTION_HEADER_H + online.len() as f32 * MEMBER_ROW_H + 6.0;
        }
        if !offline.is_empty() {
            content_h += SECTION_HEADER_H + offline.len() as f32 * MEMBER_ROW_H + 6.0;
        }
        self.members_scroll.set_bounds(list_vp.h, content_h, s);

        let mut member_actions = Vec::new();
        let me_id = snapshot.me.as_ref().map(|u| u.id);
        let mut cy = list_vp.y + 6.0 - self.members_scroll.offset_dp(s);

        let mut collect_group = |group: &[&ChatMemberDto], cy: &mut f32| {
            if group.is_empty() {
                return;
            }
            *cy += SECTION_HEADER_H;
            for member in group {
                let row = snap_rect(
                    Rect::new(
                        panel.x + 8.0,
                        *cy,
                        (panel.w - 16.0).max(40.0),
                        MEMBER_ROW_H - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= list_vp.y
                    && row.y <= list_vp.bottom()
                    && let (Some(chat), Some(me)) = (selected_chat, me_id)
                {
                    let act_r = snap_rect(
                        Rect::new(row.right() - 28.0, row.y + (row.h - 24.0) * 0.5, 24.0, 24.0),
                        s,
                    );
                    if can_leave_group(chat, me, member.user_id) {
                        member_actions.push((MemberRowAction::Leave(member.user_id), act_r));
                    } else if can_kick_member(chat, me, member.user_id) {
                        member_actions.push((MemberRowAction::Kick(member.user_id), act_r));
                    }
                }
                *cy += MEMBER_ROW_H;
            }
            *cy += 6.0;
        };

        collect_group(&online, &mut cy);
        collect_group(&offline, &mut cy);

        self.panel_layout = MembersPanelLayout {
            panel_rect: panel,
            rename_group_rect,
            add_member_rect,
            list_viewport_rect: list_vp,
            member_actions,
        };
        &self.panel_layout
    }

    /// Handles events targeting the right members panel.
    pub fn handle_panel_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        panel_rect: Rect,
        scale: f32,
    ) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if !self.panel_open || panel_rect.w <= 0.0 {
            self.panel_layout = MembersPanelLayout::default();
            self.hovered_panel_btn = None;
            return actions;
        }
        let s = safe_scale(scale);
        if self.panel_layout.panel_rect.w <= 0.0 {
            self.compute_panel_layout(snapshot, panel_rect, s);
        }

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if self.members_scroll.handle_mouse_move(
                    *x_dp,
                    *y_dp,
                    self.panel_layout.list_viewport_rect,
                    s,
                ) {
                    self.hovered_panel_btn = None;
                    self.compute_panel_layout(snapshot, panel_rect, s);
                    return actions;
                }
                self.hovered_panel_btn = if self
                    .panel_layout
                    .rename_group_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PanelButton::RenameGroup)
                } else if self
                    .panel_layout
                    .add_member_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                {
                    Some(PanelButton::AddMember)
                } else {
                    self.panel_layout
                        .member_actions
                        .iter()
                        .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                        .map(|(act, _)| PanelButton::MemberAction(*act))
                };
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } if rect_contains(self.panel_layout.list_viewport_rect, *x_dp, *y_dp) => {
                self.members_scroll.scroll_by(*delta_y_dp, s);
                self.compute_panel_layout(snapshot, panel_rect, s);
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if self.members_scroll.handle_mouse_down(
                    *x_dp,
                    *y_dp,
                    self.panel_layout.list_viewport_rect,
                    s,
                ) {
                    self.compute_panel_layout(snapshot, panel_rect, s);
                    return actions;
                }
                let Some(chat) = selected_chat(snapshot) else {
                    return actions;
                };
                if let Some(r) = self.panel_layout.rename_group_rect
                    && rect_contains(r, *x_dp, *y_dp)
                    && can_manage_group(chat)
                {
                    self.open_rename_group(chat.id, &chat.title);
                    return actions;
                }
                if let Some(r) = self.panel_layout.add_member_rect
                    && rect_contains(r, *x_dp, *y_dp)
                    && can_manage_group(chat)
                {
                    self.open_add_member(chat.id);
                    actions.push(UiAction::Core(CoreCommand::LoadUsers));
                    return actions;
                }
                for (act, r) in &self.panel_layout.member_actions {
                    if rect_contains(*r, *x_dp, *y_dp) {
                        self.confirm_modal.open_for_action(snapshot, chat, *act);
                        break;
                    }
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                ..
            }
            | UiInputEvent::FocusChanged(false) => {
                self.members_scroll.handle_mouse_up();
            }
            _ => {}
        }

        actions
    }

    /// Computes hit-boxes for the currently open modal overlay.
    pub fn compute_modal_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) -> &ModalLayout {
        if !self.has_open_modal() {
            self.modal_layout = ModalLayout::default();
            return &self.modal_layout;
        }
        let s = safe_scale(viewport.scale);
        let vw = viewport.width_dp();
        let vh = viewport.height_dp();

        let (card_w, card_h) = match self.modal {
            ActiveModal::Search => (560.0f32.min(vw - 40.0), 460.0f32.min(vh - 60.0)),
            ActiveModal::CreateDm | ActiveModal::AddMember { .. } => {
                (440.0f32.min(vw - 40.0), 420.0f32.min(vh - 60.0))
            }
            ActiveModal::CreateGroup => (460.0f32.min(vw - 40.0), 470.0f32.min(vh - 60.0)),
            ActiveModal::RenameGroup { .. } => (420.0f32.min(vw - 40.0), 184.0),
            ActiveModal::None => (0.0, 0.0),
        };
        let card = snap_rect(
            Rect::new((vw - card_w) * 0.5, (vh - card_h) * 0.5, card_w, card_h),
            s,
        );
        let close_rect = snap_rect(Rect::new(card.right() - 40.0, card.y + 12.0, 28.0, 28.0), s);

        let mut primary_input_rect = None;
        let mut submit_rect = None;
        let mut list_viewport_rect = None;
        let mut search_result_rows = Vec::new();
        let mut user_rows = Vec::new();

        match &self.modal {
            ActiveModal::Search => {
                let btn_w = 104.0;
                let input_w = (card.w - 32.0 - btn_w - 8.0).max(80.0);
                let in_r = snap_rect(Rect::new(card.x + 16.0, card.y + 54.0, input_w, 36.0), s);
                let sub_r = snap_rect(Rect::new(in_r.right() + 8.0, card.y + 54.0, btn_w, 36.0), s);
                let list_vp = snap_rect(
                    Rect::new(
                        card.x + 16.0,
                        in_r.bottom() + 12.0,
                        card.w - 32.0,
                        (card.bottom() - 16.0 - (in_r.bottom() + 12.0)).max(40.0),
                    ),
                    s,
                );
                let results = self.effective_search_results(snapshot, self.search_input.value());
                let row_h = 62.0;
                let total_h = results.len() as f32 * row_h;
                self.search_scroll.set_bounds(list_vp.h, total_h, s);
                let mut cy = list_vp.y - self.search_scroll.offset_dp(s);
                for msg in results {
                    let row = snap_rect(Rect::new(list_vp.x, cy, list_vp.w, row_h - 6.0), s);
                    if row.bottom() >= list_vp.y && row.y <= list_vp.bottom() {
                        search_result_rows.push((msg.chat_id, msg.seq, row));
                    }
                    cy += row_h;
                }
                primary_input_rect = Some(in_r);
                submit_rect = Some(sub_r);
                list_viewport_rect = Some(list_vp);
            }
            ActiveModal::CreateDm | ActiveModal::AddMember { .. } => {
                let in_r = snap_rect(
                    Rect::new(card.x + 16.0, card.y + 54.0, card.w - 32.0, 34.0),
                    s,
                );
                let list_vp = snap_rect(
                    Rect::new(
                        card.x + 16.0,
                        in_r.bottom() + 12.0,
                        card.w - 32.0,
                        (card.bottom() - 16.0 - (in_r.bottom() + 12.0)).max(40.0),
                    ),
                    s,
                );
                let users = self.modal_candidate_users(snapshot);
                let row_h = 46.0;
                self.modal_list_scroll
                    .set_bounds(list_vp.h, users.len() as f32 * row_h, s);
                let mut cy = list_vp.y - self.modal_list_scroll.offset_dp(s);
                for u in users {
                    let row = snap_rect(Rect::new(list_vp.x, cy, list_vp.w, row_h - 4.0), s);
                    if row.bottom() >= list_vp.y && row.y <= list_vp.bottom() {
                        user_rows.push((u.id, row));
                    }
                    cy += row_h;
                }
                primary_input_rect = Some(in_r);
                list_viewport_rect = Some(list_vp);
            }
            ActiveModal::CreateGroup => {
                let in_r = snap_rect(
                    Rect::new(card.x + 16.0, card.y + 54.0, card.w - 32.0, 36.0),
                    s,
                );
                let sub_r = snap_rect(
                    Rect::new(card.right() - 166.0, card.bottom() - 50.0, 150.0, 34.0),
                    s,
                );
                let list_vp = snap_rect(
                    Rect::new(
                        card.x + 16.0,
                        in_r.bottom() + 12.0,
                        card.w - 32.0,
                        (sub_r.y - 12.0 - (in_r.bottom() + 12.0)).max(40.0),
                    ),
                    s,
                );
                let users = self.modal_candidate_users(snapshot);
                let row_h = 44.0;
                self.modal_list_scroll
                    .set_bounds(list_vp.h, users.len() as f32 * row_h, s);
                let mut cy = list_vp.y - self.modal_list_scroll.offset_dp(s);
                for u in users {
                    let row = snap_rect(Rect::new(list_vp.x, cy, list_vp.w, row_h - 4.0), s);
                    if row.bottom() >= list_vp.y && row.y <= list_vp.bottom() {
                        user_rows.push((u.id, row));
                    }
                    cy += row_h;
                }
                primary_input_rect = Some(in_r);
                submit_rect = Some(sub_r);
                list_viewport_rect = Some(list_vp);
            }
            ActiveModal::RenameGroup { .. } => {
                let in_r = snap_rect(
                    Rect::new(card.x + 16.0, card.y + 60.0, card.w - 32.0, 36.0),
                    s,
                );
                let sub_r = snap_rect(
                    Rect::new(card.right() - 156.0, card.bottom() - 50.0, 140.0, 34.0),
                    s,
                );
                primary_input_rect = Some(in_r);
                submit_rect = Some(sub_r);
            }
            ActiveModal::None => {}
        }

        self.modal_layout = ModalLayout {
            card_rect: card,
            close_rect,
            primary_input_rect,
            submit_rect,
            list_viewport_rect,
            search_result_rows,
            user_rows,
        };
        &self.modal_layout
    }

    /// Handles events when a modal is open. Returns `true` if the event was consumed.
    pub fn handle_modal_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) -> (bool, Vec<UiAction>) {
        if self.confirm_modal.is_open() {
            return self
                .confirm_modal
                .handle_event(event, snapshot, ts, viewport);
        }
        if !self.has_open_modal() {
            return (false, Vec::new());
        }
        let s = safe_scale(viewport.scale);
        if self.modal_layout.card_rect.w <= 0.0 {
            self.compute_modal_layout(snapshot, viewport);
        }
        let mut actions = Vec::new();

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.close_modal();
                (true, actions)
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if let Some(vp) = self.modal_layout.list_viewport_rect {
                    let dragged = if self.modal == ActiveModal::Search {
                        self.search_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s)
                    } else {
                        self.modal_list_scroll
                            .handle_mouse_move(*x_dp, *y_dp, vp, s)
                    };
                    if dragged {
                        self.hovered_search_row = None;
                        self.hovered_user_row = None;
                        self.compute_modal_layout(snapshot, viewport);
                        return (true, actions);
                    }
                }
                self.hovered_modal_close =
                    rect_contains(self.modal_layout.close_rect, *x_dp, *y_dp);
                self.hovered_modal_submit = self
                    .modal_layout
                    .submit_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp));
                self.hovered_search_row = self
                    .modal_layout
                    .search_result_rows
                    .iter()
                    .position(|(_, _, r)| rect_contains(*r, *x_dp, *y_dp));
                self.hovered_user_row = self
                    .modal_layout
                    .user_rows
                    .iter()
                    .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                    .map(|(uid, _)| *uid);
                self.route_modal_input(event, ts, s, &mut actions, snapshot);
                (true, actions)
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                if let Some(vp) = self.modal_layout.list_viewport_rect
                    && rect_contains(vp, *x_dp, *y_dp)
                {
                    if self.modal == ActiveModal::Search {
                        self.search_scroll.scroll_by(*delta_y_dp, s);
                    } else {
                        self.modal_list_scroll.scroll_by(*delta_y_dp, s);
                    }
                    self.compute_modal_layout(snapshot, viewport);
                }
                (true, actions)
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if rect_contains(self.modal_layout.close_rect, *x_dp, *y_dp)
                    || !rect_contains(self.modal_layout.card_rect, *x_dp, *y_dp)
                {
                    self.close_modal();
                    return (true, actions);
                }
                if let Some(sub_r) = self.modal_layout.submit_rect
                    && rect_contains(sub_r, *x_dp, *y_dp)
                {
                    self.submit_modal(snapshot, &mut actions);
                    return (true, actions);
                }
                if let Some(vp) = self.modal_layout.list_viewport_rect {
                    let consumed = if self.modal == ActiveModal::Search {
                        self.search_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s)
                    } else {
                        self.modal_list_scroll
                            .handle_mouse_down(*x_dp, *y_dp, vp, s)
                    };
                    if consumed {
                        self.compute_modal_layout(snapshot, viewport);
                        return (true, actions);
                    }
                }
                if self.modal == ActiveModal::Search {
                    for (chat_id, seq, r) in &self.modal_layout.search_result_rows {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            let target = (*chat_id, *seq);
                            actions.push(UiAction::Core(CoreCommand::JumpAroundSeq {
                                chat_id: target.0,
                                seq: target.1,
                            }));
                            self.pending_jumped_seq = Some(target);
                            self.close_modal();
                            return (true, actions);
                        }
                    }
                } else {
                    for (uid, r) in &self.modal_layout.user_rows {
                        if rect_contains(*r, *x_dp, *y_dp) {
                            match self.modal {
                                ActiveModal::CreateDm => {
                                    actions.push(UiAction::Core(CoreCommand::CreateDm {
                                        peer_user_id: *uid,
                                    }));
                                    self.close_modal();
                                }
                                ActiveModal::AddMember { chat_id } => {
                                    if can_manage_group_by_id(snapshot, chat_id) {
                                        actions.push(UiAction::Core(CoreCommand::AddMember {
                                            chat_id,
                                            user_id: *uid,
                                        }));
                                    }
                                    self.close_modal();
                                }
                                ActiveModal::CreateGroup
                                    if !self.selected_member_ids.remove(uid) =>
                                {
                                    self.selected_member_ids.insert(*uid);
                                }
                                _ => {}
                            }
                            return (true, actions);
                        }
                    }
                }
                self.route_modal_input(event, ts, s, &mut actions, snapshot);
                (true, actions)
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                ..
            }
            | UiInputEvent::FocusChanged(false) => {
                self.search_scroll.handle_mouse_up();
                self.modal_list_scroll.handle_mouse_up();
                self.route_modal_input(event, ts, s, &mut actions, snapshot);
                (true, actions)
            }
            _ => {
                self.route_modal_input(event, ts, s, &mut actions, snapshot);
                (true, actions)
            }
        }
    }

    fn on_search_input_changed(&mut self, scale: f32) {
        self.search_scroll.set_offset_dp(0.0, scale);
        self.hovered_search_row = None;
        if self.search_input.value().trim().is_empty() {
            self.search_debounce_secs = None;
            self.server_search_pending_secs = None;
            self.last_submitted_query = None;
        } else {
            self.search_debounce_secs = Some(SEARCH_DEBOUNCE_SECS);
        }
    }

    fn route_modal_input(
        &mut self,
        event: &UiInputEvent,
        ts: &mut TextSystem,
        s: f32,
        actions: &mut Vec<UiAction>,
        snapshot: &AppStateSnapshot,
    ) {
        let Some(rect) = self.modal_layout.primary_input_rect else {
            return;
        };
        let prev_search_value = if self.modal == ActiveModal::Search {
            Some(self.search_input.value().to_string())
        } else {
            None
        };
        let outcome = match self.modal {
            ActiveModal::Search => self.search_input.handle_event(event, rect, ts, s),
            ActiveModal::CreateGroup | ActiveModal::RenameGroup { .. } => {
                self.title_input.handle_event(event, rect, ts, s)
            }
            ActiveModal::CreateDm | ActiveModal::AddMember { .. } => {
                self.user_filter_input.handle_event(event, rect, ts, s)
            }
            ActiveModal::None => TextInputOutcome::Ignored,
        };
        if let Some(prev) = prev_search_value
            && self.search_input.value() != prev
        {
            self.on_search_input_changed(s);
        }
        match outcome {
            TextInputOutcome::Submitted => self.submit_modal(snapshot, actions),
            TextInputOutcome::CopyToClipboard(t) => actions.push(UiAction::CopyToClipboard(t)),
            TextInputOutcome::RequestPaste => actions.push(UiAction::RequestPaste {
                allow_attachments: false,
            }),
            _ => {}
        }
    }

    fn submit_modal(&mut self, snapshot: &AppStateSnapshot, actions: &mut Vec<UiAction>) {
        match self.modal {
            ActiveModal::Search => {
                self.search_debounce_secs = None;
                let q = self.search_input.value().trim();
                if let Some(chat_id) = snapshot.selected_chat_id
                    && !q.is_empty()
                {
                    self.last_submitted_query = Some(q.to_string());
                    self.last_submitted_chat_id = Some(chat_id);
                    self.last_server_results_sig = search_results_sig(&snapshot.search_results);
                    self.server_search_pending_secs = Some(SERVER_SEARCH_PENDING_SECS);
                    actions.push(UiAction::Core(CoreCommand::SearchMessages {
                        chat_id,
                        query: q.to_string(),
                    }));
                }
            }
            ActiveModal::CreateGroup => {
                let title = self.title_input.value().trim();
                if !title.is_empty() {
                    let mut ids: Vec<Uuid> = self.selected_member_ids.iter().copied().collect();
                    ids.sort();
                    actions.push(UiAction::Core(CoreCommand::CreateGroup {
                        title: title.to_string(),
                        member_ids: ids,
                    }));
                    self.close_modal();
                }
            }
            ActiveModal::RenameGroup { chat_id } => {
                if !can_manage_group_by_id(snapshot, chat_id) {
                    self.close_modal();
                    return;
                }
                let title = self.title_input.value().trim();
                if !title.is_empty() {
                    actions.push(UiAction::Core(CoreCommand::RenameGroup {
                        chat_id,
                        title: title.to_string(),
                    }));
                    self.close_modal();
                }
            }
            ActiveModal::AddMember { chat_id } => {
                if !can_manage_group_by_id(snapshot, chat_id) {
                    self.close_modal();
                }
            }
            ActiveModal::CreateDm | ActiveModal::None => {}
        }
    }

    /// Renders the collapsible right members panel.
    pub fn render_panel(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        panel_rect: Rect,
        scale: f32,
    ) {
        if !self.panel_open || panel_rect.w <= 0.0 {
            self.panel_layout = MembersPanelLayout::default();
            self.hovered_panel_btn = None;
            return;
        }
        let s = safe_scale(scale);
        self.compute_panel_layout(snapshot, panel_rect, s);
        let layout = self.panel_layout.clone();
        let panel = layout.panel_rect;

        ctx.list.rect(panel, Color::hex(0x232530));
        ctx.list.rect(
            snap_rect(Rect::new(panel.x, panel.y, 1.0, panel.h), s),
            palette::BORDER,
        );
        ctx.list.rect(
            snap_rect(
                Rect::new(panel.x, panel.y + PANEL_HEADER_H - 1.0, panel.w, 1.0),
                s,
            ),
            palette::BORDER,
        );

        let members = active_members(snapshot);
        let mut header_p = Paragraph::new(Wrap::Words);
        header_p.push(
            &format!("Участники · {}", members.len()),
            TextStyle::sans_bold(13.5, palette::TEXT),
        );
        header_p.layout(ctx.ts, (panel.w - 84.0).max(60.0), s);
        let hy = round_px(
            panel.y + (PANEL_HEADER_H - header_p.height_px() as f32 / s) * 0.5,
            s,
        ) / s;
        ctx.ts
            .draw_paragraph(ctx.list, &header_p, snap_dp(panel.x + 14.0, s), hy);

        if let Some(ren_r) = layout.rename_group_rect {
            let hovered = self.hovered_panel_btn == Some(PanelButton::RenameGroup);
            draw_icon_pill(
                ctx.list,
                ctx.ts,
                ctx.icons,
                ren_r,
                Icon::Edit,
                IconPillStyle {
                    hovered,
                    pressed: false,
                    color: if hovered {
                        palette::TEXT
                    } else {
                        palette::TEXT_SECONDARY
                    },
                },
            );
        }
        if let Some(add_r) = layout.add_member_rect {
            let hovered = self.hovered_panel_btn == Some(PanelButton::AddMember);
            draw_icon_pill(
                ctx.list,
                ctx.ts,
                ctx.icons,
                add_r,
                Icon::Plus,
                IconPillStyle {
                    hovered,
                    pressed: false,
                    color: if hovered {
                        palette::TEXT
                    } else {
                        palette::TEXT_SECONDARY
                    },
                },
            );
        }

        let vp = layout.list_viewport_rect;
        if vp.h <= 0.0 {
            return;
        }
        ctx.list.push_clip(vp);
        let (online, offline) = split_online_offline(members, snapshot);
        let selected_chat = selected_chat(snapshot);
        let me_id = snapshot.me.as_ref().map(|u| u.id);
        let mut cy = vp.y + 6.0 - self.members_scroll.offset_dp(s);

        if !online.is_empty() {
            draw_section_header(
                ctx.list,
                ctx.ts,
                &format!("ОНЛАЙН — {}", online.len()),
                panel.x + 14.0,
                cy,
                panel.w - 28.0,
                s,
            );
            cy += SECTION_HEADER_H;
            for member in &online {
                let row = snap_rect(
                    Rect::new(
                        panel.x + 8.0,
                        cy,
                        (panel.w - 16.0).max(40.0),
                        MEMBER_ROW_H - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= vp.y && row.y <= vp.bottom() {
                    let hovered_action = match self.hovered_panel_btn {
                        Some(PanelButton::MemberAction(act)) => Some(act),
                        _ => None,
                    };
                    render_member_row(
                        ctx,
                        snapshot,
                        MemberRowCtx {
                            member,
                            is_online: true,
                            chat: selected_chat,
                            me_id,
                            row,
                            hovered_action,
                        },
                    );
                }
                cy += MEMBER_ROW_H;
            }
            cy += 6.0;
        }

        if !offline.is_empty() {
            draw_section_header(
                ctx.list,
                ctx.ts,
                &format!("ОФЛАЙН — {}", offline.len()),
                panel.x + 14.0,
                cy,
                panel.w - 28.0,
                s,
            );
            cy += SECTION_HEADER_H;
            for member in &offline {
                let row = snap_rect(
                    Rect::new(
                        panel.x + 8.0,
                        cy,
                        (panel.w - 16.0).max(40.0),
                        MEMBER_ROW_H - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= vp.y && row.y <= vp.bottom() {
                    let hovered_action = match self.hovered_panel_btn {
                        Some(PanelButton::MemberAction(act)) => Some(act),
                        _ => None,
                    };
                    render_member_row(
                        ctx,
                        snapshot,
                        MemberRowCtx {
                            member,
                            is_online: false,
                            chat: selected_chat,
                            me_id,
                            row,
                            hovered_action,
                        },
                    );
                }
                cy += MEMBER_ROW_H;
            }
        }

        self.members_scroll.draw_scrollbar(ctx.list, vp, s);
        ctx.list.pop_clip();
    }

    /// Renders any active modal overlay on top of the main screen.
    pub fn render_modal(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        if self.confirm_modal.is_open() {
            self.confirm_modal
                .render(ctx.list, ctx.ts, ctx.icons, snapshot, viewport);
            return;
        }
        if !self.has_open_modal() {
            return;
        }
        let s = safe_scale(viewport.scale);
        self.compute_modal_layout(snapshot, viewport);
        let layout = self.modal_layout.clone();

        // Dimmed backdrop.
        ctx.list.rect(
            Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp()),
            Color::hex(0x0B0C10).with_alpha(0.62),
        );
        draw_card_with_fill(
            ctx.list,
            layout.card_rect,
            12.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );

        let title = match self.modal {
            ActiveModal::Search => "Поиск по чату",
            ActiveModal::CreateDm => "Новый личный чат",
            ActiveModal::CreateGroup => "Новая группа",
            ActiveModal::RenameGroup { .. } => "Переименовать группу",
            ActiveModal::AddMember { .. } => "Добавить участника",
            ActiveModal::None => "",
        };
        let mut tp = Paragraph::new(Wrap::Words);
        tp.push(title, TextStyle::sans_bold(16.0, palette::TEXT));
        tp.layout(ctx.ts, (layout.card_rect.w - 72.0).max(60.0), s);
        ctx.ts.draw_paragraph(
            ctx.list,
            &tp,
            snap_dp(layout.card_rect.x + 16.0, s),
            snap_dp(layout.card_rect.y + 16.0, s),
        );

        draw_icon_pill(
            ctx.list,
            ctx.ts,
            ctx.icons,
            layout.close_rect,
            Icon::Close,
            IconPillStyle {
                hovered: self.hovered_modal_close,
                pressed: false,
                color: if self.hovered_modal_close {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );

        match &self.modal {
            ActiveModal::Search => {
                if let Some(in_r) = layout.primary_input_rect {
                    self.search_input.render(ctx.list, ctx.ts, in_r, s);
                }
                if let Some(sub_r) = layout.submit_rect {
                    draw_button(
                        ctx.list,
                        ctx.ts,
                        ctx.icons,
                        sub_r,
                        Button {
                            label: "Найти",
                            icon: Some(Icon::Search),
                            style: ButtonStyle::Primary,
                            state: ButtonState {
                                hovered: self.hovered_modal_submit,
                                ..ButtonState::default()
                            },
                        },
                        s,
                    );
                }
                if let Some(vp) = layout.list_viewport_rect {
                    self.render_search_results(ctx.list, ctx.ts, snapshot, vp, s);
                }
            }
            ActiveModal::CreateDm | ActiveModal::AddMember { .. } => {
                if let Some(in_r) = layout.primary_input_rect {
                    self.user_filter_input.render(ctx.list, ctx.ts, in_r, s);
                }
                if let Some(vp) = layout.list_viewport_rect {
                    self.render_user_picker(ctx, snapshot, vp, false);
                }
            }
            ActiveModal::CreateGroup => {
                if let Some(in_r) = layout.primary_input_rect {
                    self.title_input.render(ctx.list, ctx.ts, in_r, s);
                }
                if let Some(vp) = layout.list_viewport_rect {
                    self.render_user_picker(ctx, snapshot, vp, true);
                }
                if let Some(sub_r) = layout.submit_rect {
                    let disabled = self.title_input.value().trim().is_empty();
                    draw_button(
                        ctx.list,
                        ctx.ts,
                        ctx.icons,
                        sub_r,
                        Button {
                            label: "Создать",
                            icon: Some(Icon::Check),
                            style: ButtonStyle::Primary,
                            state: ButtonState {
                                hovered: !disabled && self.hovered_modal_submit,
                                disabled,
                                ..ButtonState::default()
                            },
                        },
                        s,
                    );
                }
            }
            ActiveModal::RenameGroup { .. } => {
                if let Some(in_r) = layout.primary_input_rect {
                    self.title_input.render(ctx.list, ctx.ts, in_r, s);
                }
                if let Some(sub_r) = layout.submit_rect {
                    let disabled = self.title_input.value().trim().is_empty();
                    draw_button(
                        ctx.list,
                        ctx.ts,
                        ctx.icons,
                        sub_r,
                        Button {
                            label: "Сохранить",
                            icon: Some(Icon::Check),
                            style: ButtonStyle::Primary,
                            state: ButtonState {
                                hovered: !disabled && self.hovered_modal_submit,
                                disabled,
                                ..ButtonState::default()
                            },
                        },
                        s,
                    );
                }
            }
            ActiveModal::None => {}
        }
    }

    fn render_search_results(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        vp: Rect,
        s: f32,
    ) {
        list.push_clip(vp);
        let results = self.effective_search_results(snapshot, self.search_input.value());
        if results.is_empty() {
            let msg = self
                .search_empty_state_text(snapshot)
                .unwrap_or("Совпадений не найдено");
            let mut ep = Paragraph::new(Wrap::Words);
            ep.push(msg, TextStyle::sans(13.0, palette::TEXT_MUTED));
            ep.layout(ts, (vp.w - 16.0).max(40.0), s);
            ts.draw_paragraph(list, &ep, snap_dp(vp.x + 8.0, s), snap_dp(vp.y + 12.0, s));
            list.pop_clip();
            return;
        }

        let today_utc = Utc::now().date_naive();
        let row_h = 62.0;
        let mut cy = vp.y - self.search_scroll.offset_dp(s);
        for (idx, msg) in results.iter().enumerate() {
            let row = snap_rect(Rect::new(vp.x, cy, vp.w, row_h - 6.0), s);
            if row.bottom() >= vp.y && row.y <= vp.bottom() {
                let fill = if self.hovered_search_row == Some(idx) {
                    Color::hex(0x3B3E4D)
                } else {
                    palette::CODE_BG
                };
                draw_card_with_fill(list, row, 8.0, fill, palette::BORDER, s);

                let sender = resolve_sender_name(snapshot, msg.chat_id, msg.sender_id);
                let meta = format!(
                    "{} · {}",
                    sender,
                    format_search_timestamp(msg.created_at, today_utc)
                );
                let mut mp = Paragraph::new(Wrap::Words);
                mp.push(
                    &meta,
                    TextStyle::sans_bold(12.0, palette::TEXT_SECONDARY).ellipsis(),
                );
                mp.layout(ts, (row.w - 20.0).max(40.0), s);
                ts.draw_paragraph(list, &mp, snap_dp(row.x + 10.0, s), snap_dp(row.y + 8.0, s));

                let mut bp = Paragraph::new(Wrap::Words);
                bp.push(&msg.body, TextStyle::sans(13.0, palette::TEXT).ellipsis());
                bp.layout(ts, (row.w - 20.0).max(40.0), s);
                ts.draw_paragraph(
                    list,
                    &bp,
                    snap_dp(row.x + 10.0, s),
                    snap_dp(row.y + 28.0, s),
                );
            }
            cy += row_h;
        }
        self.search_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }

    fn render_user_picker(
        &self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        vp: Rect,
        multi_select: bool,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(list.scale());
        list.push_clip(vp);
        let users = self.modal_candidate_users(snapshot);
        if users.is_empty() {
            let mut ep = Paragraph::new(Wrap::Words);
            ep.push(
                "Нет доступных пользователей",
                TextStyle::sans(13.0, palette::TEXT_MUTED),
            );
            ep.layout(ts, (vp.w - 16.0).max(40.0), s);
            ts.draw_paragraph(list, &ep, snap_dp(vp.x + 8.0, s), snap_dp(vp.y + 12.0, s));
            list.pop_clip();
            return;
        }

        let row_h = if multi_select { 44.0 } else { 46.0 };
        let mut cy = vp.y - self.modal_list_scroll.offset_dp(s);
        for user in users {
            let row = snap_rect(Rect::new(vp.x, cy, vp.w, row_h - 4.0), s);
            if row.bottom() >= vp.y && row.y <= vp.bottom() {
                let selected = multi_select && self.selected_member_ids.contains(&user.id);
                let hovered = self.hovered_user_row == Some(user.id);
                let fill = if selected {
                    palette::ACCENT.with_alpha(0.24)
                } else if hovered {
                    Color::hex(0x3B3E4D)
                } else {
                    palette::CODE_BG
                };
                draw_card_with_fill(list, row, 8.0, fill, palette::BORDER, s);

                let av = snap_rect(
                    Rect::new(row.x + 8.0, row.y + (row.h - 28.0) * 0.5, 28.0, 28.0),
                    s,
                );
                draw_user_avatar(
                    list,
                    ts,
                    ctx.avatars,
                    snapshot,
                    UserAvatarSpec {
                        rect: av,
                        display_name: &user.display_name,
                        user_id: user.id,
                        avatar_hash: user.avatar_hash.as_deref(),
                        is_group: false,
                        scale: s,
                    },
                );

                let mut np = Paragraph::new(Wrap::Words);
                np.push(
                    &user.display_name,
                    TextStyle::sans_bold(13.0, palette::TEXT).ellipsis(),
                );
                np.layout(ts, (row.w - 80.0).max(40.0), s);
                ts.draw_paragraph(
                    list,
                    &np,
                    snap_dp(av.right() + 10.0, s),
                    snap_dp(row.y + (row.h - np.height_px() as f32 / s) * 0.5, s),
                );

                if selected {
                    let ic_r = snap_rect(
                        Rect::new(row.right() - 28.0, row.y + (row.h - 16.0) * 0.5, 16.0, 16.0),
                        s,
                    );
                    ts.draw_icon(list, icons, Icon::Check, ic_r, palette::SUCCESS);
                }
            }
            cy += row_h;
        }
        self.modal_list_scroll.draw_scrollbar(list, vp, s);
        list.pop_clip();
    }

    fn modal_candidate_users<'a>(
        &self,
        snapshot: &'a AppStateSnapshot,
    ) -> Vec<&'a rudis_proto::UserSummaryDto> {
        let me_id = snapshot.me.as_ref().map(|u| u.id);
        let q = self.user_filter_input.value().trim().to_lowercase();
        let existing_in_chat: HashSet<Uuid> = match self.modal {
            ActiveModal::AddMember { chat_id } => snapshot
                .chat_members
                .get(&chat_id)
                .map(|m| m.iter().map(|x| x.user_id).collect())
                .unwrap_or_default(),
            _ => HashSet::new(),
        };
        snapshot
            .directory_users
            .iter()
            .filter(|u| {
                if me_id == Some(u.id) || existing_in_chat.contains(&u.id) {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                u.display_name.to_lowercase().contains(&q)
                    || u.username
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&q))
            })
            .collect()
    }
}

struct MemberRowCtx<'a> {
    member: &'a ChatMemberDto,
    is_online: bool,
    chat: Option<&'a ChatSummaryView>,
    me_id: Option<Uuid>,
    row: Rect,
    hovered_action: Option<MemberRowAction>,
}

fn render_member_row(
    render_ctx: &mut RenderCtx<'_>,
    snapshot: &AppStateSnapshot,
    ctx: MemberRowCtx<'_>,
) {
    let list = &mut *render_ctx.list;
    let ts = &mut *render_ctx.ts;
    let icons = &mut *render_ctx.icons;
    let MemberRowCtx {
        member,
        is_online,
        chat,
        me_id,
        row,
        hovered_action,
    } = ctx;
    let s = safe_scale(list.scale());
    let av = snap_rect(
        Rect::new(row.x + 6.0, row.y + (row.h - 28.0) * 0.5, 28.0, 28.0),
        s,
    );
    let av_hash = member
        .avatar_hash
        .as_deref()
        .or_else(|| resolve_user_avatar_hash(snapshot, chat.map(|c| c.id), member.user_id));
    draw_user_avatar(
        list,
        ts,
        render_ctx.avatars,
        snapshot,
        UserAvatarSpec {
            rect: av,
            display_name: &member.display_name,
            user_id: member.user_id,
            avatar_hash: av_hash,
            is_group: false,
            scale: s,
        },
    );

    if is_online {
        let dot = snap_rect(Rect::new(av.right() - 8.0, av.bottom() - 8.0, 8.0, 8.0), s);
        list.rounded_rect(dot, [4.0; 4], palette::SUCCESS);
        list.rounded_rect_border(dot, [4.0; 4], 1.5, Color::hex(0x232530));
    }

    let can_leave = chat
        .zip(me_id)
        .is_some_and(|(c, me)| can_leave_group(c, me, member.user_id));
    let can_kick = chat
        .zip(me_id)
        .is_some_and(|(c, me)| can_kick_member(c, me, member.user_id));
    let action_reserve = if can_leave || can_kick { 30.0 } else { 6.0 };

    let tx = snap_dp(av.right() + 9.0, s);
    let tw = (row.right() - action_reserve - tx).max(30.0);
    let name_color = if is_online {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
    let mut np = Paragraph::new(Wrap::Words);
    np.push(
        &member.display_name,
        TextStyle::sans_bold(12.5, name_color).ellipsis(),
    );
    np.layout(ts, tw, s);
    ts.draw_paragraph(list, &np, tx, snap_dp(row.y + 6.0, s));

    let role_str = match (member.role, member.kind) {
        (ChatMemberRole::Owner, _) => "Владелец",
        (_, UserKind::Guest) => "Гость",
        _ => "Участник",
    };
    let mut rp = Paragraph::new(Wrap::Words);
    rp.push(
        role_str,
        TextStyle::sans(11.0, palette::TEXT_MUTED).ellipsis(),
    );
    rp.layout(ts, tw, s);
    ts.draw_paragraph(list, &rp, tx, snap_dp(row.y + 22.0, s));

    if can_leave || can_kick {
        let act_r = snap_rect(
            Rect::new(row.right() - 28.0, row.y + (row.h - 24.0) * 0.5, 24.0, 24.0),
            s,
        );
        let expected_act = if can_leave {
            MemberRowAction::Leave(member.user_id)
        } else {
            MemberRowAction::Kick(member.user_id)
        };
        let hovered = hovered_action == Some(expected_act);
        draw_icon_pill(
            list,
            ts,
            icons,
            act_r,
            if can_kick { Icon::Trash } else { Icon::Close },
            IconPillStyle {
                hovered,
                pressed: false,
                color: if can_kick {
                    palette::ERROR
                } else if hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_MUTED
                },
            },
        );
    }
}

fn selected_chat(snapshot: &AppStateSnapshot) -> Option<&ChatSummaryView> {
    let id = snapshot.selected_chat_id?;
    snapshot.chats.iter().find(|c| c.id == id)
}

fn can_manage_group_by_id(snapshot: &AppStateSnapshot, chat_id: Uuid) -> bool {
    snapshot
        .chats
        .iter()
        .find(|c| c.id == chat_id)
        .is_some_and(can_manage_group)
}

fn active_members(snapshot: &AppStateSnapshot) -> &[ChatMemberDto] {
    snapshot
        .selected_chat_id
        .and_then(|id| snapshot.chat_members.get(&id))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn split_online_offline<'a>(
    members: &'a [ChatMemberDto],
    snapshot: &AppStateSnapshot,
) -> (Vec<&'a ChatMemberDto>, Vec<&'a ChatMemberDto>) {
    let mut online = Vec::new();
    let mut offline = Vec::new();
    for m in members {
        if m.online || snapshot.online_user_ids.contains(&m.user_id) {
            online.push(m);
        } else {
            offline.push(m);
        }
    }
    (online, offline)
}

fn query_tokens(trimmed: &str) -> Vec<String> {
    trimmed.split_whitespace().map(str::to_lowercase).collect()
}

fn message_matches_tokens(msg: &MessageDto, tokens: &[String]) -> bool {
    let body_lower = msg.body.to_lowercase();
    tokens.iter().all(|tok| body_lower.contains(tok.as_str()))
}

/// Instant case-insensitive multi-token search over loaded chat messages.
pub fn local_search_messages<'a>(
    messages: &'a [MessageDto],
    query: &str,
    limit: usize,
) -> Vec<&'a MessageDto> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let tokens = query_tokens(trimmed);
    let mut matches: Vec<&'a MessageDto> = messages
        .iter()
        .filter(|msg| msg.deleted_at.is_none() && message_matches_tokens(msg, &tokens))
        .collect();
    matches.sort_by_key(|b| std::cmp::Reverse(b.seq));
    matches.truncate(limit);
    matches
}

fn search_results_sig(results: &[MessageDto]) -> Vec<Uuid> {
    results.iter().map(|m| m.id).collect()
}

pub(crate) fn format_search_timestamp(created_at: DateTime<Utc>, today_utc: NaiveDate) -> String {
    let date = created_at.date_naive();
    if date == today_utc {
        created_at.format("%H:%M").to_string()
    } else if date.year() == today_utc.year() {
        created_at.format("%d.%m %H:%M").to_string()
    } else {
        created_at.format("%d.%m.%Y %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_search_timestamp_formats_today_same_year_and_past_year_without_seq() {
        let today = NaiveDate::from_ymd_opt(2026, 4, 15).unwrap();
        let dt_today = today.and_hms_opt(14, 5, 0).unwrap().and_utc();
        let dt_same_year = NaiveDate::from_ymd_opt(2026, 2, 3)
            .unwrap()
            .and_hms_opt(9, 30, 0)
            .unwrap()
            .and_utc();
        let dt_prev_year = NaiveDate::from_ymd_opt(2025, 12, 31)
            .unwrap()
            .and_hms_opt(23, 59, 0)
            .unwrap()
            .and_utc();

        let s_today = format_search_timestamp(dt_today, today);
        let s_same_year = format_search_timestamp(dt_same_year, today);
        let s_prev_year = format_search_timestamp(dt_prev_year, today);

        assert_eq!(s_today, "14:05");
        assert_eq!(s_same_year, "03.02 09:30");
        assert_eq!(s_prev_year, "31.12.2025 23:59");
        assert!(!s_today.contains('#'));
        assert!(!s_same_year.contains('#'));
        assert!(!s_prev_year.contains('#'));
    }

    fn sample_message(chat_id: Uuid, seq: i64, body: &str, deleted: bool) -> MessageDto {
        MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id: Uuid::new_v4(),
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: body.to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: deleted.then(Utc::now),
        }
    }

    #[test]
    fn typing_immediately_finds_local_cyrillic_multi_token_matches() {
        let chat_id = Uuid::new_v4();
        let m1 = sample_message(chat_id, 1, "Привет, запускаем Релиз завтра", false);
        let m2 = sample_message(chat_id, 2, "Удалённый релиз привет", true);
        let m3 = sample_message(chat_id, 5, "РЕЛИЗ готов, привет команде!", false);
        let m4 = sample_message(chat_id, 3, "Только привет", false);
        let state = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![m1, m2, m3, m4],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_search();
        let vp = Viewport::new(1280, 720, 1.0);
        let mut ts = TextSystem::without_fallback();
        ui.compute_modal_layout(&state, vp);

        let (consumed, actions) = ui.handle_modal_event(
            &UiInputEvent::Text("привет релиз".to_string()),
            &state,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());

        let results = ui.effective_search_results(&state, ui.search_input.value());
        let seqs: Vec<i64> = results.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, vec![5, 1]);
        assert_eq!(ui.search_empty_state_text(&state), None);
    }

    #[test]
    fn empty_state_shows_searching_while_typing_and_pending() {
        let chat_id = Uuid::new_v4();
        let state = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![sample_message(chat_id, 1, "Обычное сообщение", false)],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_search();
        assert_eq!(
            ui.search_empty_state_text(&state),
            Some("Введите запрос для поиска по сообщениям")
        );

        let vp = Viewport::new(1280, 720, 1.0);
        let mut ts = TextSystem::without_fallback();
        ui.compute_modal_layout(&state, vp);
        ui.handle_modal_event(
            &UiInputEvent::Text("несущ".to_string()),
            &state,
            &mut ts,
            vp,
        );

        assert_eq!(ui.search_empty_state_text(&state), Some("Поиск..."));
        assert!(ui.next_search_wake_ms().is_some());

        let action = ui.tick_search_debounce(0.20, &state);
        assert_eq!(
            action,
            Some(UiAction::Core(CoreCommand::SearchMessages {
                chat_id,
                query: "несущ".to_string(),
            }))
        );
        assert_eq!(ui.search_empty_state_text(&state), Some("Поиск..."));
        assert!(ui.next_search_wake_ms().is_some());

        assert_eq!(ui.tick_search_debounce(0.75, &state), None);
        assert_eq!(
            ui.search_empty_state_text(&state),
            Some("Совпадений не найдено")
        );
        assert_eq!(ui.next_search_wake_ms(), None);
    }

    #[test]
    fn stale_server_results_are_not_mixed_into_new_query() {
        let chat_id = Uuid::new_v4();
        let old_server_msg = sample_message(chat_id, 10, "Старый ответ альфа", false);
        let new_server_msg = sample_message(chat_id, 12, "Новый ответ бета", false);
        let local_msg = sample_message(chat_id, 15, "Локальная бета", false);
        let mut state = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            messages: vec![local_msg.clone()],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_search();
        let vp = Viewport::new(1280, 720, 1.0);
        let mut ts = TextSystem::without_fallback();
        ui.compute_modal_layout(&state, vp);

        ui.handle_modal_event(
            &UiInputEvent::Text("альфа".to_string()),
            &state,
            &mut ts,
            vp,
        );
        assert!(ui.tick_search_debounce(0.20, &state).is_some());
        state.search_results = vec![old_server_msg.clone()];
        assert_eq!(ui.tick_search_debounce(0.05, &state), None);
        let alpha_ids: Vec<Uuid> = ui
            .effective_search_results(&state, "альфа")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(alpha_ids, vec![old_server_msg.id]);

        ui.search_input.set_value("");
        ui.handle_modal_event(&UiInputEvent::Text("бета".to_string()), &state, &mut ts, vp);
        let beta_before_submit: Vec<Uuid> = ui
            .effective_search_results(&state, "бета")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(beta_before_submit, vec![local_msg.id]);

        assert_eq!(
            ui.tick_search_debounce(0.20, &state),
            Some(UiAction::Core(CoreCommand::SearchMessages {
                chat_id,
                query: "бета".to_string(),
            }))
        );
        let beta_while_pending: Vec<Uuid> = ui
            .effective_search_results(&state, "бета")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(beta_while_pending, vec![local_msg.id]);

        state.search_results = vec![local_msg.clone(), new_server_msg.clone()];
        assert_eq!(ui.tick_search_debounce(0.05, &state), None);
        assert_eq!(ui.next_search_wake_ms(), None);

        let beta_merged: Vec<Uuid> = ui
            .effective_search_results(&state, "бета")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(beta_merged, vec![local_msg.id, new_server_msg.id]);
    }

    #[test]
    fn server_results_filtered_by_chat_and_current_query_even_after_pending_timeout() {
        let chat_id = Uuid::new_v4();
        let other_chat_id = Uuid::new_v4();
        let stale_alpha = sample_message(chat_id, 10, "Старый ответ альфа", false);
        let other_chat_beta = sample_message(other_chat_id, 11, "Чужой чат бета", false);
        let deleted_beta = sample_message(chat_id, 12, "Удалённая бета", true);
        let valid_beta = sample_message(chat_id, 13, "Актуальная БЕТА", false);
        let mut state = AppStateSnapshot {
            selected_chat_id: Some(chat_id),
            search_results: vec![
                stale_alpha.clone(),
                other_chat_beta.clone(),
                deleted_beta.clone(),
                valid_beta.clone(),
            ],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_search();
        let vp = Viewport::new(1280, 720, 1.0);
        let mut ts = TextSystem::without_fallback();
        ui.compute_modal_layout(&state, vp);

        ui.handle_modal_event(&UiInputEvent::Text("бета".to_string()), &state, &mut ts, vp);
        assert!(ui.tick_search_debounce(0.20, &state).is_some());
        // Expire pending timer so server_search_pending_secs becomes None.
        assert_eq!(ui.tick_search_debounce(0.75, &state), None);
        assert!(ui.server_search_pending_secs.is_none());

        let ids: Vec<Uuid> = ui
            .effective_search_results(&state, "бета")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![valid_beta.id]);

        // Even if server_results only contains stale/foreign entries, none leak into "бета".
        state.search_results = vec![stale_alpha, other_chat_beta];
        assert!(ui.effective_search_results(&state, "бета").is_empty());
    }

    #[test]
    fn open_create_group_clears_stale_user_filter() {
        let alice = rudis_proto::UserSummaryDto {
            id: Uuid::new_v4(),
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: None,
            avatar_hash: None,
        };
        let bob = rudis_proto::UserSummaryDto {
            id: Uuid::new_v4(),
            username: Some("bob".to_string()),
            display_name: "Bob".to_string(),
            kind: UserKind::Registered,
            online: false,
            last_seen_at: None,
            avatar_hash: None,
        };
        let state = AppStateSnapshot {
            directory_users: vec![alice.clone(), bob.clone()],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_create_dm();
        ui.user_filter_input.set_value("alice");
        assert_eq!(ui.modal_candidate_users(&state).len(), 1);
        assert_eq!(ui.modal_candidate_users(&state)[0].id, alice.id);

        ui.close_modal();
        ui.open_create_group();

        assert!(ui.user_filter_input.value().is_empty());
        assert!(!ui.user_filter_input.is_focused());
        assert!(ui.title_input.is_focused());
        let candidate_ids: Vec<Uuid> = ui
            .modal_candidate_users(&state)
            .into_iter()
            .map(|u| u.id)
            .collect();
        assert_eq!(candidate_ids, vec![alice.id, bob.id]);
    }

    #[test]
    fn on_chat_changed_closes_chat_scoped_modals_and_confirm_modal_but_keeps_global_modals() {
        let chat_id = Uuid::new_v4();
        let me_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let group_chat = ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Команда".to_string(),
            raw_title: Some("Команда".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 3,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        };
        let state = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("owner".to_string()),
                display_name: "Владелец".to_string(),
                kind: UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            chats: vec![group_chat.clone()],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_rename_group(chat_id, "Команда");
        ui.confirm_modal
            .open_for_action(&state, &group_chat, MemberRowAction::Kick(target_id));
        assert!(ui.confirm_modal.is_open());

        ui.on_chat_changed();
        assert_eq!(ui.modal, ActiveModal::None);
        assert!(!ui.confirm_modal.is_open());
        assert!(ui.pending_member_removal().is_none());

        ui.open_add_member(chat_id);
        ui.on_chat_changed();
        assert_eq!(ui.modal, ActiveModal::None);

        ui.open_create_dm();
        ui.confirm_modal
            .open_for_action(&state, &group_chat, MemberRowAction::Kick(target_id));
        ui.on_chat_changed();
        assert_eq!(ui.modal, ActiveModal::CreateDm);
        assert!(!ui.confirm_modal.is_open());

        ui.open_create_group();
        ui.on_chat_changed();
        assert_eq!(ui.modal, ActiveModal::CreateGroup);

        ui.open_search();
        ui.on_chat_changed();
        assert_eq!(ui.modal, ActiveModal::Search);
    }

    #[test]
    fn reset_session_clears_modals_inputs_selections_scrolls_and_jump_state() {
        let chat_id = Uuid::new_v4();
        let me_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let group_chat = ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Группа".to_string(),
            raw_title: Some("Группа".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        };
        let state = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("owner".to_string()),
                display_name: "Владелец".to_string(),
                kind: UserKind::Registered,
                is_admin: false,
                disabled_at: None,
                created_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            }),
            selected_chat_id: Some(chat_id),
            chats: vec![group_chat.clone()],
            ..AppStateSnapshot::default()
        };

        let mut ui = MembersSearchState::new();
        ui.open_create_group();
        ui.search_input.set_value("секрет");
        ui.title_input.set_value("Новая группа");
        ui.user_filter_input.set_value("алиса");
        ui.selected_member_ids.insert(target_id);
        ui.pending_jumped_seq = Some((chat_id, 42));
        ui.search_scroll.set_bounds(100.0, 500.0, 1.0);
        ui.search_scroll.set_offset_dp(120.0, 1.0);
        ui.members_scroll.set_bounds(100.0, 500.0, 1.0);
        ui.members_scroll.set_offset_dp(80.0, 1.0);
        ui.modal_list_scroll.set_bounds(100.0, 500.0, 1.0);
        ui.modal_list_scroll.set_offset_dp(60.0, 1.0);
        ui.confirm_modal
            .open_for_action(&state, &group_chat, MemberRowAction::Kick(target_id));

        ui.reset_session();

        assert_eq!(ui.modal, ActiveModal::None);
        assert!(!ui.has_open_modal());
        assert!(ui.pending_member_removal().is_none());
        assert!(ui.search_input.value().is_empty());
        assert!(!ui.search_input.is_focused());
        assert!(ui.title_input.value().is_empty());
        assert!(!ui.title_input.is_focused());
        assert!(ui.user_filter_input.value().is_empty());
        assert!(!ui.user_filter_input.is_focused());
        assert!(ui.selected_member_ids.is_empty());
        assert_eq!(ui.take_jumped_seq(), None);
        assert_eq!(ui.search_scroll.offset_dp(1.0), 0.0);
        assert_eq!(ui.members_scroll.offset_dp(1.0), 0.0);
        assert_eq!(ui.modal_list_scroll.offset_dp(1.0), 0.0);
    }
}
