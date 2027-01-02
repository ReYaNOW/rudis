//! Audio & Video tab layout, input handling, and rendering for [`SettingsModalState`].

use rudis_core::traits::{GlobalHotkeyAction, MediaDevice, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::call_panel::{CallRenderCtx, draw_text, slider_x_to_gain};
use crate::settings_hotkeys_tab::ptt_binding_label;
use crate::settings_modal::{
    DeviceDropdownKind, SettingsModalLayout, SettingsModalState, VAD_MAX_DB, VAD_MIN_DB,
    synced_settings_with_vad,
};
use crate::settings_tabs::{ToggleRowView, draw_toggle_row, flat_btn};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    ButtonState, ButtonStyle, apply_button_cursor, apply_pointer_cursor, draw_button,
    draw_card_with_fill, measure_button_width, rect_contains, round_px, safe_scale, snap_dp,
    snap_rect,
};
use crate::{ElementState, MouseButtonKind, UiAction, UiCursor, UiInputEvent};

const AUDIO_LIVEKIT_WARN_H: f32 = 40.0;
const AUDIO_DEV_CARD_H: f32 = 204.0;
const AUDIO_VOL_CARD_H: f32 = 74.0;
const AUDIO_VOICE_CARD_H: f32 = 244.0;
const AUDIO_VOICE_CARD_PREVIEW_H: f32 = 362.0;
const AUDIO_PTT_DUP_WARN_H: f32 = 42.0;
const AUDIO_CARD_GAP: f32 = 10.0;

pub(crate) const SYSTEM_DEVICE_LABEL: &str = "Система";
pub(crate) const UNAVAILABLE_DEVICE_LABEL: &str = "Устройство недоступно";

fn audio_video_content_height(
    livekit_degraded: bool,
    camera_preview_active: bool,
    ptt_dup_warn: bool,
) -> f32 {
    let warn_h = if livekit_degraded {
        AUDIO_LIVEKIT_WARN_H
    } else {
        0.0
    };
    let voice_h = if camera_preview_active {
        AUDIO_VOICE_CARD_PREVIEW_H
    } else {
        AUDIO_VOICE_CARD_H
    } + if ptt_dup_warn {
        AUDIO_PTT_DUP_WARN_H
    } else {
        0.0
    };
    warn_h + AUDIO_DEV_CARD_H + AUDIO_CARD_GAP + AUDIO_VOL_CARD_H + AUDIO_CARD_GAP + voice_h
}

