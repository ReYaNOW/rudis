//! Tab rendering helpers for [`SettingsModalState`]:
//! Profile, Audio & Video, Notifications & Tray, and Admin tabs.

use rudis_core::traits::{MediaDevice, VideoSlot, VoiceMode};
use rudis_core::ui_contract::AppStateSnapshot;
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::{UserDto, UserKind};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::chat_overlays::format_bytes;
use crate::settings_modal::{
    AdminUserAction, DeviceDropdownKind, SettingsModalState, VAD_MAX_DB, VAD_MIN_DB, is_admin_user,
};
use crate::sidebar::{IconPillStyle, draw_avatar, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, draw_card_with_fill, round_px, safe_scale,
    snap_dp, snap_rect,
};

impl SettingsModalState {
    pub(crate) fn render_profile_tab(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let card = snap_rect(Rect::new(rect.x, rect.y, rect.w, 146.0), s);
        draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);

        let name = snapshot
            .me
            .as_ref()
            .map(|u| u.display_name.as_str())
            .unwrap_or("Пользователь");
        let me_id = snapshot.me.as_ref().map(|u| u.id).unwrap_or(Uuid::nil());
        let av = snap_rect(Rect::new(card.x + 16.0, card.y + 16.0, 44.0, 44.0), s);
        draw_avatar(list, ts, av, name, me_id, true, s);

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
        info.layout(ts, (rect.w - 240.0).max(80.0), s);
        ts.draw_paragraph(
            list,
            &info,
            snap_dp(av.right() + 12.0, s),
            snap_dp(card.y + 24.0, s),
        );

