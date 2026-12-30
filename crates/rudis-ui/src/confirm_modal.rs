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
