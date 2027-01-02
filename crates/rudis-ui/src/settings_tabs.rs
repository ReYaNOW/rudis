//! Tab rendering helpers for [`SettingsModalState`]:
//! Profile, Notifications & Tray, and Admin tabs.

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand, DiagnosticReportStatus};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{CreateInviteRequest, UpdateAdminSettingsRequest, UserDto, UserKind};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{UserAvatarSpec, draw_user_avatar};
use crate::call_panel::{CallRenderCtx, draw_text};
use crate::chat_overlays::format_bytes;
use crate::settings_modal::{
    AdminUserAction, PROFILE_UPGRADE_CARD_H, PROFILE_UPGRADE_CARD_H_ERR, SettingsModalState,
    is_admin_user, profile_card_height, profile_second_card_y,
};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, apply_button_cursor, apply_pointer_cursor, apply_text_cursor,
    draw_button, draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{UiAction, UiCursor};

impl SettingsModalState {
    pub(crate) fn render_profile_tab(
        &mut self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
        cursor: &mut UiCursor,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let avatars = &mut *ctx.avatars;
        let s = safe_scale(scale);
        let vp = self.layout.profile_viewport_rect.unwrap_or(rect);
        let scroll_y = self.profile_scroll.offset_dp(s);
        let top_y = rect.y - scroll_y;
        let pointer = self.pointer_pos().filter(|&(x, y)| rect_contains(vp, x, y));

        list.push_clip(vp);

        let has_avatar_err = self.effective_avatar_error(snapshot).is_some();
        let card_h = profile_card_height(has_avatar_err);
        let card = snap_rect(Rect::new(rect.x, top_y, rect.w, card_h), s);
        draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);

        let name = snapshot
            .me
            .as_ref()
            .map(|u| u.display_name.as_str())
            .unwrap_or("Пользователь");
        let me_id = snapshot.me.as_ref().map(|u| u.id).unwrap_or(Uuid::nil());
        let me_avatar_hash = snapshot.me.as_ref().and_then(|u| u.avatar_hash.as_deref());
        let has_avatar = me_avatar_hash.is_some_and(|h| !h.trim().is_empty());
        let av = self
            .layout
            .profile_avatar_rect
            .unwrap_or_else(|| snap_rect(Rect::new(card.x + 16.0, card.y + 12.0, 64.0, 64.0), s));
        draw_user_avatar(
            list,
            ts,
            avatars,
            snapshot,
            UserAvatarSpec {
                rect: av,
                display_name: name,
                user_id: me_id,
                avatar_hash: me_avatar_hash,
                is_group: false,
                scale: s,
            },
        );
        let av_hovered = pointer.is_some_and(|(px, py)| rect_contains(av, px, py));
        if !snapshot.avatar_uploading {
            apply_pointer_cursor(av, pointer, false, cursor);
            if av_hovered {
                list.rounded_rect_border(av, [av.w * 0.5; 4], 2.0, palette::ACCENT_FOCUS);
            }
        }

        let mut info = Paragraph::new(Wrap::Words);
        info.push(name, TextStyle::sans_bold(15.0, palette::TEXT));
        if let Some(me) = snapshot.me.as_ref() {
            if let Some(un) = me.username.as_deref() {
                info.push(
                    &format!("  @{un}"),
                    TextStyle::sans(13.0, palette::TEXT_SECONDARY),
                );
            } else if me.kind == UserKind::Guest {
                info.push("  ГОСТЬ", TextStyle::sans_bold(11.5, palette::WARNING));
            }
            if me.is_admin {
                info.push("  ADMIN", TextStyle::sans_bold(11.5, palette::ACCENT_FOCUS));
            }
        }
        let info_x = snap_dp(av.right() + 14.0, s);
        let info_right = self
            .layout
            .profile_logout_rect
            .map_or(card.right() - 16.0, |r| r.x - 10.0);
        info.layout(ts, (info_right - info_x).max(60.0), s);
        ts.draw_paragraph(list, &info, info_x, snap_dp(card.y + 14.0, s));