        if let Some(r) = self.layout.profile_logout_rect {
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Выйти из аккаунта", None, ButtonStyle::Danger, false),
                s,
            );
        }
        draw_text(
            list,
            ts,
            (snap_dp(card.x + 16.0, s), snap_dp(card.y + 72.0, s)),
            200.0,
            "Отображаемое имя",
            TextStyle::sans(12.0, palette::TEXT_SECONDARY),
            s,
        );
        if let Some(r) = self.layout.profile_name_rect {
            self.profile_display_name.render(list, ts, r, s);
        }
        if let Some(r) = self.layout.profile_save_rect {
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Сохранить", Some(Icon::Check), ButtonStyle::Primary, false),
                s,
            );
        }

        if snapshot
            .me
            .as_ref()
            .is_some_and(|u| u.kind == UserKind::Guest)
        {
            let up = snap_rect(Rect::new(rect.x, rect.y + 164.0, rect.w, 256.0), s);
            draw_card_with_fill(list, up, 10.0, palette::BG, palette::BORDER, s);
            draw_text(
                list,
                ts,
                (snap_dp(up.x + 16.0, s), snap_dp(up.y + 14.0, s)),
                up.w - 32.0,
                "ПЕРЕЙТИ НА ПОСТОЯННЫЙ АККАУНТ",
                TextStyle::sans_bold(11.5, palette::TEXT_MUTED),
                s,
            );
            draw_text(
                list,
                ts,
                (snap_dp(up.x + 16.0, s), snap_dp(up.y + 34.0, s)),
                up.w - 32.0,
                "Сохраните чаты и историю: задайте логин и пароль для гостевого профиля.",
                TextStyle::sans(12.5, palette::TEXT_SECONDARY),
                s,
            );
            if let Some(r) = self.layout.upgrade_username_rect {
                self.upgrade_username.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_password_rect {
                self.upgrade_password.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_display_name_rect {
                self.upgrade_display_name.render(list, ts, r, s);
            }
            if let Some(r) = self.layout.upgrade_submit_rect {
                draw_button(
                    list,
                    ts,
                    icons,
                    r,
                    flat_btn(
                        "Создать постоянный аккаунт",
                        Some(Icon::Check),
                        ButtonStyle::Primary,
                        false,
                    ),
                    s,
                );
            }
            if let Some(err) = self.upgrade_error.as_deref() {
                draw_text(
                    list,
                    ts,
                    (snap_dp(up.x + 252.0, s), snap_dp(up.y + 212.0, s)),
                    up.w - 260.0,
                    err,
                    TextStyle::sans(12.0, palette::ERROR),
                    s,
                );
            }
        }
    }

    pub(crate) fn render_audio_video_tab(
        &self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);
        let mut top_y = rect.y;

        if snapshot.livekit_degraded {
            let warn = snap_rect(Rect::new(rect.x, top_y, rect.w, 32.0), s);
            draw_card_with_fill(
                list,
                warn,
                8.0,
                palette::WARNING.with_alpha(0.14),
                palette::WARNING,
                s,
            );
            draw_text(
                list,
                ts,
                (snap_dp(warn.x + 12.0, s), snap_dp(warn.y + 8.0, s)),
                warn.w - 24.0,
                "Голосовой сервер (LiveKit) в режиме деградации — звонки временно ограничены",
                TextStyle::sans(12.0, palette::WARNING),
                s,
            );
            top_y += 40.0;
        }

        let dev_card = snap_rect(Rect::new(rect.x, top_y, rect.w, 214.0), s);
        draw_card_with_fill(list, dev_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(dev_card.x + 16.0, s), snap_dp(dev_card.y + 14.0, s)),
            200.0,
            "УСТРОЙСТВА",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        if let Some(r) = self.layout.refresh_devices_rect {
            draw_icon_pill(
                list,
                ts,
                icons,
                r,
                Icon::Refresh,
                IconPillStyle {
                    hovered: false,
                    pressed: false,
                    color: palette::TEXT_SECONDARY,
                },
            );
        }

        let selectors = [
            (
                self.layout.audio_in_rect,
                "Микрофон",
                &snapshot.audio_inputs,
                snapshot.settings.selected_audio_input.as_deref(),
                "Микрофон не найден",
            ),
            (
                self.layout.audio_out_rect,
                "Вывод звука",
                &snapshot.audio_outputs,
                snapshot.settings.selected_audio_output.as_deref(),
                "Устройство вывода не найдено",
            ),
            (
                self.layout.camera_rect,
                "Вебкамера",
                &snapshot.cameras,
                snapshot.settings.selected_camera.as_deref(),
                "Камера не найдена",
            ),
        ];
        for (rect_opt, label, devs, sel, empty_msg) in selectors {
            if let Some(r) = rect_opt {
                let cur = resolve_device_label(devs, sel, empty_msg);
                draw_device_selector(
                    list,
                    ts,
                    icons,
                    DeviceSelectorView {
                        rect: r,
                        label,
                        value: &cur,
                        disabled: devs.is_empty(),
                        scale: s,
                    },
                );
            }
        }

        let voice_y = top_y + 226.0;
        let voice_h = if snapshot.camera_preview_active {
            310.0
        } else {
            196.0
        };
        let voice_card = snap_rect(Rect::new(rect.x, voice_y, rect.w, voice_h), s);
        draw_card_with_fill(list, voice_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(voice_card.x + 16.0, s),
                snap_dp(voice_card.y + 14.0, s),
            ),
            220.0,
            "ПЕРЕДАЧА ГОЛОСА",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );

        let is_vad = matches!(snapshot.settings.voice_mode, VoiceMode::Vad { .. });
        if let Some(r) = self.layout.vad_mode_rect {
            let st = if is_vad {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Активация по голосу (VAD)", None, st, false),
                s,
            );
        }
        if let Some(r) = self.layout.ptt_mode_rect {
            let st = if !is_vad {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Push-to-Talk (в фокусе)", None, st, false),
                s,
            );
        }

        if is_vad {
            let db = snapshot
                .settings
                .vad_threshold
                .clamp(VAD_MIN_DB, VAD_MAX_DB);
            draw_text(
                list,
                ts,
                (snap_dp(voice_card.x + 16.0, s), snap_dp(voice_y + 82.0, s)),
                260.0,
                "Порог чувствительности VAD",
                TextStyle::sans(12.5, palette::TEXT_SECONDARY),
                s,
            );
            let mut db_p = Paragraph::new(Wrap::Words);
            db_p.push(
                &format!("{db:.0} dB"),
                TextStyle::sans_bold(12.5, palette::TEXT),
            );
            db_p.layout(ts, 70.0, s);
            ts.draw_paragraph(
                list,
                &db_p,
                snap_dp(voice_card.right() - 16.0 - db_p.max_line_width_px() / s, s),
                snap_dp(voice_y + 82.0, s),
            );
            if let Some(slider) = self.layout.vad_slider_rect {
                list.rounded_rect(slider, [5.0; 4], palette::CODE_BG);
                let lw = (slider.w * snapshot.local_mic_level.clamp(0.0, 1.0)).max(0.0);
                if lw > 0.0 {
                    list.rounded_rect(
                        snap_rect(Rect::new(slider.x, slider.y, lw, slider.h), s),
                        [5.0; 4],
                        palette::SUCCESS,
                    );
                }
                let frac = ((db - VAD_MIN_DB) / (VAD_MAX_DB - VAD_MIN_DB)).clamp(0.0, 1.0);
                let mx = round_px(slider.x + slider.w * frac - 2.0, s) / s;
                list.rounded_rect(
                    snap_rect(Rect::new(mx, slider.y - 3.0, 4.0, slider.h + 6.0), s),
                    [2.0; 4],
                    palette::WARNING,
                );
            }
        } else {
            draw_text(
                list,
                ts,
                (snap_dp(voice_card.x + 16.0, s), snap_dp(voice_y + 94.0, s)),
                voice_card.w - 160.0,
                &format!("Клавиша PTT: {}", snapshot.settings.ptt_key),
                TextStyle::sans(13.0, palette::TEXT),
                s,
            );
            if let Some(r) = self.layout.ptt_capture_rect {
                let (lbl, st) = if self.capturing_ptt_key {
                    ("Нажмите...", ButtonStyle::Primary)
                } else {
                    ("Назначить", ButtonStyle::Secondary)
                };
                draw_button(list, ts, icons, r, flat_btn(lbl, None, st, false), s);
            }
        }

        if let Some(r) = self.layout.mic_test_rect {
            let (lbl, st) = if snapshot.mic_test_active {
                ("Остановить тест", ButtonStyle::Danger)
            } else {
                ("Проверить микрофон", ButtonStyle::Secondary)
            };
            let dis = snapshot.audio_inputs.is_empty() && !snapshot.mic_test_active;
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn(lbl, Some(Icon::Mic), st, dis),
                s,
            );
        }
        if let Some(r) = self.layout.camera_preview_rect {
            let (lbl, st) = if snapshot.camera_preview_active {
                ("Остановить превью", ButtonStyle::Danger)
            } else {
                ("Проверить камеру", ButtonStyle::Secondary)
            };
            let dis = snapshot.cameras.is_empty() && !snapshot.camera_preview_active;
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn(lbl, Some(Icon::Video), st, dis),
                s,
            );
        }
        if let Some(pr) = self.layout.camera_preview_frame_rect {
            draw_card_with_fill(list, pr, 8.0, palette::CODE_BG, palette::BORDER, s);
            if let Some(frame) = ctx.video_frames.get(&VideoSlot::LocalPreview)
                && frame.width > 0
                && frame.height > 0
            {
                let tid = ctx.video_textures.bind_frame(list, frame);
                list.image(pr, tid, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
            } else {
                draw_text(
                    list,
                    ts,
                    (snap_dp(pr.x + 12.0, s), snap_dp(pr.y + 44.0, s)),
                    pr.w - 16.0,
                    "Ожидание кадра...",
                    TextStyle::sans(12.0, palette::TEXT_MUTED),
                    s,
                );
            }
        }

        if let Some(kind) = self.open_dropdown {
            let devices: &[MediaDevice] = match kind {
                DeviceDropdownKind::AudioInput => &snapshot.audio_inputs,
                DeviceDropdownKind::AudioOutput => &snapshot.audio_outputs,
                DeviceDropdownKind::Camera => &snapshot.cameras,
            };
            if let (Some((_, _, first)), Some((_, _, last))) = (
                self.layout.dropdown_items.first(),
                self.layout.dropdown_items.last(),
            ) {
                let menu_r = snap_rect(
                    Rect::new(first.x, first.y, first.w, last.bottom() - first.y),
                    s,
                );
                draw_card_with_fill(list, menu_r, 8.0, palette::SURFACE, palette::BORDER, s);
                for (dev, (_, _, r)) in devices.iter().zip(self.layout.dropdown_items.iter()) {
                    draw_text(
                        list,
                        ts,
                        (snap_dp(r.x + 10.0, s), snap_dp(r.y + 7.0, s)),
                        r.w - 20.0,
                        &dev.name,
                        TextStyle::sans(12.5, palette::TEXT).ellipsis(),
                        s,
                    );
                }
            }
        }
    }

    pub(crate) fn render_notifications_tab(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let card = snap_rect(Rect::new(rect.x, rect.y, rect.w, 184.0), s);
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
        ];
        for (label, enabled, sw_opt) in rows {
            if let Some(sw) = sw_opt {
                draw_toggle_row(list, ts, card.x + 16.0, sw, label, enabled, s);
            }
        }
    }

    pub(crate) fn render_admin_tab(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        rect: Rect,
        scale: f32,
    ) {
        if !is_admin_user(snapshot) {
            return;
        }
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
        draw_text(
            list,
            ts,
            (snap_dp(code_r.x + 12.0, s), snap_dp(code_r.y + 8.0, s)),
            code_r.w - 20.0,
            static_code,
            TextStyle::mono(13.0, palette::TEXT),
            s,
        );
        if let Some(r) = self.layout.admin_copy_static_rect {
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Копировать", Some(Icon::Copy), ButtonStyle::Primary, false),
                s,
            );
        }
        if let Some(r) = self.layout.admin_rotate_static_rect {
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Перевыпустить", None, ButtonStyle::Secondary, false),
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
            draw_toggle_row(
                list,
                ts,
                inv_card.x + 16.0,
                sw,
                "Требовать инвайт-код для новых входов",
                req_inv,
                s,
            );
        }
        if let Some(sw) = self.layout.admin_toggle_allow_guest_rect {
            draw_toggle_row(
                list,
                ts,
                inv_card.x + 16.0,
                sw,
                "Разрешить быстрый гостевой вход по нику",
                allow_guest,
                s,
            );
        }
        if let Some(code) = snapshot.last_created_invite_plaintext.as_deref() {
            draw_text(
                list,
                ts,
                (
                    snap_dp(inv_card.x + 16.0, s),
                    snap_dp(inv_card.y + 152.0, s),
                ),
                inv_card.w - 148.0,
                &format!("Новый одноразовый код: {code}"),
                TextStyle::mono(12.0, palette::SUCCESS),
                s,
            );
            if let Some(r) = self.layout.admin_copy_onetime_rect {
                draw_button(
                    list,
                    ts,
                    icons,
                    r,
                    flat_btn("Копировать", None, ButtonStyle::Secondary, false),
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
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("+ Одноразовый инвайт", None, ButtonStyle::Secondary, false),
                s,
            );
        }

        if let Some(list_rect) = self.layout.admin_users_viewport_rect {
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
                        scale: s,
                    },
                );
            }
            list.pop_clip();
        }
    }
}