pub(crate) fn compute_audio_video_layout(
    modal: &mut SettingsModalState,
    layout: &mut SettingsModalLayout,
    snapshot: &AppStateSnapshot,
    area: Rect,
    ts: &mut TextSystem,
    scale: f32,
) {
    let s = safe_scale(scale);
    let vp = snap_rect(area, s);
    layout.audio_viewport_rect = Some(vp);

    let show_ptt_dup_warn = !matches!(snapshot.settings.voice_mode, VoiceMode::Vad { .. })
        && modal.hotkey_duplicate_warning.is_some();
    let content_h = audio_video_content_height(
        snapshot.livekit_degraded,
        snapshot.camera_preview_active,
        show_ptt_dup_warn,
    );
    modal.audio_scroll.set_bounds(vp.h, content_h, s);
    let top_y = area.y - modal.audio_scroll.offset_dp(s);
    let (cx, cw) = (area.x, area.w);

    let dev_y = top_y
        + if snapshot.livekit_degraded {
            AUDIO_LIVEKIT_WARN_H
        } else {
            0.0
        };
    let sel_w = (cw - 32.0).max(160.0);
    layout.refresh_devices_rect = Some(snap_rect(
        Rect::new(cx + cw - 44.0, dev_y + 10.0, 28.0, 28.0),
        s,
    ));
    let r_in = snap_rect(Rect::new(cx + 16.0, dev_y + 46.0, sel_w, 34.0), s);
    let r_out = snap_rect(Rect::new(cx + 16.0, dev_y + 100.0, sel_w, 34.0), s);
    let r_cam = snap_rect(Rect::new(cx + 16.0, dev_y + 154.0, sel_w, 34.0), s);
    layout.audio_in_rect = Some(r_in);
    layout.audio_out_rect = Some(r_out);
    layout.camera_rect = Some(r_cam);

    if let Some(kind) = modal.open_dropdown {
        let (anchor, devices, has_system_row): (Rect, &[MediaDevice], bool) = match kind {
            DeviceDropdownKind::AudioInput => (r_in, &snapshot.audio_inputs, true),
            DeviceDropdownKind::AudioOutput => (r_out, &snapshot.audio_outputs, true),
            DeviceDropdownKind::Camera => (r_cam, &snapshot.cameras, false),
        };
        let mut row_idx = 0usize;
        if has_system_row {
            layout.dropdown_items.push((
                kind,
                None,
                snap_rect(
                    Rect::new(anchor.x, anchor.bottom() + 4.0, anchor.w, 30.0),
                    s,
                ),
            ));
            row_idx = 1;
        }
        for dev in devices {
            layout.dropdown_items.push((
                kind,
                Some(dev.id.clone()),
                snap_rect(
                    Rect::new(
                        anchor.x,
                        anchor.bottom() + 4.0 + row_idx as f32 * 30.0,
                        anchor.w,
                        30.0,
                    ),
                    s,
                ),
            ));
            row_idx += 1;
        }
    }

    let vol_y = dev_y + AUDIO_DEV_CARD_H + AUDIO_CARD_GAP;
    let col_gap = 20.0;
    let col_w = ((cw - 32.0 - col_gap) * 0.5).max(110.0);
    layout.mic_gain_slider_rect = Some(snap_rect(
        Rect::new(cx + 16.0, vol_y + 50.0, col_w, 10.0),
        s,
    ));
    layout.master_output_slider_rect = Some(snap_rect(
        Rect::new(cx + 16.0 + col_w + col_gap, vol_y + 50.0, col_w, 10.0),
        s,
    ));

    let voice_y = vol_y + AUDIO_VOL_CARD_H + AUDIO_CARD_GAP;
    let seg_w = (cw - 36.0) * 0.5;
    layout.vad_mode_rect = Some(snap_rect(
        Rect::new(cx + 16.0, voice_y + 34.0, seg_w, 32.0),
        s,
    ));
    layout.ptt_mode_rect = Some(snap_rect(
        Rect::new(cx + 20.0 + seg_w, voice_y + 34.0, seg_w, 32.0),
        s,
    ));
    match snapshot.settings.voice_mode {
        VoiceMode::Vad { .. } => {
            layout.vad_slider_rect = Some(snap_rect(
                Rect::new(cx + 16.0, voice_y + 98.0, cw - 32.0, 10.0),
                s,
            ));
        }
        VoiceMode::PushToTalk { .. } => {
            let ptt_w = measure_button_width(ts, "Назначить", None, ButtonStyle::Secondary, s)
                .max(measure_button_width(
                    ts,
                    "Нажмите...",
                    None,
                    ButtonStyle::Primary,
                    s,
                ))
                .max(120.0)
                .min((cw - 120.0).max(110.0));
            layout.ptt_capture_rect = Some(snap_rect(
                Rect::new(cx + cw - 16.0 - ptt_w, voice_y + 78.0, ptt_w, 32.0),
                s,
            ));
        }
    }

    let dup_warn_offset = if show_ptt_dup_warn {
        AUDIO_PTT_DUP_WARN_H
    } else {
        0.0
    };
    let ai_ns_y = voice_y + 124.0 + dup_warn_offset;
    let sw_x = cx + cw - 58.0;
    layout.toggle_ai_noise_suppression_rect =
        Some(snap_rect(Rect::new(sw_x, ai_ns_y, 42.0, 22.0), s));
    layout.toggle_ai_noise_suppression_row_rect = Some(snap_rect(
        Rect::new(cx + 12.0, ai_ns_y - 4.0, (cw - 24.0).max(120.0), 44.0),
        s,
    ));
    let btn_y = voice_y + 176.0 + dup_warn_offset;
    let mut mic_w = measure_button_width(
        ts,
        "Проверить микрофон",
        Some(Icon::Mic),
        ButtonStyle::Secondary,
        s,
    )
    .max(measure_button_width(
        ts,
        "Остановить тест",
        Some(Icon::Mic),
        ButtonStyle::Danger,
        s,
    ))
    .max(196.0);
    let mut cam_w = measure_button_width(
        ts,
        "Проверить камеру",
        Some(Icon::Video),
        ButtonStyle::Secondary,
        s,
    )
    .max(measure_button_width(
        ts,
        "Остановить превью",
        Some(Icon::Video),
        ButtonStyle::Danger,
        s,
    ))
    .max(188.0);
    let avail_row = (cw - 42.0).max(200.0);
    if mic_w + cam_w > avail_row {
        let ratio = avail_row / (mic_w + cam_w);
        mic_w = (mic_w * ratio).floor();
        cam_w = (avail_row - mic_w).max(80.0);
    }
    layout.mic_test_rect = Some(snap_rect(Rect::new(cx + 16.0, btn_y, mic_w, 34.0), s));
    layout.camera_preview_rect = Some(snap_rect(
        Rect::new(cx + 16.0 + mic_w + 10.0, btn_y, cam_w, 34.0),
        s,
    ));
    if snapshot.camera_preview_active {
        layout.camera_preview_frame_rect = Some(snap_rect(
            Rect::new(cx + 16.0, voice_y + 240.0 + dup_warn_offset, 192.0, 108.0),
            s,
        ));
    }
}

