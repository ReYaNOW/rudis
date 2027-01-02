//! Confirmation modal for kicking a group member or leaving a group.

use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{ChatKind, ChatMemberRole};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, apply_pointer_cursor, draw_button, draw_card_with_fill,
    measure_button_width, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

use super::MemberRowAction;

/// RBAC §4.3: kicking another user is allowed only in a group when the current
/// user is the group owner and `target_id != me_id`.
pub fn can_kick_member(chat: &ChatSummaryView, me_id: Uuid, target_id: Uuid) -> bool {
    chat.kind == ChatKind::Group
        && chat.my_role == Some(ChatMemberRole::Owner)
        && target_id != me_id
}

/// RBAC §4.3: leaving a group is allowed for the current user (`target_id == me_id`).
pub fn can_leave_group(chat: &ChatSummaryView, me_id: Uuid, target_id: Uuid) -> bool {
    chat.kind == ChatKind::Group && chat.my_role.is_some() && target_id == me_id
}

pub(crate) fn resolve_sender_name(
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    sender_id: Uuid,
) -> String {
    if let Some(me) = &snapshot.me
        && me.id == sender_id
    {
        return me.display_name.clone();
    }
    if let Some(members) = snapshot.chat_members.get(&chat_id)
        && let Some(m) = members.iter().find(|m| m.user_id == sender_id)
    {
        return m.display_name.clone();
    }
    if let Some(u) = snapshot.directory_users.iter().find(|u| u.id == sender_id) {
        return u.display_name.clone();
    }
    "Пользователь".to_string()
}

/// Pending destructive member action awaiting explicit user confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMemberRemoval {
    pub chat_id: Uuid,
    pub user_id: Uuid,
    pub display_name: String,
    pub is_self_leave: bool,
}

/// Recorded hit-boxes for the member removal confirmation modal.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfirmModalLayout {
    pub card_rect: Rect,
    pub close_rect: Rect,
    pub cancel_rect: Rect,
    pub confirm_rect: Rect,
}

struct PreparedConfirm {
    title_para: Paragraph,
    body_para: Paragraph,
    body_y: f32,
    confirm_label: &'static str,
}

/// State for the member kick / self-leave confirmation overlay.
#[derive(Clone, Debug, Default)]
pub(crate) struct ConfirmModalState {
    pending: Option<PendingMemberRemoval>,
    hovered_close: bool,
    hovered_cancel: bool,
    hovered_confirm: bool,
    pointer_down: bool,
    layout: ConfirmModalLayout,
}

impl ConfirmModalState {
    pub(crate) fn is_open(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn pending(&self) -> Option<&PendingMemberRemoval> {
        self.pending.as_ref()
    }

    pub(crate) fn layout(&self) -> &ConfirmModalLayout {
        &self.layout
    }

    pub(crate) fn close(&mut self) {
        self.pending = None;
        self.reset_interaction();
    }

    pub(crate) fn open_for_action(
        &mut self,
        snapshot: &AppStateSnapshot,
        chat: &ChatSummaryView,
        action: MemberRowAction,
    ) {
        let Some(me_id) = snapshot.me.as_ref().map(|u| u.id) else {
            return;
        };
        let (user_id, is_self_leave) = match action {
            MemberRowAction::Kick(uid) if can_kick_member(chat, me_id, uid) => (uid, false),
            MemberRowAction::Leave(uid) if can_leave_group(chat, me_id, uid) => (uid, true),
            _ => return,
        };
        let display_name = resolve_sender_name(snapshot, chat.id, user_id);
        self.pending = Some(PendingMemberRemoval {
            chat_id: chat.id,
            user_id,
            display_name,
            is_self_leave,
        });
        self.reset_interaction();
    }

    pub(crate) fn desired_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        let mut cursor = UiCursor::Default;
        if !self.is_open() {
            return cursor;
        }
        apply_pointer_cursor(self.layout.close_rect, pointer, false, &mut cursor);
        apply_pointer_cursor(self.layout.cancel_rect, pointer, false, &mut cursor);
        apply_pointer_cursor(self.layout.confirm_rect, pointer, false, &mut cursor);
        cursor
    }

