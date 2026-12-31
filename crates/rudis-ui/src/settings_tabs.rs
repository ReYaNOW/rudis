//! Tab rendering helpers for [`SettingsModalState`]:
//! Profile, Audio & Video, Notifications & Tray, and Admin tabs.

use rudis_core::traits::{MediaDevice, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{CreateInviteRequest, UpdateAdminSettingsRequest, UserDto, UserKind};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{UserAvatarSpec, draw_user_avatar};
use crate::call_panel::{CallRenderCtx, draw_text};
use crate::chat_overlays::format_bytes;
use crate::settings_modal::{
    AdminUserAction, DeviceDropdownKind, PROFILE_UPGRADE_CARD_H, PROFILE_UPGRADE_CARD_H_ERR,
    SettingsModalState, VAD_MAX_DB, VAD_MIN_DB, is_admin_user, profile_card_height,
    profile_second_card_y,
};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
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

    pub(crate) fn render_audio_video_tab(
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
        let dropdown_menu_rect = self.open_dropdown.and_then(|_| {
            let (_, _, first) = self.layout.dropdown_items.first()?;
            let (_, _, last) = self.layout.dropdown_items.last()?;
            Some(snap_rect(
                Rect::new(first.x, first.y, first.w, last.bottom() - first.y),
                s,
            ))
        });
        let pointer_in_dropdown = dropdown_menu_rect
            .is_some_and(|mr| pointer.is_some_and(|(x, y)| rect_contains(mr, x, y)));
        let bg_pointer = if pointer_in_dropdown { None } else { pointer };
        let bg_btn_state = |r: Rect, disabled: bool| {
            let hovered = !disabled && !pointer_in_dropdown && self.open && self.is_hovered(r);
            ButtonState {
                hovered,
                pressed: hovered && self.is_pressed(r),
                disabled,
            }
        };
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
            let hovered = !pointer_in_dropdown && self.open && self.is_hovered(r);
            let pressed = hovered && self.is_pressed(r);
            if hovered {
                apply_pointer_cursor(r, bg_pointer, false, cursor);
            }
            draw_icon_pill(
                list,
                ts,
                icons,
                r,
                Icon::Refresh,
                IconPillStyle {
                    hovered,
                    pressed,
                    color: if hovered || pressed {
                        palette::TEXT
                    } else {
                        palette::TEXT_SECONDARY
                    },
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
                true,
            ),
            (
                self.layout.audio_out_rect,
                "Вывод звука",
                &snapshot.audio_outputs,
                snapshot.settings.selected_audio_output.as_deref(),
                "Устройство вывода не найдено",
                true,
            ),
            (
                self.layout.camera_rect,
                "Вебкамера",
                &snapshot.cameras,
                snapshot.settings.selected_camera.as_deref(),
                "Камера не найдена",
                false,
            ),
        ];
        for (rect_opt, label, devs, sel, empty_msg, is_audio) in selectors {
            if let Some(r) = rect_opt {
                let disabled = if is_audio {
                    devs.is_empty() && sel.is_none()
                } else {
                    devs.is_empty()
                };
                let hovered = !disabled && !pointer_in_dropdown && self.open && self.is_hovered(r);
                let pressed = hovered && self.is_pressed(r);
                if hovered {
                    apply_pointer_cursor(r, bg_pointer, disabled, cursor);
                }
                let cur = if is_audio {
                    resolve_audio_device_label(devs, sel, empty_msg)
                } else {
                    resolve_device_label(devs, sel, empty_msg)
                };
                draw_device_selector(
                    list,
                    ts,
                    icons,
                    DeviceSelectorView {
                        rect: r,
                        label,
                        value: &cur,
                        disabled,
                        hovered,
                        pressed,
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
            let btn_st = bg_btn_state(r, false);
            apply_button_cursor(btn_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Активация по голосу (VAD)", None, st, btn_st),
                s,
            );
        }
        if let Some(r) = self.layout.ptt_mode_rect {
            let st = if !is_vad {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            let btn_st = bg_btn_state(r, false);
            apply_button_cursor(btn_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn("Push-to-Talk (в фокусе)", None, st, btn_st),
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
                let slider_hit = Rect::new(
                    slider.x - 6.0,
                    slider.y - 10.0,
                    slider.w + 12.0,
                    slider.h + 20.0,
                );
                let slider_hovered = self.dragging_vad
                    || (!pointer_in_dropdown && self.open && self.is_hovered(slider_hit));
                if slider_hovered {
                    *cursor = UiCursor::Pointer;
                }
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
                let marker_col = if slider_hovered {
                    palette::TEXT
                } else {
                    palette::WARNING
                };
                list.rounded_rect(
                    snap_rect(Rect::new(mx, slider.y - 3.0, 4.0, slider.h + 6.0), s),
                    [2.0; 4],
                    marker_col,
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
                let btn_st = bg_btn_state(r, false);
                apply_button_cursor(btn_st, cursor);
                draw_button(list, ts, icons, r, flat_btn(lbl, None, st, btn_st), s);
            }
        }

        if let Some(r) = self.layout.mic_test_rect {
            let (lbl, st) = if snapshot.mic_test_active {
                ("Остановить тест", ButtonStyle::Danger)
            } else {
                ("Проверить микрофон", ButtonStyle::Secondary)
            };
            let dis = snapshot.audio_inputs.is_empty() && !snapshot.mic_test_active;
            let btn_st = bg_btn_state(r, dis);
            apply_button_cursor(btn_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn(lbl, Some(Icon::Mic), st, btn_st),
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
            let btn_st = bg_btn_state(r, dis);
            apply_button_cursor(btn_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                r,
                flat_btn(lbl, Some(Icon::Video), st, btn_st),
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
            if let Some(menu_r) = dropdown_menu_rect {
                draw_card_with_fill(list, menu_r, 8.0, palette::SURFACE, palette::BORDER, s);
                for (_, dev_id, r) in &self.layout.dropdown_items {
                    let item_label = match dev_id {
                        None => SYSTEM_DEVICE_LABEL,
                        Some(id) => devices
                            .iter()
                            .find(|d| d.id == *id)
                            .map_or(id.as_str(), |d| d.name.as_str()),
                    };
                    let hovered = self.open && self.is_hovered(*r);
                    if hovered {
                        apply_pointer_cursor(*r, pointer, false, cursor);
                        let item_bg = if self.is_pressed(*r) {
                            palette::BG
                        } else {
                            palette::CODE_BG
                        };
                        list.rounded_rect(
                            snap_rect(Rect::new(r.x + 2.0, r.y + 1.0, r.w - 4.0, r.h - 2.0), s),
                            [6.0; 4],
                            item_bg,
                        );
                    }
                    draw_text(
                        list,
                        ts,
                        (snap_dp(r.x + 10.0, s), snap_dp(r.y + 7.0, s)),
                        r.w - 20.0,
                        item_label,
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
        cursor: &mut UiCursor,
    ) {
        let s = safe_scale(scale);
        let pointer = self.pointer_pos();
        let card = snap_rect(Rect::new(rect.x, rect.y, rect.w, 296.0), s);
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
            actions.push(UiAction::Core(CoreCommand::AdminCreateInvite(
                CreateInviteRequest {
                    max_uses: Some(1),
                    expires_in_hours: Some(24),
                },
            )));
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
            let st = self.button_state(r, false);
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

struct DeviceSelectorView<'a> {
    rect: Rect,
    label: &'a str,
    value: &'a str,
    disabled: bool,
    hovered: bool,
    pressed: bool,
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
        hovered,
        pressed,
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
    } else if pressed {
        palette::BG
    } else if hovered {
        Color::hex(0x363948)
    } else {
        palette::CODE_BG
    };
    let border = if disabled {
        palette::BORDER
    } else if pressed {
        palette::ACCENT_FOCUS
    } else if hovered {
        palette::TEXT_MUTED
    } else {
        palette::BORDER
    };
    draw_card_with_fill(list, rect, 8.0, fill, border, s);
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
    let chev_col = if !disabled && (hovered || pressed) {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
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
        chev_col,
    );
}

struct ToggleRowView<'a> {
    label_x: f32,
    sw: Rect,
    label: &'a str,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    scale: f32,
}

fn draw_toggle_row(list: &mut DrawList, ts: &mut TextSystem, view: ToggleRowView<'_>) {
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

const SYSTEM_DEVICE_LABEL: &str = "Система";
const UNAVAILABLE_DEVICE_LABEL: &str = "Устройство недоступно";

fn resolve_audio_device_label(
    devices: &[MediaDevice],
    selected: Option<&str>,
    empty_fallback: &str,
) -> String {
    if devices.is_empty() && selected.is_none() {
        return empty_fallback.to_string();
    }
    let Some(id) = selected else {
        return SYSTEM_DEVICE_LABEL.to_string();
    };
    if matches!(id, "default" | "pipewire" | "pulse") {
        return SYSTEM_DEVICE_LABEL.to_string();
    }
    if let Some(dev) = devices.iter().find(|d| d.id == id) {
        return dev.name.clone();
    }
    UNAVAILABLE_DEVICE_LABEL.to_string()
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

#[cfg(test)]
#[path = "settings_tabs_tests.rs"]
mod tests;