fn flat_btn(label: &str, icon: Option<Icon>, style: ButtonStyle, disabled: bool) -> Button<'_> {
    Button {
        label,
        icon,
        style,
        state: ButtonState {
            hovered: false,
            pressed: false,
            disabled,
        },
    }
}

struct DeviceSelectorView<'a> {
    rect: Rect,
    label: &'a str,
    value: &'a str,
    disabled: bool,
    scale: f32,
}

fn draw_device_selector(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    view: DeviceSelectorView<'_>,
) {
    let DeviceSelectorView {
        rect,
        label,
        value,
        disabled,
        scale,
    } = view;
    let s = safe_scale(scale);
    draw_text(
        list,
        ts,
        (snap_dp(rect.x, s), snap_dp(rect.y - 18.0, s)),
        rect.w,
        label,
        TextStyle::sans(12.0, palette::TEXT_SECONDARY),
        s,
    );
    let fill = if disabled {
        palette::CODE_BG.with_alpha(0.6)
    } else {
        palette::CODE_BG
    };
    draw_card_with_fill(list, rect, 8.0, fill, palette::BORDER, s);
    let col = if disabled {
        palette::TEXT_MUTED
    } else {
        palette::TEXT
    };
    draw_text(
        list,
        ts,
        (snap_dp(rect.x + 12.0, s), snap_dp(rect.y + 8.0, s)),
        (rect.w - 36.0).max(40.0),
        value,
        TextStyle::sans(13.0, col).ellipsis(),
        s,
    );
    ts.draw_icon(
        list,
        icons,
        Icon::Chevd,
        snap_rect(
            Rect::new(
                rect.right() - 24.0,
                rect.y + (rect.h - 14.0) * 0.5,
                14.0,
                14.0,
            ),
            s,
        ),
        palette::TEXT_MUTED,
    );
}