        if let Some(r) = self.layout.profile_avatar_upload_rect {
            let st = if pointer.is_some() {
                self.button_state(r, snapshot.avatar_uploading)
            } else {
                ButtonState {
                    hovered: false,
                    pressed: false,
                    disabled: snapshot.avatar_uploading,
                }
            };
            apply_button_cursor(st, cursor);
            let label = if snapshot.avatar_uploading {
                "Загрузка..."
            } else if has_avatar {
                "Сменить аватар"
            } else {
                "Загрузить аватар"
            };
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn(label, None, ButtonStyle::Secondary, st),
                s,
            );
        }
        if let Some(r) = self.layout.profile_avatar_delete_rect {
            let st = if pointer.is_some() {
                self.button_state(r, snapshot.avatar_uploading)
            } else {
                ButtonState {
                    hovered: false,
                    pressed: false,
                    disabled: snapshot.avatar_uploading,
                }
            };
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Удалить", None, ButtonStyle::Danger, st),
                s,
            );
        }
        if let Some(err) = self.effective_avatar_error(snapshot) {
            draw_text(
                list,
                ts,
                (snap_dp(card.x + 16.0, s), snap_dp(card.y + 82.0, s)),
                (card.w - 32.0).max(80.0),
                err,
                TextStyle::sans(12.0, palette::ERROR).ellipsis(),
                s,
            );
        }

        if let Some(r) = self.layout.profile_logout_rect {
            let st = if pointer.is_some() {
                self.button_state(r, false)
            } else {
                ButtonState {
                    hovered: false,
                    pressed: false,
                    disabled: false,
                }
            };
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Выйти из аккаунта", None, ButtonStyle::Danger, st),
                s,
            );
        }
        let name_label_y = if has_avatar_err { 104.0 } else { 86.0 };
        draw_text(
            list,
            ts,
            (snap_dp(card.x + 16.0, s), snap_dp(card.y + name_label_y, s)),
            200.0,
            "Отображаемое имя",
            TextStyle::sans(12.0, palette::TEXT_SECONDARY),
            s,
        );
        if let Some(r) = self.layout.profile_name_rect {
            apply_text_cursor(r, pointer, cursor);
            self.profile_display_name.render(list, ts, r, s);
        }
        if let Some(r) = self.layout.profile_save_rect {
            let st = if pointer.is_some() {
                self.button_state(r, false)
            } else {
                ButtonState {
                    hovered: false,
                    pressed: false,
                    disabled: false,
                }
            };
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Сохранить", Some(Icon::Check), ButtonStyle::Primary, st),
                s,
            );
        }

        if snapshot
            .me
            .as_ref()
            .is_some_and(|u| u.kind == UserKind::Guest)
        {
            let card_h = if self.upgrade_error.is_some() {
                PROFILE_UPGRADE_CARD_H_ERR
            } else {
                PROFILE_UPGRADE_CARD_H
            };
            let up = snap_rect(
                Rect::new(
                    rect.x,
                    top_y + profile_second_card_y(has_avatar_err),
                    rect.w,
                    card_h,
                ),
                s,
            );
            draw_card_with_fill(list, up, 10.0, palette::BG, palette::BORDER, s);
            draw_text(
                list,
                ts,
                (snap_dp(up.x + 16.0, s), snap_dp(up.y + 10.0, s)),
                up.w - 32.0,
                "ПЕРЕЙТИ НА ПОСТОЯННЫЙ АККАУНТ",
                TextStyle::sans_bold(11.5, palette::TEXT_MUTED),
                s,
            );
            draw_text(
                list,
                ts,
                (snap_dp(up.x + 16.0, s), snap_dp(up.y + 26.0, s)),
                up.w - 32.0,
                "Сохраните чаты и историю: задайте логин и пароль для гостевого профиля.",
                TextStyle::sans(12.5, palette::TEXT_SECONDARY),
                s,
            );
            if let Some(r) = self.layout.upgrade_username_rect {
                apply_text_cursor(r, pointer, cursor);
                self.upgrade_username.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_password_rect {
                apply_text_cursor(r, pointer, cursor);
                self.upgrade_password.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_confirm_password_rect {
                apply_text_cursor(r, pointer, cursor);
                self.upgrade_confirm_password.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_display_name_rect {
                apply_text_cursor(r, pointer, cursor);
                self.upgrade_display_name.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_submit_rect {
                let st = if pointer.is_some() {
                    self.button_state(r, false)
                } else {
                    ButtonState {
                        hovered: false,
                        pressed: false,
                        disabled: false,
                    }
                };
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    r,
                    flat_btn(
                        "Создать постоянный аккаунт",
                        Some(Icon::Check),
                        ButtonStyle::Primary,
                        st,
                    ),
                    s,
                );
            }
            if let Some(err) = self.upgrade_error.as_deref() {
                draw_text(
                    list,
                    ts,
                    (snap_dp(up.x + 16.0, s), snap_dp(up.y + 226.0, s)),
                    (up.w - 32.0).max(80.0),
                    err,
                    TextStyle::sans(12.0, palette::ERROR),
                    s,
                );
            }
        } else if let Some(msg) = self.upgrade_success.as_deref() {
            let banner = snap_rect(
                Rect::new(
                    rect.x,
                    top_y + profile_second_card_y(has_avatar_err),
                    rect.w,
                    48.0,
                ),
                s,
            );
            draw_card_with_fill(
                list,
                banner,
                10.0,
                palette::SUCCESS.with_alpha(0.14),
                palette::SUCCESS,
                s,
            );
            let mut sp = Paragraph::new(Wrap::Words);
            sp.push(msg, TextStyle::sans_bold(13.0, palette::SUCCESS));
            sp.layout(ts, (banner.w - 32.0).max(80.0), s);
            let tx = snap_dp(banner.x + 16.0, s);
            let ty = round_px(
                banner.y + ((banner.h - sp.height_px() as f32 / s) * 0.5).max(0.0),
                s,
            ) / s;
            ts.draw_paragraph(list, &sp, tx, ty);
        }

        list.pop_clip();
        self.profile_scroll.draw_scrollbar(list, vp, s);
        if self.profile_scroll.is_hovered() || self.profile_scroll.is_dragging() {
            *cursor = UiCursor::Pointer;
        }
    }

    pub(crate) fn handle_notifications_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if self
            .layout
            .send_diag_log_button
            .is_some_and(|r| rect_contains(r, x, y))
        {
            if !matches!(
                snapshot.diagnostic_report_status,
                DiagnosticReportStatus::Sending
            ) {
                actions.push(UiAction::Core(CoreCommand::SendDiagnosticLog {
                    summary: None,
                    log_excerpt: None,
                }));
            }
            return;
        }
        let mut next = snapshot.settings.clone();
        if self
            .layout
            .toggle_tray_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.minimize_to_tray = !next.minimize_to_tray;
        } else if self
            .layout
            .toggle_notifications_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.notifications_enabled = !next.notifications_enabled;
        } else if self
            .layout
            .toggle_sounds_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.sounds_enabled = !next.sounds_enabled;
        } else if self
            .layout
            .toggle_autoscroll_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.autoscroll_on_typing = !next.autoscroll_on_typing;
        } else if self
            .layout
            .toggle_telemetry_rect
            .is_some_and(|r| rect_contains(r, x, y))
            || self
                .layout
                .toggle_telemetry_row_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            next.telemetry_enabled = !next.telemetry_enabled;
        } else if self
            .layout
            .toggle_gif_metadata_rect
            .is_some_and(|r| rect_contains(r, x, y))
            || self
                .layout
                .toggle_gif_metadata_row_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            next.show_gif_metadata = !next.show_gif_metadata;
        } else {
            return;
        }
        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
            next,
        ))));
    }

    pub(crate) fn render_notifications_tab(
        &self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
        cursor: &mut UiCursor,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);
        let pointer = self.pointer_pos();
        let card = snap_rect(Rect::new(rect.x, rect.y, rect.w, 340.0), s);
        draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(card.x + 16.0, s), snap_dp(card.y + 14.0, s)),
            card.w - 32.0,
            "УВЕДОМЛЕНИЯ И ПОВЕДЕНИЕ ОКНА",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        let rows = [
            (
                "Сворачивать в системный трей при закрытии окна",
                snapshot.settings.minimize_to_tray,
                self.layout.toggle_tray_rect,
            ),
            (
                "Системные уведомления о новых сообщениях и звонках",
                snapshot.settings.notifications_enabled,
                self.layout.toggle_notifications_rect,
            ),
            (
                "Звуки уведомлений и входящего звонка",
                snapshot.settings.sounds_enabled,
                self.layout.toggle_sounds_rect,
            ),
            (
                "Автоскролл вниз при наборе текста",
                snapshot.settings.autoscroll_on_typing,
                self.layout.toggle_autoscroll_rect,
            ),
        ];
        for (label, enabled, sw_opt) in rows {
            if let Some(sw) = sw_opt {
                let hovered = self.open && self.is_hovered(sw);
                let pressed = hovered && self.is_pressed(sw);
                if hovered {
                    apply_pointer_cursor(sw, pointer, false, cursor);
                }
                draw_toggle_row(
                    list,
                    ts,
                    ToggleRowView {
                        label_x: card.x + 16.0,
                        sw,
                        label,
                        enabled,
                        hovered,
                        pressed,
                        scale: s,
                    },
                );
            }
        }
        if let Some(sw) = self.layout.toggle_telemetry_rect {
            let hit = self.layout.toggle_telemetry_row_rect.unwrap_or(sw);
            let hovered = self.open && (self.is_hovered(sw) || self.is_hovered(hit));
            let pressed = hovered && (self.is_pressed(sw) || self.is_pressed(hit));
            if hovered {
                apply_pointer_cursor(hit, pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: card.x + 16.0,
                    sw,
                    label: "Телеметрия звонков и ошибок",
                    enabled: snapshot.settings.telemetry_enabled,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
            draw_text(
                list,
                ts,
                (snap_dp(card.x + 16.0, s), snap_dp(sw.y + 24.0, s)),
                (sw.x - (card.x + 16.0) - 12.0).max(80.0),
                "Отправлять диагностику звонков и ошибок (без текстов сообщений)",
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
                s,
            );
        }
        if let Some(sw) = self.layout.toggle_gif_metadata_rect {
            let hit = self.layout.toggle_gif_metadata_row_rect.unwrap_or(sw);
            let hovered = self.open && (self.is_hovered(sw) || self.is_hovered(hit));
            let pressed = hovered && (self.is_pressed(sw) || self.is_pressed(hit));
            if hovered {
                apply_pointer_cursor(hit, pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: card.x + 16.0,
                    sw,
                    label: "Показывать метаданные под GIF",
                    enabled: snapshot.settings.show_gif_metadata,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
            draw_text(
                list,
                ts,
                (snap_dp(card.x + 16.0, s), snap_dp(sw.y + 24.0, s)),
                (sw.x - (card.x + 16.0) - 12.0).max(80.0),
                "Отображать формат, разрешение и размер под GIF в чате",
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
                s,
            );
        }

        let diag_card = snap_rect(Rect::new(rect.x, rect.y + 352.0, rect.w, 114.0), s);
        draw_card_with_fill(list, diag_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(diag_card.x + 16.0, s),
                snap_dp(diag_card.y + 14.0, s),
            ),
            diag_card.w - 32.0,
            "ДИАГНОСТИКА И ЛОГИ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        let sending = matches!(
            snapshot.diagnostic_report_status,
            DiagnosticReportStatus::Sending
        );
        if let Some(btn_r) = self.layout.send_diag_log_button {
            let st = if self.open {
                self.button_state(btn_r, sending)
            } else {
                ButtonState {
                    hovered: false,
                    pressed: false,
                    disabled: sending,
                }
            };
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                btn_r,
                flat_btn(
                    "Отправить диагностический лог",
                    None,
                    ButtonStyle::Secondary,
                    st,
                ),
                s,
            );
        }
        let (status_text, status_color) = match &snapshot.diagnostic_report_status {
            DiagnosticReportStatus::Idle => (
                "Последние ~150 строк очищенного лога (без токенов и сообщений)".to_owned(),
                palette::TEXT_MUTED,
            ),
            DiagnosticReportStatus::Sending => (
                "Отправка диагностического лога...".to_owned(),
                palette::TEXT_SECONDARY,
            ),
            DiagnosticReportStatus::Sent { report_id } => {
                (format!("Лог отправлен (#{report_id})"), palette::SUCCESS)
            }
            DiagnosticReportStatus::Failed(err) => {
                (format!("Ошибка отправки: {err}"), palette::ERROR)
            }
        };
        draw_text(
            list,
            ts,
            (
                snap_dp(diag_card.x + 16.0, s),
                snap_dp(diag_card.y + 84.0, s),
            ),
            (diag_card.w - 32.0).max(80.0),
            &status_text,
            TextStyle::sans(11.5, status_color).ellipsis(),
            s,
        );
    }

    pub(crate) fn handle_admin_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if !is_admin_user(snapshot) {
            return;
        }
        if self
            .layout
            .admin_copy_static_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::CopyToClipboard(ov.static_invite_code.clone()));
        } else if self
            .layout
            .admin_rotate_static_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminRotateStaticInvite));
        } else if self
            .layout
            .admin_copy_onetime_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(code) = snapshot.last_created_invite_plaintext.as_ref()
        {
            actions.push(UiAction::CopyToClipboard(code.clone()));
        } else if self
            .layout
            .admin_toggle_require_invite_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::Core(CoreCommand::AdminUpdateSettings(
                UpdateAdminSettingsRequest {
                    require_invite_code: Some(!ov.settings.require_invite_code),
                    allow_guest_join: None,
                    max_attachment_bytes: None,
                },
            )));
        } else if self
            .layout
            .admin_toggle_allow_guest_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::Core(CoreCommand::AdminUpdateSettings(
                UpdateAdminSettingsRequest {
                    require_invite_code: None,
                    allow_guest_join: Some(!ov.settings.allow_guest_join),
                    max_attachment_bytes: None,
                },
            )));
        } else if self
            .layout
            .admin_create_invite_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            if !self.is_admin_create_invite_pending() {
                self.mark_admin_create_invite_pending(snapshot);
                actions.push(UiAction::Core(CoreCommand::AdminCreateInvite(
                    CreateInviteRequest {
                        max_uses: Some(1),
                        expires_in_hours: Some(24),
                    },
                )));
            }
        } else if let Some((act, _)) = self
            .layout
            .admin_user_actions
            .iter()
            .find(|(_, r)| rect_contains(*r, x, y))
        {
            let cmd = match *act {
                AdminUserAction::RevokeSessions(user_id) => {
                    CoreCommand::AdminRevokeUserSessions { user_id }
                }
                AdminUserAction::ToggleDisabled { user_id, disabled } => {
                    CoreCommand::AdminSetUserDisabled { user_id, disabled }
                }
                AdminUserAction::DeleteGuest(user_id) => CoreCommand::AdminDeleteUser { user_id },
            };
            actions.push(UiAction::Core(cmd));
        }
    }

    pub(crate) fn render_admin_tab(
        &self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
        cursor: &mut UiCursor,
    ) {
        if !is_admin_user(snapshot) {
            return;
        }
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);

        let stat_w = (rect.w - 20.0) / 3.0;
        let (u_val, u_sub, c_val, st_val) = if let Some(ov) = snapshot.admin_overview.as_ref() {
            (
                ov.total_users.to_string(),
                format!("({} онлайн)", ov.online_users),
                ov.active_calls.to_string(),
                format_bytes(i64::try_from(ov.storage_bytes).unwrap_or(i64::MAX)),
            )
        } else {
            (
                "—".to_string(),
                String::new(),
                "—".to_string(),
                "—".to_string(),
            )
        };
        for (idx, (val, sub, cap)) in [
            (u_val.as_str(), u_sub.as_str(), "Пользователи"),
            (c_val.as_str(), "", "Активные звонки"),
            (st_val.as_str(), "", "Вложения на диске"),
        ]
        .into_iter()
        .enumerate()
        {
            let sr = snap_rect(
                Rect::new(rect.x + idx as f32 * (stat_w + 10.0), rect.y, stat_w, 74.0),
                s,
            );
            draw_card_with_fill(list, sr, 10.0, palette::BG, palette::BORDER, s);
            let mut vp = Paragraph::new(Wrap::Words);
            vp.push(val, TextStyle::sans_bold(18.0, palette::TEXT));
            if !sub.is_empty() {
                vp.push(&format!(" {sub}"), TextStyle::sans(12.0, palette::SUCCESS));
            }
            vp.layout(ts, sr.w - 24.0, s);
            ts.draw_paragraph(list, &vp, snap_dp(sr.x + 14.0, s), snap_dp(sr.y + 14.0, s));
            draw_text(
                list,
                ts,
                (snap_dp(sr.x + 14.0, s), snap_dp(sr.y + 44.0, s)),
                sr.w - 24.0,
                cap,
                TextStyle::sans(11.5, palette::TEXT_MUTED),
                s,
            );
        }

        let inv_y = rect.y + 88.0;
        let has_onetime = snapshot.last_created_invite_plaintext.is_some();
        let inv_card = snap_rect(
            Rect::new(
                rect.x,
                inv_y,
                rect.w,
                if has_onetime { 182.0 } else { 148.0 },
            ),
            s,
        );
        draw_card_with_fill(list, inv_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(inv_card.x + 16.0, s), snap_dp(inv_card.y + 14.0, s)),
            inv_card.w - 32.0,
            "СТАТИЧЕСКИЙ КОД-ПРИГЛАШЕНИЕ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );

        let code_right = self
            .layout
            .admin_copy_static_rect
            .map(|r| r.x - 10.0)
            .unwrap_or(inv_card.right() - 16.0);
        let code_r = snap_rect(
            Rect::new(
                inv_card.x + 16.0,
                inv_card.y + 38.0,
                (code_right - inv_card.x - 16.0).max(120.0),
                34.0,
            ),
            s,
        );
        draw_card_with_fill(list, code_r, 8.0, palette::CODE_BG, palette::BORDER, s);
        let static_code = snapshot
            .admin_overview
            .as_ref()
            .map(|o| o.static_invite_code.as_str())
            .unwrap_or("—");
        let code_clip = snap_rect(
            Rect::new(
                code_r.x + 8.0,
                code_r.y + 2.0,
                (code_r.w - 16.0).max(0.0),
                (code_r.h - 4.0).max(0.0),
            ),
            s,
        );
        list.push_clip(code_clip);
        draw_text(
            list,
            ts,
            (snap_dp(code_r.x + 12.0, s), snap_dp(code_r.y + 8.0, s)),
            (code_r.w - 24.0).max(16.0),
            static_code,
            TextStyle::mono(13.0, palette::TEXT).ellipsis(),
            s,
        );
        list.pop_clip();
        let pointer = self.pointer_pos();
        if let Some(r) = self.layout.admin_copy_static_rect {
            let st = self.button_state(r, false);
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Копировать", Some(Icon::Copy), ButtonStyle::Primary, st),
                s,
            );
        }
        if let Some(r) = self.layout.admin_rotate_static_rect {
            let st = self.button_state(r, false);
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Перевыпустить", None, ButtonStyle::Secondary, st),
                s,
            );
        }
        let req_inv = snapshot
            .admin_overview
            .as_ref()
            .is_some_and(|o| o.settings.require_invite_code);
        let allow_guest = snapshot
            .admin_overview
            .as_ref()
            .is_some_and(|o| o.settings.allow_guest_join);
        if let Some(sw) = self.layout.admin_toggle_require_invite_rect {
            let hovered = self.open && self.is_hovered(sw);
            let pressed = hovered && self.is_pressed(sw);
            if hovered {
                apply_pointer_cursor(sw, pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: inv_card.x + 16.0,
                    sw,
                    label: "Требовать инвайт-код для новых входов",
                    enabled: req_inv,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
        }
        if let Some(sw) = self.layout.admin_toggle_allow_guest_rect {
            let hovered = self.open && self.is_hovered(sw);
            let pressed = hovered && self.is_pressed(sw);
            if hovered {
                apply_pointer_cursor(sw, pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: inv_card.x + 16.0,
                    sw,
                    label: "Разрешить быстрый гостевой вход по нику",
                    enabled: allow_guest,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
        }
        if let Some(code) = snapshot.last_created_invite_plaintext.as_deref() {
            let onetime_max_w = self
                .layout
                .admin_copy_onetime_rect
                .map(|r| (r.x - inv_card.x - 24.0).max(80.0))
                .unwrap_or((inv_card.w - 148.0).max(80.0));
            let onetime_clip = snap_rect(
                Rect::new(inv_card.x + 16.0, inv_card.y + 148.0, onetime_max_w, 26.0),
                s,
            );
            list.push_clip(onetime_clip);
            draw_text(
                list,
                ts,
                (
                    snap_dp(inv_card.x + 16.0, s),
                    snap_dp(inv_card.y + 152.0, s),
                ),
                onetime_max_w,
                &format!("Новый одноразовый код: {code}"),
                TextStyle::mono(12.0, palette::SUCCESS).ellipsis(),
                s,
            );
            list.pop_clip();
            if let Some(r) = self.layout.admin_copy_onetime_rect {
                let st = self.button_state(r, false);
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    r,
                    flat_btn("Копировать", None, ButtonStyle::Secondary, st),
                    s,
                );
            }
        }

        let users_y = inv_y + if has_onetime { 192.0 } else { 158.0 };
        let users_card = snap_rect(
            Rect::new(
                rect.x,
                users_y,
                rect.w,
                (self.layout.card_rect.bottom() - 20.0 - users_y).max(120.0),
            ),
            s,
        );
        draw_card_with_fill(list, users_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(users_card.x + 16.0, s),
                snap_dp(users_card.y + 16.0, s),
            ),
            200.0,
            "ПОЛЬЗОВАТЕЛИ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        if let Some(r) = self.layout.admin_create_invite_rect {
            let st = self.button_state(r, self.is_admin_create_invite_pending());
            apply_button_cursor(st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("+ Одноразовый инвайт", None, ButtonStyle::Secondary, st),
                s,
            );
        }

        if let Some(list_rect) = self.layout.admin_users_viewport_rect {
            let list_pointer = pointer.filter(|&(x, y)| rect_contains(list_rect, x, y));
            list.push_clip(list_rect);
            let row_h = 40.0;
            let scroll_y = self.admin_users_scroll.offset_dp(s);
            let me_id = snapshot.me.as_ref().map(|m| m.id);
            for (idx, user) in snapshot.admin_users.iter().enumerate() {
                let ry = list_rect.y + idx as f32 * row_h - scroll_y;
                if ry + row_h < list_rect.y || ry > list_rect.bottom() {
                    continue;
                }
                if idx > 0 {
                    list.rect(
                        snap_rect(Rect::new(list_rect.x, ry, list_rect.w, 1.0), s),
                        palette::BORDER.with_alpha(0.6),
                    );
                }
                render_admin_user_row(
                    list,
                    ts,
                    icons,
                    AdminUserRowView {
                        user,
                        online: snapshot.online_user_ids.contains(&user.id),
                        is_me: me_id == Some(user.id),
                        row: Rect::new(list_rect.x, ry, list_rect.w, row_h),
                        actions: &self.layout.admin_user_actions,
                        pointer: list_pointer,
                        pointer_down: self.open && self.is_pressed(list_rect),
                        scale: s,
                    },
                    cursor,
                );
            }
            list.pop_clip();
            self.admin_users_scroll.draw_scrollbar(list, list_rect, s);
            if self.admin_users_scroll.is_hovered() || self.admin_users_scroll.is_dragging() {
                *cursor = UiCursor::Pointer;
            }
        }
    }
}