impl SettingsModalState {
    /// Handles active drag events for the VAD, mic gain, and master output sliders.
    /// Returns `true` when the event was consumed.
    pub(crate) fn handle_audio_slider_drag(
        &mut self,
        event: &UiInputEvent,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        if self.dragging_vad {
            match event {
                UiInputEvent::MouseMove { x_dp, .. } => {
                    if let Some(slider) = self.layout.vad_slider_rect {
                        let db = slider_x_to_vad_db(*x_dp, slider);
                        actions.push(UiAction::Core(CoreCommand::SetVadThreshold(db)));
                    }
                    return true;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    ..
                } => {
                    self.dragging_vad = false;
                    return true;
                }
                _ => {}
            }
        }
        if self.dragging_mic_gain {
            match event {
                UiInputEvent::MouseMove { x_dp, .. } => {
                    if let Some(slider) = self.layout.mic_gain_slider_rect {
                        let gain = slider_x_to_gain(*x_dp, slider);
                        actions.push(UiAction::Core(CoreCommand::SetMicGain(gain)));
                    }
                    return true;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    ..
                } => {
                    self.dragging_mic_gain = false;
                    return true;
                }
                _ => {}
            }
        }
        if self.dragging_master_output {
            match event {
                UiInputEvent::MouseMove { x_dp, .. } => {
                    if let Some(slider) = self.layout.master_output_slider_rect {
                        let gain = slider_x_to_gain(*x_dp, slider);
                        actions.push(UiAction::Core(CoreCommand::SetMasterOutputVolume(gain)));
                    }
                    return true;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    ..
                } => {
                    self.dragging_master_output = false;
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    pub(crate) fn handle_audio_video_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if self
            .layout
            .audio_viewport_rect
            .is_some_and(|vp| !rect_contains(vp, x, y))
        {
            return;
        }
        if self
            .layout
            .refresh_devices_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::RefreshDevices));
        } else if self
            .layout
            .audio_in_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_inputs.is_empty()
                || snapshot.settings.selected_audio_input.is_some())
        {
            self.open_dropdown = Some(DeviceDropdownKind::AudioInput);
        } else if self
            .layout
            .audio_out_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_outputs.is_empty()
                || snapshot.settings.selected_audio_output.is_some())
        {
            self.open_dropdown = Some(DeviceDropdownKind::AudioOutput);
        } else if self
            .layout
            .camera_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && !snapshot.cameras.is_empty()
        {
            self.open_dropdown = Some(DeviceDropdownKind::Camera);
        } else if let Some(slider) = self.layout.mic_gain_slider_rect
            && rect_contains(slider_hit_rect(slider), x, y)
        {
            self.dragging_mic_gain = true;
            let gain = slider_x_to_gain(x, slider);
            actions.push(UiAction::Core(CoreCommand::SetMicGain(gain)));
        } else if let Some(slider) = self.layout.master_output_slider_rect
            && rect_contains(slider_hit_rect(slider), x, y)
        {
            self.dragging_master_output = true;
            let gain = slider_x_to_gain(x, slider);
            actions.push(UiAction::Core(CoreCommand::SetMasterOutputVolume(gain)));
        } else if self
            .layout
            .vad_mode_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            self.hotkey_duplicate_warning = None;
            let db = snapshot
                .settings
                .vad_threshold
                .clamp(VAD_MIN_DB, VAD_MAX_DB);
            actions.push(UiAction::Core(CoreCommand::SetVoiceMode(VoiceMode::Vad {
                threshold_db: db,
            })));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                synced_settings_with_vad(&snapshot.settings, db),
            ))));
        } else if self
            .layout
            .ptt_mode_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            let mode = VoiceMode::PushToTalk { active: false };
            let mut next = snapshot.settings.clone();
            next.voice_mode = mode;
            actions.push(UiAction::Core(CoreCommand::SetVoiceMode(mode)));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                next,
            ))));
        } else if let Some(slider) = self.layout.vad_slider_rect
            && rect_contains(slider_hit_rect(slider), x, y)
        {
            self.dragging_vad = true;
            let db = slider_x_to_vad_db(x, slider);
            actions.push(UiAction::Core(CoreCommand::SetVadThreshold(db)));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                synced_settings_with_vad(&snapshot.settings, db),
            ))));
        } else if self
            .layout
            .ptt_capture_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            if self.capturing_hotkey == Some(GlobalHotkeyAction::PushToTalk) {
                self.capturing_hotkey = None;
                self.hotkey_duplicate_warning = None;
            } else {
                self.start_hotkey_capture(GlobalHotkeyAction::PushToTalk, actions);
            }
        } else if self
            .layout
            .toggle_ai_noise_suppression_rect
            .is_some_and(|r| rect_contains(r, x, y))
            || self
                .layout
                .toggle_ai_noise_suppression_row_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            let mut next = snapshot.settings.clone();
            next.ai_noise_suppression = !next.ai_noise_suppression;
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                next,
            ))));
        } else if self
            .layout
            .mic_test_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_inputs.is_empty() || snapshot.mic_test_active)
        {
            let next = !snapshot.mic_test_active;
            self.mic_test_requested = next;
            if next {
                self.mic_test_stop_sent = false;
            }
            actions.push(UiAction::Core(CoreCommand::SetMicTest(next)));
        } else if self
            .layout
            .camera_preview_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.cameras.is_empty() || snapshot.camera_preview_active)
        {
            let next = !snapshot.camera_preview_active;
            self.preview_requested = next;
            if next {
                self.preview_stop_sent = false;
            }
            actions.push(UiAction::Core(CoreCommand::SetCameraPreview(next)));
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
        let vp = self.layout.audio_viewport_rect.unwrap_or(rect);
        let scroll_y = self.audio_scroll.offset_dp(s);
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
        let vp_pointer = pointer.filter(|&(x, y)| !pointer_in_dropdown && rect_contains(vp, x, y));
        let bg_btn_state = |r: Rect, disabled: bool| {
            let hovered = !disabled && vp_pointer.is_some() && self.open && self.is_hovered(r);
            ButtonState {
                hovered,
                pressed: hovered && self.is_pressed(r),
                disabled,
            }
        };

        list.push_clip(vp);
        let mut top_y = rect.y - scroll_y;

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
            top_y += AUDIO_LIVEKIT_WARN_H;
        }

        // Card 1: Devices
        let dev_card = snap_rect(Rect::new(rect.x, top_y, rect.w, AUDIO_DEV_CARD_H), s);
        draw_card_with_fill(list, dev_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(dev_card.x + 16.0, s), snap_dp(dev_card.y + 12.0, s)),
            200.0,
            "УСТРОЙСТВА",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        if let Some(r) = self.layout.refresh_devices_rect {
            let hovered = vp_pointer.is_some() && self.open && self.is_hovered(r);
            let pressed = hovered && self.is_pressed(r);
            if hovered {
                apply_pointer_cursor(r, vp_pointer, false, cursor);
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
                let hovered = !disabled && vp_pointer.is_some() && self.open && self.is_hovered(r);
                let pressed = hovered && self.is_pressed(r);
                if hovered {
                    apply_pointer_cursor(r, vp_pointer, disabled, cursor);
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

        // Card 2: Mic gain & Master output volume sliders
        let vol_y = top_y + AUDIO_DEV_CARD_H + AUDIO_CARD_GAP;
        let vol_card = snap_rect(Rect::new(rect.x, vol_y, rect.w, AUDIO_VOL_CARD_H), s);
        draw_card_with_fill(list, vol_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(vol_card.x + 16.0, s), snap_dp(vol_card.y + 10.0, s)),
            200.0,
            "ГРОМКОСТЬ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        if let Some(slider) = self.layout.mic_gain_slider_rect {
            let hovered = self.dragging_mic_gain
                || (vp_pointer.is_some() && self.open && self.is_hovered(slider_hit_rect(slider)));
            if hovered {
                *cursor = UiCursor::Pointer;
            }
            draw_volume_slider(
                list,
                ts,
                VolumeSliderView {
                    label: "Громкость микрофона",
                    slider,
                    gain: snapshot.settings.mic_gain,
                    hovered,
                    scale: s,
                },
            );
        }
        if let Some(slider) = self.layout.master_output_slider_rect {
            let hovered = self.dragging_master_output
                || (vp_pointer.is_some() && self.open && self.is_hovered(slider_hit_rect(slider)));
            if hovered {
                *cursor = UiCursor::Pointer;
            }
            draw_volume_slider(
                list,
                ts,
                VolumeSliderView {
                    label: "Громкость вывода",
                    slider,
                    gain: snapshot.settings.master_output_volume,
                    hovered,
                    scale: s,
                },
            );
        }

        // Card 3: Voice transmission & tests
        let voice_y = vol_y + AUDIO_VOL_CARD_H + AUDIO_CARD_GAP;
        let is_vad = matches!(snapshot.settings.voice_mode, VoiceMode::Vad { .. });
        let dup_warn_offset = if !is_vad && self.hotkey_duplicate_warning.is_some() {
            AUDIO_PTT_DUP_WARN_H
        } else {
            0.0
        };
        let voice_h = if snapshot.camera_preview_active {
            AUDIO_VOICE_CARD_PREVIEW_H
        } else {
            AUDIO_VOICE_CARD_H
        } + dup_warn_offset;
        let voice_card = snap_rect(Rect::new(rect.x, voice_y, rect.w, voice_h), s);
        draw_card_with_fill(list, voice_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(voice_card.x + 16.0, s),
                snap_dp(voice_card.y + 12.0, s),
            ),
            220.0,
            "ПЕРЕДАЧА ГОЛОСА",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );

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
                (snap_dp(voice_card.x + 16.0, s), snap_dp(voice_y + 76.0, s)),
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
                snap_dp(voice_y + 76.0, s),
            );
            if let Some(slider) = self.layout.vad_slider_rect {
                let slider_hovered = self.dragging_vad
                    || (vp_pointer.is_some()
                        && self.open
                        && self.is_hovered(slider_hit_rect(slider)));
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
                (snap_dp(voice_card.x + 16.0, s), snap_dp(voice_y + 84.0, s)),
                voice_card.w - 160.0,
                &format!("Клавиша PTT: {}", ptt_binding_label(&snapshot.settings)),
                TextStyle::sans(13.0, palette::TEXT),
                s,
            );
            if let Some(r) = self.layout.ptt_capture_rect {
                let (lbl, st) = if self.is_capturing_ptt_key() {
                    ("Нажмите...", ButtonStyle::Primary)
                } else {
                    ("Назначить", ButtonStyle::Secondary)
                };
                let btn_st = bg_btn_state(r, false);
                apply_button_cursor(btn_st, cursor);
                draw_button(list, ts, icons, r, flat_btn(lbl, None, st, btn_st), s);
            }
            if let Some(warn) = self.hotkey_duplicate_warning.as_deref() {
                let warn_rect = snap_rect(
                    Rect::new(
                        voice_card.x + 16.0,
                        voice_y + 118.0,
                        (voice_card.w - 32.0).max(120.0),
                        34.0,
                    ),
                    s,
                );
                draw_card_with_fill(
                    list,
                    warn_rect,
                    8.0,
                    Color::hex(0x3B2B1A),
                    palette::WARNING,
                    s,
                );
                draw_text(
                    list,
                    ts,
                    (
                        snap_dp(warn_rect.x + 12.0, s),
                        snap_dp(warn_rect.y + 9.0, s),
                    ),
                    (warn_rect.w - 24.0).max(100.0),
                    warn,
                    TextStyle::sans(12.5, palette::WARNING).ellipsis(),
                    s,
                );
            }
        }

        list.rect(
            snap_rect(
                Rect::new(
                    voice_card.x + 16.0,
                    voice_y + 116.0 + dup_warn_offset,
                    (voice_card.w - 32.0).max(80.0),
                    1.0,
                ),
                s,
            ),
            palette::BORDER.with_alpha(0.6),
        );
        if let Some(sw) = self.layout.toggle_ai_noise_suppression_rect {
            let hit = self
                .layout
                .toggle_ai_noise_suppression_row_rect
                .unwrap_or(sw);
            let hovered =
                vp_pointer.is_some() && self.open && (self.is_hovered(sw) || self.is_hovered(hit));
            let pressed = hovered && (self.is_pressed(sw) || self.is_pressed(hit));
            if hovered {
                apply_pointer_cursor(hit, vp_pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: voice_card.x + 16.0,
                    sw,
                    label: "ИИ-шумоподавление (FastEnhancer)",
                    enabled: snapshot.settings.ai_noise_suppression,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
            draw_text(
                list,
                ts,
                (snap_dp(voice_card.x + 16.0, s), snap_dp(sw.y + 24.0, s)),
                (sw.x - (voice_card.x + 16.0) - 12.0).max(80.0),
                "Нейросетевое подавление шума (при выкл. — WebRTC Clean, 0 мс)",
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
                s,
            );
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

        draw_text(
            list,
            ts,
            (
                snap_dp(voice_card.x + 16.0, s),
                snap_dp(voice_y + 216.0 + dup_warn_offset, s),
            ),
            (voice_card.w - 32.0).max(80.0),
            "Самопрослушивание: ваш голос воспроизводится в выбранное устройство вывода",
            TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
            s,
        );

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

        list.pop_clip();
        self.audio_scroll.draw_scrollbar(list, vp, s);
        if self.audio_scroll.is_hovered() || self.audio_scroll.is_dragging() {
            *cursor = UiCursor::Pointer;
        }

        // Open device dropdown rendered outside clip so it overlays cleanly.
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
}

struct VolumeSliderView<'a> {
    label: &'a str,
    slider: Rect,
    gain: f32,
    hovered: bool,
    scale: f32,
}

fn draw_volume_slider(list: &mut DrawList, ts: &mut TextSystem, view: VolumeSliderView<'_>) {
    let VolumeSliderView {
        label,
        slider,
        gain,
        hovered,
        scale,
    } = view;
    let s = safe_scale(scale);
    let clamped = gain.clamp(0.0, 2.0);
    let pct = format!("{}%", (clamped * 100.0).round() as u32);
    let label_y = snap_dp(slider.y - 22.0, s);

    draw_text(
        list,
        ts,
        (snap_dp(slider.x, s), label_y),
        (slider.w - 50.0).max(60.0),
        label,
        TextStyle::sans(12.0, palette::TEXT_SECONDARY).ellipsis(),
        s,
    );
    let mut pct_p = Paragraph::new(Wrap::Words);
    pct_p.push(&pct, TextStyle::sans_bold(12.0, palette::TEXT));
    pct_p.layout(ts, 48.0, s);
    ts.draw_paragraph(
        list,
        &pct_p,
        snap_dp(slider.right() - pct_p.max_line_width_px() / s, s),
        label_y,
    );

    list.rounded_rect(slider, [5.0; 4], palette::CODE_BG);
    let mid_x = snap_dp(slider.x + slider.w * 0.5, s);
    list.rect(
        snap_rect(Rect::new(mid_x, slider.y - 2.0, 1.0, slider.h + 4.0), s),
        palette::TEXT_MUTED.with_alpha(0.45),
    );
    let frac = (clamped / 2.0).clamp(0.0, 1.0);
    let fill_w = (slider.w * frac).max(0.0);
    if fill_w > 0.0 {
        let fill_col = if hovered {
            palette::ACCENT_FOCUS
        } else {
            palette::ACCENT
        };
        list.rounded_rect(
            snap_rect(Rect::new(slider.x, slider.y, fill_w, slider.h), s),
            [5.0; 4],
            fill_col,
        );
    }
    let kx = round_px(slider.x + fill_w - 7.0, s) / s;
    let ky = round_px(slider.y + (slider.h - 14.0) * 0.5, s) / s;
    let knob_col = if hovered {
        palette::TEXT
    } else {
        Color::hex(0xE4E6F0)
    };
    list.rounded_rect(
        snap_rect(Rect::new(kx, ky, 14.0, 14.0), s),
        [7.0; 4],
        knob_col,
    );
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
        (snap_dp(rect.x, s), snap_dp(rect.y - 16.0, s)),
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

fn slider_hit_rect(slider: Rect) -> Rect {
    Rect::new(
        slider.x - 6.0,
        slider.y - 10.0,
        slider.w + 12.0,
        slider.h + 20.0,
    )
}

fn slider_x_to_vad_db(x_dp: f32, slider: Rect) -> f32 {
    if slider.w <= 0.0 || !x_dp.is_finite() {
        return -42.0;
    }
    let frac = ((x_dp - slider.x) / slider.w).clamp(0.0, 1.0);
    (VAD_MIN_DB + frac * (VAD_MAX_DB - VAD_MIN_DB)).round()
}

pub(crate) fn resolve_audio_device_label(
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