fn draw_toggle_row(
    list: &mut DrawList,
    ts: &mut TextSystem,
    label_x: f32,
    sw: Rect,
    label: &str,
    enabled: bool,
    scale: f32,
) {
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
        palette::ACCENT
    } else {
        palette::CODE_BG
    };
    list.rounded_rect(sw, [11.0; 4], track);
    if !enabled {
        list.rounded_rect_border(sw, [11.0; 4], 1.0, palette::BORDER);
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
    scale: f32,
}

fn render_admin_user_row(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    view: AdminUserRowView<'_>,
) {
    let AdminUserRowView {
        user,
        online,
        is_me,
        row,
        actions,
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
    for (act, r) in actions {
        match *act {
            AdminUserAction::RevokeSessions(uid) if uid == user.id => {
                draw_button(
                    list,
                    ts,
                    icons,
                    *r,
                    flat_btn("Сбросить сессии", None, ButtonStyle::Secondary, false),
                    s,
                );
            }
            AdminUserAction::ToggleDisabled { user_id, disabled } if user_id == user.id => {
                let (lbl, st) = if disabled {
                    ("Бан", ButtonStyle::Danger)
                } else {
                    ("Разбан", ButtonStyle::Secondary)
                };
                draw_button(list, ts, icons, *r, flat_btn(lbl, None, st, false), s);
            }
            AdminUserAction::DeleteGuest(uid) if uid == user.id => {
                draw_button(
                    list,
                    ts,
                    icons,
                    *r,
                    flat_btn("Удалить", None, ButtonStyle::Danger, false),
                    s,
                );
            }
            _ => {}
        }
    }
}

fn resolve_device_label(
    devices: &[MediaDevice],
    selected: Option<&str>,
    empty_fallback: &str,
) -> String {
    if devices.is_empty() {
        return empty_fallback.to_string();
    }
    if let Some(id) = selected
        && let Some(dev) = devices.iter().find(|d| d.id == id)
    {
        return dev.name.clone();
    }
    devices
        .iter()
        .find(|d| d.is_default)
        .or_else(|| devices.first())
        .map(|d| d.name.clone())
        .unwrap_or_else(|| empty_fallback.to_string())
}