pub(crate) fn flat_btn(
    label: &str,
    icon: Option<Icon>,
    style: ButtonStyle,
    state: ButtonState,
) -> Button<'_> {
    Button {
        label,
        icon,
        style,
        state,
    }
}

pub(crate) struct ToggleRowView<'a> {
    pub(crate) label_x: f32,
    pub(crate) sw: Rect,
    pub(crate) label: &'a str,
    pub(crate) enabled: bool,
    pub(crate) hovered: bool,
    pub(crate) pressed: bool,
    pub(crate) scale: f32,
}

pub(crate) fn draw_toggle_row(list: &mut DrawList, ts: &mut TextSystem, view: ToggleRowView<'_>) {
    let ToggleRowView {
        label_x,
        sw,
        label,
        enabled,
        hovered,
        pressed,
        scale,
    } = view;
    let s = safe_scale(scale);
    draw_text(
        list,
        ts,
        (snap_dp(label_x, s), snap_dp(sw.y + 3.0, s)),
        (sw.x - label_x - 12.0).max(80.0),
        label,
        TextStyle::sans(13.0, palette::TEXT),
        s,
    );
    let track = if enabled {
        if pressed {
            Color::hex(0x5E4798)
        } else if hovered {
            Color::hex(0x7F65BE)
        } else {
            palette::ACCENT
        }
    } else if pressed {
        palette::BG
    } else if hovered {
        Color::hex(0x3B3E4D)
    } else {
        palette::CODE_BG
    };
    list.rounded_rect(sw, [11.0; 4], track);
    if !enabled {
        let border = if hovered {
            palette::TEXT_MUTED
        } else {
            palette::BORDER
        };
        list.rounded_rect_border(sw, [11.0; 4], 1.0, border);
    } else if hovered && !pressed {
        list.rounded_rect_border(sw, [11.0; 4], 1.0, Color::hex(0x9A82D6));
    }
    let kx = if enabled {
        sw.right() - 19.0
    } else {
        sw.x + 3.0
    };
    list.rounded_rect(
        snap_rect(Rect::new(kx, sw.y + 3.0, 16.0, 16.0), s),
        [8.0; 4],
        palette::TEXT,
    );
}