    pub(crate) fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) -> (bool, Vec<UiAction>) {
        if !self.is_open() {
            return (false, Vec::new());
        }
        if self.layout.card_rect.w <= 0.0 {
            let _ = self.prepare_layout(ts, snapshot, viewport);
        }
        let mut actions = Vec::new();

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.close();
            }
            UiInputEvent::KeyDown {
                key: KeyCode::Enter,
                ..
            } => {
                self.confirm(snapshot, &mut actions);
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                self.update_hover(*x_dp, *y_dp);
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state,
                x_dp,
                y_dp,
                ..
            } => {
                self.update_hover(*x_dp, *y_dp);
                self.pointer_down = *state == ElementState::Pressed;
                if *state == ElementState::Pressed {
                    if rect_contains(self.layout.close_rect, *x_dp, *y_dp)
                        || rect_contains(self.layout.cancel_rect, *x_dp, *y_dp)
                        || !rect_contains(self.layout.card_rect, *x_dp, *y_dp)
                    {
                        self.close();
                    } else if rect_contains(self.layout.confirm_rect, *x_dp, *y_dp) {
                        self.confirm(snapshot, &mut actions);
                    }
                }
            }
            UiInputEvent::FocusChanged(false) => {
                self.pointer_down = false;
            }
            _ => {}
        }

        (true, actions)
    }

    pub(crate) fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        let Some(data) = self.prepare_layout(ts, snapshot, viewport) else {
            return;
        };
        let s = safe_scale(viewport.scale);
        let layout = self.layout.clone();

        // Dimmed backdrop.
        list.rect(
            Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp()),
            Color::hex(0x0B0C10).with_alpha(0.6),
        );
        draw_card_with_fill(
            list,
            layout.card_rect,
            12.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );

        ts.draw_paragraph(
            list,
            &data.title_para,
            snap_dp(layout.card_rect.x + 20.0, s),
            snap_dp(layout.card_rect.y + 16.0, s),
        );

        let close_pressed = self.hovered_close && self.pointer_down;
        draw_icon_pill(
            list,
            ts,
            icons,
            layout.close_rect,
            Icon::Close,
            IconPillStyle {
                hovered: self.hovered_close,
                pressed: close_pressed,
                color: if self.hovered_close || close_pressed {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );

        let body_clip = Rect::new(
            snap_dp(layout.card_rect.x + 20.0, s),
            data.body_y,
            (layout.card_rect.w - 40.0).max(0.0),
            (layout.confirm_rect.y - 10.0 - data.body_y).max(0.0),
        );
        list.push_clip(body_clip);
        ts.draw_paragraph(list, &data.body_para, body_clip.x, data.body_y);
        list.pop_clip();

        draw_button(
            list,
            ts,
            icons,
            layout.cancel_rect,
            Button {
                label: "Отмена",
                icon: None,
                style: ButtonStyle::Secondary,
                state: ButtonState {
                    hovered: self.hovered_cancel,
                    pressed: self.hovered_cancel && self.pointer_down,
                    disabled: false,
                },
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            layout.confirm_rect,
            Button {
                label: data.confirm_label,
                icon: None,
                style: ButtonStyle::Danger,
                state: ButtonState {
                    hovered: self.hovered_confirm,
                    pressed: self.hovered_confirm && self.pointer_down,
                    disabled: false,
                },
            },
            s,
        );
    }

    fn reset_interaction(&mut self) {
        self.hovered_close = false;
        self.hovered_cancel = false;
        self.hovered_confirm = false;
        self.pointer_down = false;
        self.layout = ConfirmModalLayout::default();
    }

    fn update_hover(&mut self, x_dp: f32, y_dp: f32) {
        self.hovered_close = rect_contains(self.layout.close_rect, x_dp, y_dp);
        self.hovered_cancel = rect_contains(self.layout.cancel_rect, x_dp, y_dp);
        self.hovered_confirm = rect_contains(self.layout.confirm_rect, x_dp, y_dp);
    }

    fn confirm(&mut self, snapshot: &AppStateSnapshot, actions: &mut Vec<UiAction>) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.reset_interaction();

        let chat = snapshot.chats.iter().find(|c| c.id == pending.chat_id);
        let me_id = snapshot.me.as_ref().map(|u| u.id);
        if let (Some(chat), Some(me)) = (chat, me_id) {
            if pending.is_self_leave {
                if can_leave_group(chat, me, pending.user_id) {
                    actions.push(UiAction::Core(CoreCommand::LeaveChat {
                        chat_id: pending.chat_id,
                    }));
                }
            } else if can_kick_member(chat, me, pending.user_id) {
                actions.push(UiAction::Core(CoreCommand::KickMember {
                    chat_id: pending.chat_id,
                    user_id: pending.user_id,
                }));
            }
        }
    }

    fn prepare_layout(
        &mut self,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) -> Option<PreparedConfirm> {
        let pending = self.pending.as_ref()?;
        let s = safe_scale(viewport.scale);
        let vw = viewport.width_dp();
        let vh = viewport.height_dp();

        let group_title = snapshot
            .chats
            .iter()
            .find(|c| c.id == pending.chat_id)
            .map(|c| c.title.as_str())
            .unwrap_or("Группа");
        let (title, body, confirm_label) = if pending.is_self_leave {
            (
                "Выйти из группы?",
                format!(
                    "Вы покинете группу «{group_title}». Вернуться можно будет только по новому приглашению."
                ),
                "Выйти",
            )
        } else {
            (
                "Удалить участника?",
                format!(
                    "Удалить {} из группы «{group_title}»?",
                    pending.display_name
                ),
                "Удалить",
            )
        };

        let pad_x = 20.0;
        let btn_gap = 10.0;
        let raw_cancel_w = measure_button_width(ts, "Отмена", None, ButtonStyle::Secondary, s);
        let raw_confirm_w = measure_button_width(ts, confirm_label, None, ButtonStyle::Danger, s);
        let min_buttons_card_w = raw_cancel_w + btn_gap + raw_confirm_w + pad_x * 2.0;
        let max_card_w = (vw - 40.0).max(240.0);
        let card_w = 420.0_f32.max(min_buttons_card_w).min(max_card_w);

        let avail_btns_w = (card_w - pad_x * 2.0 - btn_gap).max(80.0);
        let total_btns_w = raw_cancel_w + raw_confirm_w;
        let (cancel_w, confirm_w) = if total_btns_w > avail_btns_w && total_btns_w > 0.0 {
            let ratio = avail_btns_w / total_btns_w;
            (
                (raw_cancel_w * ratio).floor(),
                (raw_confirm_w * ratio).floor(),
            )
        } else {
            (raw_cancel_w, raw_confirm_w)
        };

        let title_max_w = (card_w - pad_x - 52.0).max(80.0);
        let mut title_para = Paragraph::new(Wrap::Words);
        title_para.push(title, TextStyle::sans_bold(16.0, palette::TEXT));
        title_para.layout(ts, title_max_w, s);
        let title_h = (title_para.height_px() as f32 / s).ceil();

        let body_max_w = (card_w - pad_x * 2.0).max(80.0);
        let mut body_para = Paragraph::new(Wrap::Words);
        body_para.push(&body, TextStyle::sans(14.0, palette::TEXT_SECONDARY));
        body_para.layout(ts, body_max_w, s);
        let body_h = (body_para.height_px() as f32 / s).ceil();

        let top_pad = 16.0;
        let title_to_body = 12.0;
        let body_to_btns = 22.0;
        let btn_h = 36.0;
        let bottom_pad = 18.0;

        let body_offset_y = top_pad + title_h + title_to_body;
        let raw_card_h = body_offset_y + body_h + body_to_btns + btn_h + bottom_pad;
        let card_h = raw_card_h.max(168.0).min((vh - 40.0).max(140.0));

        let card = snap_rect(
            Rect::new((vw - card_w) * 0.5, (vh - card_h) * 0.5, card_w, card_h),
            s,
        );
        let close_rect = snap_rect(Rect::new(card.right() - 40.0, card.y + 12.0, 28.0, 28.0), s);
        let btn_y = snap_dp(card.bottom() - bottom_pad - btn_h, s);
        let confirm_rect = snap_rect(
            Rect::new(card.right() - pad_x - confirm_w, btn_y, confirm_w, btn_h),
            s,
        );
        let cancel_rect = snap_rect(
            Rect::new(confirm_rect.x - btn_gap - cancel_w, btn_y, cancel_w, btn_h),
            s,
        );
        let body_y = snap_dp(card.y + body_offset_y, s);

        self.layout = ConfirmModalLayout {
            card_rect: card,
            close_rect,
            cancel_rect,
            confirm_rect,
        };

        Some(PreparedConfirm {
            title_para,
            body_para,
            body_y,
            confirm_label,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rudis_proto::{ChatMemberDto, UserDto, UserKind, UserSummaryDto};

    use super::*;
    use crate::Modifiers;

    fn sample_user(id: Uuid, display_name: &str, is_admin: bool) -> UserDto {
        UserDto {
            id,
            username: Some("user".to_string()),
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            is_admin,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn sample_chat(id: Uuid, kind: ChatKind, my_role: Option<ChatMemberRole>) -> ChatSummaryView {
        ChatSummaryView {
            id,
            kind,
            title: "Team".to_string(),
            raw_title: Some("Team".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role,
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }
    }

    fn sample_member(user_id: Uuid, display_name: &str, role: ChatMemberRole) -> ChatMemberDto {
        ChatMemberDto {
            user_id,
            username: None,
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            role,
            online: true,
            joined_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn sample_directory_user(id: Uuid, display_name: &str) -> UserSummaryDto {
        UserSummaryDto {
            id,
            username: None,
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            online: false,
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn sample_snapshot(
        me_id: Uuid,
        other_id: Uuid,
        chat: ChatSummaryView,
        is_admin: bool,
    ) -> AppStateSnapshot {
        let mut snapshot = AppStateSnapshot {
            me: Some(sample_user(me_id, "Alice", is_admin)),
            selected_chat_id: Some(chat.id),
            chats: vec![chat.clone()],
            ..AppStateSnapshot::default()
        };
        snapshot.chat_members.insert(
            chat.id,
            vec![
                sample_member(me_id, "Alice", ChatMemberRole::Owner),
                sample_member(other_id, "Bob", ChatMemberRole::Member),
            ],
        );
        snapshot
    }

    fn rect_center(r: Rect) -> (f32, f32) {
        (r.x + r.w * 0.5, r.y + r.h * 0.5)
    }

    fn key_down(key: KeyCode) -> UiInputEvent {
        UiInputEvent::KeyDown {
            key,
            modifiers: Modifiers::default(),
            physical_key: None,
        }
    }

    fn mouse_btn(
        button: MouseButtonKind,
        state: ElementState,
        x_dp: f32,
        y_dp: f32,
    ) -> UiInputEvent {
        UiInputEvent::MouseButton {
            button,
            state,
            x_dp,
            y_dp,
            modifiers: Modifiers::default(),
        }
    }

    fn test_viewport() -> Viewport {
        Viewport::new(1280, 720, 1.0)
    }

    fn open_kick_modal() -> (ConfirmModalState, AppStateSnapshot, Uuid, Uuid) {
        let me_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let chat = sample_chat(chat_id, ChatKind::Group, Some(ChatMemberRole::Owner));
        let snapshot = sample_snapshot(me_id, other_id, chat.clone(), false);
        let mut modal = ConfirmModalState::default();
        modal.open_for_action(&snapshot, &chat, MemberRowAction::Kick(other_id));
        (modal, snapshot, chat_id, other_id)
    }

    fn open_leave_modal() -> (ConfirmModalState, AppStateSnapshot, Uuid) {
        let me_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let chat = sample_chat(chat_id, ChatKind::Group, Some(ChatMemberRole::Member));
        let snapshot = sample_snapshot(me_id, other_id, chat.clone(), false);
        let mut modal = ConfirmModalState::default();
        modal.open_for_action(&snapshot, &chat, MemberRowAction::Leave(me_id));
        (modal, snapshot, chat_id)
    }

    #[test]
    fn rbac_matrix_covers_all_chat_role_target_and_admin_combinations() {
        let me_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();

        let kinds = [ChatKind::Dm, ChatKind::Group];
        let roles = [
            Some(ChatMemberRole::Owner),
            Some(ChatMemberRole::Member),
            None,
        ];
        let target_is_self_cases = [true, false];
        let admin_cases = [false, true];

        let mut total_cases = 0usize;
        for kind in kinds {
            for my_role in roles {
                for target_is_self in target_is_self_cases {
                    for is_admin in admin_cases {
                        total_cases += 1;
                        let target_id = if target_is_self { me_id } else { other_id };
                        let chat = sample_chat(chat_id, kind, my_role);
                        let snapshot = sample_snapshot(me_id, other_id, chat.clone(), is_admin);

                        let expected_kick = kind == ChatKind::Group
                            && my_role == Some(ChatMemberRole::Owner)
                            && !target_is_self;
                        let expected_leave =
                            kind == ChatKind::Group && my_role.is_some() && target_is_self;

                        assert_eq!(
                            can_kick_member(&chat, me_id, target_id),
                            expected_kick,
                            "can_kick_member mismatch for kind={kind:?}, role={my_role:?}, self={target_is_self}, admin={is_admin}"
                        );
                        assert_eq!(
                            can_leave_group(&chat, me_id, target_id),
                            expected_leave,
                            "can_leave_group mismatch for kind={kind:?}, role={my_role:?}, self={target_is_self}, admin={is_admin}"
                        );

                        // Kick modal open + Enter confirm must follow the same matrix,
                        // and `is_admin` must never grant kick permission on its own.
                        let mut kick_modal = ConfirmModalState::default();
                        kick_modal.open_for_action(
                            &snapshot,
                            &chat,
                            MemberRowAction::Kick(target_id),
                        );
                        assert_eq!(
                            kick_modal.is_open(),
                            expected_kick,
                            "open_for_action(Kick) mismatch for kind={kind:?}, role={my_role:?}, self={target_is_self}, admin={is_admin}"
                        );
                        if expected_kick {
                            let pending = kick_modal.pending().expect("pending kick");
                            assert_eq!(pending.chat_id, chat_id);
                            assert_eq!(pending.user_id, target_id);
                            assert!(!pending.is_self_leave);

                            let (consumed, actions) = kick_modal.handle_event(
                                &key_down(KeyCode::Enter),
                                &snapshot,
                                &mut ts,
                                vp,
                            );
                            assert!(consumed);
                            assert_eq!(
                                actions,
                                vec![UiAction::Core(CoreCommand::KickMember {
                                    chat_id,
                                    user_id: target_id,
                                })]
                            );
                            assert!(!kick_modal.is_open());
                        }

                        // Leave modal open + Enter confirm must follow the same matrix.
                        let mut leave_modal = ConfirmModalState::default();
                        leave_modal.open_for_action(
                            &snapshot,
                            &chat,
                            MemberRowAction::Leave(target_id),
                        );
                        assert_eq!(
                            leave_modal.is_open(),
                            expected_leave,
                            "open_for_action(Leave) mismatch for kind={kind:?}, role={my_role:?}, self={target_is_self}, admin={is_admin}"
                        );
                        if expected_leave {
                            let pending = leave_modal.pending().expect("pending leave");
                            assert_eq!(pending.chat_id, chat_id);
                            assert_eq!(pending.user_id, target_id);
                            assert!(pending.is_self_leave);

                            let (consumed, actions) = leave_modal.handle_event(
                                &key_down(KeyCode::Enter),
                                &snapshot,
                                &mut ts,
                                vp,
                            );
                            assert!(consumed);
                            assert_eq!(
                                actions,
                                vec![UiAction::Core(CoreCommand::LeaveChat { chat_id })]
                            );
                            assert!(!leave_modal.is_open());
                        }
                    }
                }
            }
        }
        assert_eq!(total_cases, 24);
    }

    #[test]
    fn open_for_action_ignores_missing_me() {
        let chat_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let chat = sample_chat(chat_id, ChatKind::Group, Some(ChatMemberRole::Owner));
        let snapshot = AppStateSnapshot {
            me: None,
            chats: vec![chat.clone()],
            ..AppStateSnapshot::default()
        };

        let mut modal = ConfirmModalState::default();
        modal.open_for_action(&snapshot, &chat, MemberRowAction::Kick(other_id));
        assert!(!modal.is_open());
        modal.open_for_action(&snapshot, &chat, MemberRowAction::Leave(other_id));
        assert!(!modal.is_open());
    }

    #[test]
    fn resolve_sender_name_follows_me_members_directory_fallback_order() {
        let me_id = Uuid::new_v4();
        let member_id = Uuid::new_v4();
        let dir_id = Uuid::new_v4();
        let unknown_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();

        let mut snapshot = AppStateSnapshot {
            me: Some(sample_user(me_id, "Me Name", false)),
            directory_users: vec![
                sample_directory_user(me_id, "Dir Me"),
                sample_directory_user(member_id, "Dir Member"),
                sample_directory_user(dir_id, "Dir Only"),
            ],
            ..AppStateSnapshot::default()
        };
        snapshot.chat_members.insert(
            chat_id,
            vec![
                sample_member(me_id, "Member Me", ChatMemberRole::Owner),
                sample_member(member_id, "Chat Member", ChatMemberRole::Member),
            ],
        );

        assert_eq!(resolve_sender_name(&snapshot, chat_id, me_id), "Me Name");
        assert_eq!(
            resolve_sender_name(&snapshot, chat_id, member_id),
            "Chat Member"
        );
        assert_eq!(resolve_sender_name(&snapshot, chat_id, dir_id), "Dir Only");
        assert_eq!(
            resolve_sender_name(&snapshot, chat_id, unknown_id),
            "Пользователь"
        );
    }

    #[test]
    fn closed_modal_does_not_consume_events_and_uses_default_cursor() {
        let me_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let chat = sample_chat(chat_id, ChatKind::Group, Some(ChatMemberRole::Owner));
        let snapshot = sample_snapshot(me_id, other_id, chat, false);
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();
        let mut modal = ConfirmModalState::default();

        assert!(!modal.is_open());
        assert!(modal.pending().is_none());
        assert_eq!(
            modal.desired_cursor(Some((100.0, 100.0))),
            UiCursor::Default
        );

        let events = [
            key_down(KeyCode::Escape),
            key_down(KeyCode::Enter),
            UiInputEvent::MouseMove {
                x_dp: 200.0,
                y_dp: 200.0,
            },
            mouse_btn(MouseButtonKind::Left, ElementState::Pressed, 200.0, 200.0),
            UiInputEvent::FocusChanged(false),
        ];
        for ev in &events {
            let (consumed, actions) = modal.handle_event(ev, &snapshot, &mut ts, vp);
            assert!(!consumed);
            assert!(actions.is_empty());
        }
    }

    #[test]
    fn confirm_via_click_emits_kick_and_leave_and_closes_modal() {
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();

        // Kick flow via left click on confirm button.
        let (mut kick_modal, kick_snap, kick_chat_id, other_id) = open_kick_modal();
        let (consumed, actions) = kick_modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &kick_snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());

        let layout = kick_modal.layout().clone();
        assert!(layout.card_rect.w > 0.0 && layout.card_rect.h > 0.0);
        assert!(layout.confirm_rect.w > 0.0 && layout.confirm_rect.h > 0.0);

        let (cx, cy) = rect_center(layout.confirm_rect);
        let (consumed, actions) = kick_modal.handle_event(
            &mouse_btn(MouseButtonKind::Left, ElementState::Pressed, cx, cy),
            &kick_snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert_eq!(
            actions,
            vec![UiAction::Core(CoreCommand::KickMember {
                chat_id: kick_chat_id,
                user_id: other_id,
            })]
        );
        assert!(!kick_modal.is_open());
        assert_eq!(kick_modal.layout(), &ConfirmModalLayout::default());

        // Self-leave flow via left click on confirm button.
        let (mut leave_modal, leave_snap, leave_chat_id) = open_leave_modal();
        leave_modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &leave_snap,
            &mut ts,
            vp,
        );
        let (lx, ly) = rect_center(leave_modal.layout().confirm_rect);
        let (consumed, actions) = leave_modal.handle_event(
            &mouse_btn(MouseButtonKind::Left, ElementState::Pressed, lx, ly),
            &leave_snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert_eq!(
            actions,
            vec![UiAction::Core(CoreCommand::LeaveChat {
                chat_id: leave_chat_id,
            })]
        );
        assert!(!leave_modal.is_open());
    }

    #[test]
    fn cancel_via_escape_cancel_button_close_button_and_backdrop_click() {
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();

        // 1. Escape key.
        let (mut modal, snap, _, _) = open_kick_modal();
        let (consumed, actions) =
            modal.handle_event(&key_down(KeyCode::Escape), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 2. Cancel button click.
        let (mut modal, snap, _, _) = open_kick_modal();
        modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &snap,
            &mut ts,
            vp,
        );
        let (cx, cy) = rect_center(modal.layout().cancel_rect);
        let (consumed, actions) = modal.handle_event(
            &mouse_btn(MouseButtonKind::Left, ElementState::Pressed, cx, cy),
            &snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 3. Close (X) button click.
        let (mut modal, snap, _, _) = open_kick_modal();
        modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &snap,
            &mut ts,
            vp,
        );
        let (xx, xy) = rect_center(modal.layout().close_rect);
        let (consumed, actions) = modal.handle_event(
            &mouse_btn(MouseButtonKind::Left, ElementState::Pressed, xx, xy),
            &snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 4. Backdrop click outside card_rect.
        let (mut modal, snap, _, _) = open_kick_modal();
        modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &snap,
            &mut ts,
            vp,
        );
        assert!(!rect_contains(modal.layout().card_rect, 2.0, 2.0));
        let (consumed, actions) = modal.handle_event(
            &mouse_btn(MouseButtonKind::Left, ElementState::Pressed, 2.0, 2.0),
            &snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());
    }

    #[test]
    fn hover_cursor_focus_loss_and_negative_clicks_keep_modal_open() {
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();
        let (mut modal, snap, _, _) = open_kick_modal();

        // Populate layout via MouseMove.
        let (consumed, actions) = modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: 0.0,
                y_dp: 0.0,
            },
            &snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());

        let layout = modal.layout().clone();
        let close_pt = rect_center(layout.close_rect);
        let cancel_pt = rect_center(layout.cancel_rect);
        let confirm_pt = rect_center(layout.confirm_rect);
        let card_bg_pt = (layout.card_rect.x + 10.0, layout.card_rect.y + 10.0);

        assert!(rect_contains(layout.card_rect, card_bg_pt.0, card_bg_pt.1));
        assert!(!rect_contains(
            layout.close_rect,
            card_bg_pt.0,
            card_bg_pt.1
        ));
        assert!(!rect_contains(
            layout.cancel_rect,
            card_bg_pt.0,
            card_bg_pt.1
        ));
        assert!(!rect_contains(
            layout.confirm_rect,
            card_bg_pt.0,
            card_bg_pt.1
        ));

        // Cursor changes to Pointer on interactive buttons and Default elsewhere.
        assert_eq!(modal.desired_cursor(Some(close_pt)), UiCursor::Pointer);
        assert_eq!(modal.desired_cursor(Some(cancel_pt)), UiCursor::Pointer);
        assert_eq!(modal.desired_cursor(Some(confirm_pt)), UiCursor::Pointer);
        assert_eq!(modal.desired_cursor(Some(card_bg_pt)), UiCursor::Default);
        assert_eq!(modal.desired_cursor(Some((2.0, 2.0))), UiCursor::Default);
        assert_eq!(modal.desired_cursor(None), UiCursor::Default);

        // MouseMove updates hover state cleanly.
        modal.handle_event(
            &UiInputEvent::MouseMove {
                x_dp: confirm_pt.0,
                y_dp: confirm_pt.1,
            },
            &snap,
            &mut ts,
            vp,
        );
        assert!(modal.hovered_confirm);
        assert!(!modal.hovered_cancel);
        assert!(!modal.hovered_close);

        // Left press on card background (missing all buttons) keeps modal open and sets pointer_down.
        let (consumed, actions) = modal.handle_event(
            &mouse_btn(
                MouseButtonKind::Left,
                ElementState::Pressed,
                card_bg_pt.0,
                card_bg_pt.1,
            ),
            &snap,
            &mut ts,
            vp,
        );
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(modal.is_open());
        assert!(modal.pointer_down);

        // FocusChanged(false) clears pointer_down without closing the modal.
        let (consumed, actions) =
            modal.handle_event(&UiInputEvent::FocusChanged(false), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(modal.is_open());
        assert!(!modal.pointer_down);

        // FocusChanged(true) also keeps modal open.
        let (consumed, actions) =
            modal.handle_event(&UiInputEvent::FocusChanged(true), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(modal.is_open());

        // Mouse release over confirm/cancel/close/backdrop does not confirm or close.
        for (x, y) in [confirm_pt, cancel_pt, close_pt, (2.0, 2.0)] {
            let (consumed, actions) = modal.handle_event(
                &mouse_btn(MouseButtonKind::Left, ElementState::Released, x, y),
                &snap,
                &mut ts,
                vp,
            );
            assert!(consumed);
            assert!(actions.is_empty());
            assert!(modal.is_open());
            assert!(!modal.pointer_down);
        }

        // Right-click on confirm/cancel/backdrop does not confirm or close.
        for (x, y) in [confirm_pt, cancel_pt, (2.0, 2.0)] {
            let (consumed, actions) = modal.handle_event(
                &mouse_btn(MouseButtonKind::Right, ElementState::Pressed, x, y),
                &snap,
                &mut ts,
                vp,
            );
            assert!(consumed);
            assert!(actions.is_empty());
            assert!(modal.is_open());
        }

        // Non-action keys, text input, and scroll are consumed without closing or emitting commands.
        let benign_events = [
            key_down(KeyCode::Space),
            key_down(KeyCode::Tab),
            key_down(KeyCode::Backspace),
            UiInputEvent::Text("confirm".to_string()),
            UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: -20.0,
                x_dp: card_bg_pt.0,
                y_dp: card_bg_pt.1,
            },
        ];
        for ev in &benign_events {
            let (consumed, actions) = modal.handle_event(ev, &snap, &mut ts, vp);
            assert!(consumed);
            assert!(actions.is_empty());
            assert!(modal.is_open());
        }
    }

    #[test]
    fn confirm_revalidates_permissions_and_drops_stale_actions() {
        let vp = test_viewport();
        let mut ts = TextSystem::without_fallback();

        // 1. Demoted from Owner to Member while kick modal is open.
        let (mut modal, mut snap, _, _) = open_kick_modal();
        snap.chats[0].my_role = Some(ChatMemberRole::Member);
        let (consumed, actions) = modal.handle_event(&key_down(KeyCode::Enter), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 2. Chat disappeared from snapshot while kick modal is open.
        let (mut modal, mut snap, _, _) = open_kick_modal();
        snap.chats.clear();
        let (consumed, actions) = modal.handle_event(&key_down(KeyCode::Enter), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 3. `snapshot.me` became None while kick modal is open.
        let (mut modal, mut snap, _, _) = open_kick_modal();
        snap.me = None;
        let (consumed, actions) = modal.handle_event(&key_down(KeyCode::Enter), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());

        // 4. Removed from group (`my_role = None`) while self-leave modal is open.
        let (mut modal, mut snap, _) = open_leave_modal();
        snap.chats[0].my_role = None;
        let (consumed, actions) = modal.handle_event(&key_down(KeyCode::Enter), &snap, &mut ts, vp);
        assert!(consumed);
        assert!(actions.is_empty());
        assert!(!modal.is_open());
    }
}