struct AdminUserRowView<'a> {
    user: &'a UserDto,
    online: bool,
    is_me: bool,
    row: Rect,
    actions: &'a [(AdminUserAction, Rect)],
    pointer: Option<(f32, f32)>,
    pointer_down: bool,
    scale: f32,
}

fn render_admin_user_row(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    view: AdminUserRowView<'_>,
    cursor: &mut UiCursor,
) {
    let AdminUserRowView {
        user,
        online,
        is_me,
        row,
        actions,
        pointer,
        pointer_down,
        scale,
    } = view;
    let s = safe_scale(scale);
    let label = match user.username.as_deref() {
        Some(un) => format!("{} (@{un})", user.display_name),
        None => user.display_name.clone(),
    };
    draw_text(
        list,
        ts,
        (snap_dp(row.x + 6.0, s), snap_dp(row.y + 11.0, s)),
        160.0,
        &label,
        TextStyle::sans(13.0, palette::TEXT).ellipsis(),
        s,
    );

    let (role_text, role_col) = if user.is_admin {
        ("ADMIN", palette::ACCENT_FOCUS)
    } else if user.kind == UserKind::Guest {
        ("ГОСТЬ", palette::WARNING)
    } else {
        ("USER", palette::SYN_KEYWORD)
    };
    draw_text(
        list,
        ts,
        (snap_dp(row.x + 172.0, s), snap_dp(row.y + 13.0, s)),
        52.0,
        role_text,
        TextStyle::sans_bold(11.0, role_col),
        s,
    );

    let (st_text, st_col) = if user.disabled_at.is_some() {
        ("Заблокирован", palette::ERROR)
    } else if online {
        ("Онлайн", palette::SUCCESS)
    } else {
        ("Офлайн", palette::TEXT_MUTED)
    };
    draw_text(
        list,
        ts,
        (snap_dp(row.x + 230.0, s), snap_dp(row.y + 12.0, s)),
        90.0,
        st_text,
        TextStyle::sans(12.0, st_col),
        s,
    );

    if is_me {
        draw_text(
            list,
            ts,
            (snap_dp(row.right() - 28.0, s), snap_dp(row.y + 12.0, s)),
            36.0,
            "Вы",
            TextStyle::sans(12.0, palette::TEXT_MUTED),
            s,
        );
        return;
    }
    let row_btn_state = |r: Rect| {
        let hovered = pointer.is_some_and(|(x, y)| rect_contains(r, x, y));
        ButtonState {
            hovered,
            pressed: hovered && pointer_down,
            disabled: false,
        }
    };
    for (act, r) in actions {
        match *act {
            AdminUserAction::RevokeSessions(uid) if uid == user.id => {
                let st = row_btn_state(*r);
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    *r,
                    flat_btn("Сбросить сессии", None, ButtonStyle::Secondary, st),
                    s,
                );
            }
            AdminUserAction::ToggleDisabled { user_id, disabled } if user_id == user.id => {
                let (lbl, style) = if disabled {
                    ("Бан", ButtonStyle::Danger)
                } else {
                    ("Разбан", ButtonStyle::Secondary)
                };
                let st = row_btn_state(*r);
                apply_button_cursor(st, cursor);
                draw_button(list, ts, icons, *r, flat_btn(lbl, None, style, st), s);
            }
            AdminUserAction::DeleteGuest(uid) if uid == user.id => {
                let st = row_btn_state(*r);
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    *r,
                    flat_btn("Удалить", None, ButtonStyle::Danger, st),
                    s,
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
use crate::settings_audio_tab::{
    SYSTEM_DEVICE_LABEL, UNAVAILABLE_DEVICE_LABEL, resolve_audio_device_label,
};
#[cfg(test)]
use rudis_core::traits::MediaDevice;

#[cfg(test)]
#[path = "settings_tabs_tests.rs"]
mod tests;
