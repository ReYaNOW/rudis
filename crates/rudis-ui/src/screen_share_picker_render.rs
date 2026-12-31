//! Rendering helpers for [`ScreenSharePickerModal`].

use rudis_core::traits::{
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenSourceInfo,
};
use rudis_core::ui_contract::AppStateSnapshot;
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::Viewport;
use crate::screen_share_picker::{
    AudioMenuOption, FOOTER_H, HEADER_H, HINT_H, LABEL_H, MODAL_PAD_X, PickerTarget,
    ScreenSharePickerLayout, ScreenSharePickerModal, ScreenSharePickerMode, ScreenSourceTab,
    find_portal_source, srect,
};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, draw_card_with_fill, safe_scale, snap_dp,
};

impl ScreenSharePickerModal {
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        vp: Viewport,
    ) {
        if !self.is_open() {
            return;
        }
        let scale = safe_scale(vp.scale);
        self.compute_layout(snapshot, vp);
        let layout = self.layout.clone();

        list.rect(
            Rect::new(0.0, 0.0, vp.width_dp(), vp.height_dp()),
            Color::hex(0x0B0C10).with_alpha(0.62),
        );
        draw_card_with_fill(
            list,
            layout.card_rect,
            12.0,
            palette::BG,
            palette::BORDER,
            scale,
        );

        self.render_header(list, ts, icons, &layout, scale);
        if self.mode == Some(ScreenSharePickerMode::Start) {
            if let Some(portal) = find_portal_source(snapshot) {
                self.render_portal_card(list, ts, icons, portal, &layout, scale);
            } else {
                self.render_source_picker(list, ts, icons, snapshot, &layout, scale);
            }
        }
        self.render_quality_section(list, ts, &layout, scale);
        self.render_audio_section(list, ts, icons, snapshot, &layout, scale);
        self.render_footer(list, ts, icons, snapshot, &layout, scale);
        if self.audio_dropdown_open {
            self.render_audio_dropdown_menu(list, ts, icons, snapshot, &layout, scale);
        }
    }

    fn render_header(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        let title = match self.mode {
            Some(ScreenSharePickerMode::Update) => "Настройки эфира",
            _ => "Демонстрация экрана",
        };
        let icon_r = srect(
            l.card_rect.x + MODAL_PAD_X,
            l.card_rect.y + (HEADER_H - 18.0) * 0.5,
            18.0,
            18.0,
            s,
        );
        ts.draw_icon(list, icons, Icon::Monitor, icon_r, palette::ACCENT_FOCUS);
        let tx = snap_dp(icon_r.right() + 10.0, s);
        draw_text_vcenter(
            list,
            ts,
            title,
            TextStyle::sans_bold(16.0, palette::TEXT),
            Rect::new(
                tx,
                l.card_rect.y,
                (l.close_rect.x - tx - 8.0).max(60.0),
                HEADER_H,
            ),
            s,
        );
        let hov = self.hovered == Some(PickerTarget::Close);
        let prs = self.pressed == Some(PickerTarget::Close);
        draw_icon_pill(
            list,
            ts,
            icons,
            l.close_rect,
            Icon::Close,
            IconPillStyle {
                hovered: hov,
                pressed: prs,
                color: if hov || prs {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
        list.rect(
            srect(
                l.card_rect.x,
                l.card_rect.y + HEADER_H - 1.0,
                l.card_rect.w,
                1.0,
                s,
            ),
            palette::BORDER,
        );
    }

    fn render_portal_card(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        portal: &ScreenSourceInfo,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_card_with_fill(
            list,
            l.portal_card_rect,
            8.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );
        let icon_r = srect(
            l.portal_card_rect.x + 14.0,
            l.portal_card_rect.y + 16.0,
            20.0,
            20.0,
            s,
        );
        ts.draw_icon(list, icons, Icon::Monitor, icon_r, palette::ACCENT_FOCUS);
        let tx = snap_dp(icon_r.right() + 12.0, s);
        let tw = (l.refresh_sources_rect.x - tx - 10.0).max(120.0);
        let heading = if portal.title.trim().is_empty() {
            "Системный выбор Wayland"
        } else {
            portal.title.as_str()
        };
        draw_text_at(
            list,
            ts,
            heading,
            TextStyle::sans_bold(13.5, palette::TEXT),
            Rect::new(tx, l.portal_card_rect.y + 12.0, tw, 20.0),
            s,
        );
        draw_text_at(
            list,
            ts,
            "Окно или экран выбираются в системном диалоге Wayland после нажатия «Начать эфир».",
            TextStyle::sans(12.0, palette::TEXT_SECONDARY),
            Rect::new(tx, l.portal_card_rect.y + 34.0, tw, 40.0),
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.refresh_sources_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::RefreshSources, false),
            },
            s,
        );
    }

    fn render_source_picker(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_segment_button(
            list,
            ts,
            l.tab_windows_rect,
            "Окна",
            self.active_tab == ScreenSourceTab::Windows,
            self.hovered == Some(PickerTarget::TabWindows),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.tab_monitors_rect,
            "Экраны",
            self.active_tab == ScreenSourceTab::Monitors,
            self.hovered == Some(PickerTarget::TabMonitors),
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.refresh_sources_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::RefreshSources, false),
            },
            s,
        );
        draw_card_with_fill(
            list,
            l.source_list_rect,
            8.0,
            palette::CODE_BG,
            palette::BORDER,
            s,
        );

        let sources = self.filtered_sources(snapshot);
        if sources.is_empty() {
            let msg = match self.active_tab {
                ScreenSourceTab::Windows => "Нет доступных окон. Нажмите «Обновить».",
                ScreenSourceTab::Monitors => "Нет доступных экранов. Нажмите «Обновить».",
            };
            let inner_clip = Rect::new(
                l.source_list_rect.x + 8.0,
                l.source_list_rect.y + 8.0,
                (l.source_list_rect.w - 16.0).max(0.0),
                (l.source_list_rect.h - 16.0).max(0.0),
            );
            let err_msg = snapshot
                .status_banner
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty());

            list.push_clip(inner_clip);
            if let Some(err_msg) = err_msg {
                let max_w = (l.source_list_rect.w - 32.0).max(80.0);
                let title_para = layout_para(
                    ts,
                    msg,
                    TextStyle::sans(13.0, palette::TEXT_MUTED),
                    max_w,
                    s,
                );
                let err_para =
                    layout_para(ts, err_msg, TextStyle::sans(12.5, palette::ERROR), max_w, s);
                let gap = 8.0;
                let title_h = title_para.height_px() as f32 / s;
                let err_h = err_para.height_px() as f32 / s;
                let total_h = title_h + gap + err_h;
                let start_y = snap_dp(
                    (l.source_list_rect.y + (l.source_list_rect.h - total_h) * 0.5)
                        .max(l.source_list_rect.y + 12.0),
                    s,
                );
                let title_x = snap_dp(
                    (l.source_list_rect.x
                        + (l.source_list_rect.w - para_width_dp(&title_para, s)) * 0.5)
                        .max(l.source_list_rect.x + 16.0),
                    s,
                );
                let err_x = snap_dp(
                    (l.source_list_rect.x
                        + (l.source_list_rect.w - para_width_dp(&err_para, s)) * 0.5)
                        .max(l.source_list_rect.x + 16.0),
                    s,
                );
                let err_y = snap_dp(start_y + title_h + gap, s);
                ts.draw_paragraph(list, &title_para, title_x, start_y);
                ts.draw_paragraph(list, &err_para, err_x, err_y);
            } else {
                let para = layout_para(
                    ts,
                    msg,
                    TextStyle::sans(13.0, palette::TEXT_MUTED),
                    (l.source_list_rect.w - 24.0).max(80.0),
                    s,
                );
                let tx = snap_dp(
                    l.source_list_rect.x + (l.source_list_rect.w - para_width_dp(&para, s)) * 0.5,
                    s,
                );
                let ty = snap_dp(
                    l.source_list_rect.y
                        + (l.source_list_rect.h - para.height_px() as f32 / s) * 0.5,
                    s,
                );
                ts.draw_paragraph(list, &para, tx, ty);
            }
            list.pop_clip();
            return;
        }

        list.push_clip(l.source_list_rect);
        for (idx, src) in sources.iter().enumerate() {
            let Some((_, row_r)) = l.source_rows.get(idx) else {
                continue;
            };
            if row_r.bottom() < l.source_list_rect.y || row_r.y > l.source_list_rect.bottom() {
                continue;
            }
            let selected = self.selected_source_id.as_deref() == Some(src.id.as_str());
            let fill = if selected {
                palette::ACCENT.with_alpha(0.28)
            } else if self.hovered == Some(PickerTarget::SourceRow(idx)) {
                palette::SURFACE
            } else {
                palette::SURFACE.with_alpha(0.55)
            };
            list.rounded_rect(*row_r, [6.0; 4], fill);
            if selected {
                list.rounded_rect_border(*row_r, [6.0; 4], 1.0, palette::ACCENT_FOCUS);
            }

            let meta = if src.width > 0 && src.height > 0 {
                format!("{}×{}", src.width, src.height)
            } else if src.is_primary {
                "Основной".to_string()
            } else {
                String::new()
            };
            let meta_w = if meta.is_empty() { 0.0 } else { 80.0 };
            let title_w = (row_r.w - 20.0 - meta_w).max(60.0);
            let sub = src
                .app_name
                .as_deref()
                .filter(|v| !v.is_empty())
                .or(src.is_primary.then_some("Основной экран"));
            if let Some(sub_txt) = sub {
                draw_text_at(
                    list,
                    ts,
                    &src.title,
                    TextStyle::sans(13.0, palette::TEXT),
                    Rect::new(row_r.x + 10.0, row_r.y + 5.0, title_w, 18.0),
                    s,
                );
                draw_text_at(
                    list,
                    ts,
                    sub_txt,
                    TextStyle::sans(11.0, palette::TEXT_MUTED),
                    Rect::new(row_r.x + 10.0, row_r.y + 22.0, title_w, 16.0),
                    s,
                );
            } else {
                draw_text_vcenter(
                    list,
                    ts,
                    &src.title,
                    TextStyle::sans(13.0, palette::TEXT),
                    Rect::new(row_r.x + 10.0, row_r.y, title_w, row_r.h),
                    s,
                );
            }
            if !meta.is_empty() {
                let mp = layout_para(
                    ts,
                    &meta,
                    TextStyle::sans(11.5, palette::TEXT_SECONDARY),
                    meta_w,
                    s,
                );
                let mx = snap_dp(row_r.right() - 10.0 - para_width_dp(&mp, s), s);
                let my = snap_dp(row_r.y + (row_r.h - mp.height_px() as f32 / s) * 0.5, s);
                ts.draw_paragraph(list, &mp, mx, my);
            }
        }
        list.pop_clip();
    }

    fn render_quality_section(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_section_label(
            list,
            ts,
            "Разрешение",
            l.res_720_rect.x,
            l.res_720_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.res_720_rect,
            "720p",
            self.resolution == ScreenResolution::P720,
            self.hovered == Some(PickerTarget::Res720),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.res_1080_rect,
            "1080p",
            self.resolution == ScreenResolution::P1080,
            self.hovered == Some(PickerTarget::Res1080),
            s,
        );

        draw_section_label(
            list,
            ts,
            "Частота кадров",
            l.fps_30_rect.x,
            l.fps_30_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.fps_30_rect,
            "30 FPS",
            self.fps == ScreenFrameRate::Fps30,
            self.hovered == Some(PickerTarget::Fps30),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.fps_60_rect,
            "60 FPS",
            self.fps == ScreenFrameRate::Fps60,
            self.hovered == Some(PickerTarget::Fps60),
            s,
        );

        draw_section_label(
            list,
            ts,
            "Тип контента",
            l.content_smooth_rect.x,
            l.content_smooth_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.content_smooth_rect,
            "Плавность (игры)",
            self.content_type == ScreenContentType::Smoothness,
            self.hovered == Some(PickerTarget::ContentSmooth),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.content_clarity_rect,
            "Чёткость (текст)",
            self.content_type == ScreenContentType::Clarity,
            self.hovered == Some(PickerTarget::ContentClarity),
            s,
        );

        let hint = match self.content_type {
            ScreenContentType::Smoothness => {
                "Приоритет стабильного FPS в играх и динамичном видео."
            }
            ScreenContentType::Clarity => "Приоритет чёткости текста, кода и интерфейса.",
        };
        draw_text_at(
            list,
            ts,
            hint,
            TextStyle::sans(11.5, palette::TEXT_MUTED),
            Rect::new(
                l.content_smooth_rect.x,
                l.content_smooth_rect.bottom() + 6.0,
                (l.card_rect.w - MODAL_PAD_X * 2.0).max(120.0),
                HINT_H,
            ),
            s,
        );
    }

    fn render_audio_section(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_section_label(
            list,
            ts,
            "Источник звука",
            l.audio_dropdown_rect.x,
            l.audio_dropdown_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.audio_refresh_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Ghost,
                state: self.btn_state(PickerTarget::AudioRefresh, false),
            },
            s,
        );

        let dd = l.audio_dropdown_rect;
        let fill = if self.audio_dropdown_open || self.hovered == Some(PickerTarget::AudioDropdown)
        {
            palette::SURFACE
        } else {
            palette::CODE_BG
        };
        list.rounded_rect(dd, [6.0; 4], fill);
        list.rounded_rect_border(
            dd,
            [6.0; 4],
            1.0,
            if self.audio_dropdown_open {
                palette::ACCENT_FOCUS
            } else {
                palette::BORDER
            },
        );
        let vol_r = srect(dd.x + 10.0, dd.y + (dd.h - 15.0) * 0.5, 15.0, 15.0, s);
        ts.draw_icon(list, icons, Icon::Volume, vol_r, palette::TEXT_SECONDARY);
        let label = format_audio_mode_label(&self.audio_mode, snapshot);
        draw_text_vcenter(
            list,
            ts,
            &label,
            TextStyle::sans(13.0, palette::TEXT),
            Rect::new(vol_r.right() + 8.0, dd.y, (dd.w - 54.0).max(60.0), dd.h),
            s,
        );
        let chev_r = srect(dd.right() - 24.0, dd.y + (dd.h - 14.0) * 0.5, 14.0, 14.0, s);
        ts.draw_icon(list, icons, Icon::Chevd, chev_r, palette::TEXT_SECONDARY);

        if self.echo_warning_visible() && l.echo_warning_rect.h > 0.0 {
            let warn = l.echo_warning_rect;
            list.rounded_rect(warn, [6.0; 4], palette::WARNING.with_alpha(0.16));
            list.rounded_rect_border(warn, [6.0; 4], 1.0, palette::WARNING.with_alpha(0.55));
            let alert_r = srect(warn.x + 10.0, warn.y + (warn.h - 15.0) * 0.5, 15.0, 15.0, s);
            ts.draw_icon(list, icons, Icon::Alert, alert_r, palette::WARNING);
            draw_text_vcenter(
                list,
                ts,
                "Общий звук системы на Linux может создавать эхо (включает голоса собеседников).",
                TextStyle::sans(11.5, palette::WARNING),
                Rect::new(
                    alert_r.right() + 8.0,
                    warn.y,
                    (warn.w - 38.0).max(80.0),
                    warn.h,
                ),
                s,
            );
        }
    }

    fn render_audio_dropdown_menu(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_card_with_fill(
            list,
            l.audio_menu_rect,
            8.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );
        for (idx, item) in l.audio_menu_items.iter().enumerate() {
            let active = self.is_audio_menu_option_active(item.kind, snapshot);
            if active {
                list.rounded_rect(item.rect, [5.0; 4], palette::ACCENT.with_alpha(0.24));
            } else if self.hovered == Some(PickerTarget::AudioMenuItem(idx)) && !item.disabled {
                list.rounded_rect(item.rect, [5.0; 4], palette::BORDER.with_alpha(0.5));
            }
            let color = if item.disabled {
                palette::TEXT_MUTED
            } else {
                palette::TEXT
            };
            let label = match item.kind {
                AudioMenuOption::WindowApp if item.disabled => {
                    if snapshot.screen_audio_sources.is_empty() {
                        "Звук приложения (выберите окно)".to_string()
                    } else {
                        "Звук приложения (выберите поток ниже)".to_string()
                    }
                }
                AudioMenuOption::WindowApp => "Звук приложения".to_string(),
                AudioMenuOption::System if !self.system_audio_excludes_self => {
                    "Весь звук системы (возможно эхо)".to_string()
                }
                AudioMenuOption::System => "Весь звук системы".to_string(),
                AudioMenuOption::None => "Без звука".to_string(),
                AudioMenuOption::AppStream(sidx) => snapshot
                    .screen_audio_sources
                    .get(sidx)
                    .map(|src| format!("Поток: {}", src.label))
                    .unwrap_or_else(|| "Аудиопоток".to_string()),
            };
            draw_text_vcenter(
                list,
                ts,
                &label,
                TextStyle::sans(12.5, color),
                Rect::new(
                    item.rect.x + 10.0,
                    item.rect.y,
                    (item.rect.w - 34.0).max(60.0),
                    item.rect.h,
                ),
                s,
            );
            if active {
                let chk = srect(
                    item.rect.right() - 22.0,
                    item.rect.y + (item.rect.h - 14.0) * 0.5,
                    14.0,
                    14.0,
                    s,
                );
                ts.draw_icon(list, icons, Icon::Check, chk, palette::ACCENT_FOCUS);
            }
        }
    }

    fn render_footer(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        list.rect(
            srect(
                l.card_rect.x,
                l.card_rect.bottom() - FOOTER_H,
                l.card_rect.w,
                1.0,
                s,
            ),
            palette::BORDER,
        );
        let submit_label = match self.mode {
            Some(ScreenSharePickerMode::Update) => "Применить",
            _ => "Начать эфир",
        };
        draw_button(
            list,
            ts,
            icons,
            l.cancel_rect,
            Button {
                label: "Отмена",
                icon: None,
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::Cancel, false),
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.submit_rect,
            Button {
                label: submit_label,
                icon: None,
                style: ButtonStyle::Primary,
                state: self.btn_state(PickerTarget::Submit, !self.can_submit(snapshot)),
            },
            s,
        );
    }

    fn btn_state(&self, target: PickerTarget, disabled: bool) -> ButtonState {
        ButtonState {
            hovered: !disabled && self.hovered == Some(target),
            pressed: !disabled && self.pressed == Some(target),
            disabled,
        }
    }

    fn is_audio_menu_option_active(
        &self,
        option: AudioMenuOption,
        snapshot: &AppStateSnapshot,
    ) -> bool {
        match (option, &self.audio_mode) {
            (AudioMenuOption::None, ScreenAudioMode::None)
            | (AudioMenuOption::System, ScreenAudioMode::System) => true,
            (
                AudioMenuOption::AppStream(idx),
                ScreenAudioMode::Application { stream_id, pid, .. },
            ) => snapshot.screen_audio_sources.get(idx).is_some_and(|s| {
                let target_sid = s.stream_id.as_deref().unwrap_or(s.id.as_str());
                stream_id.as_deref() == Some(target_sid)
                    || (stream_id.is_none() && pid.is_some() && pid == &s.pid)
            }),
            (AudioMenuOption::WindowApp, ScreenAudioMode::Application { .. }) => {
                !self.is_app_audio_option_disabled(snapshot)
            }
            _ => false,
        }
    }
}

fn format_audio_mode_label(mode: &ScreenAudioMode, _snapshot: &AppStateSnapshot) -> String {
    match mode {
        ScreenAudioMode::None => "Без звука".to_string(),
        ScreenAudioMode::System => "Весь звук системы".to_string(),
        ScreenAudioMode::Application { label, .. } => match label.as_deref() {
            Some(name) if !name.is_empty() => format!("Звук приложения ({name})"),
            _ => "Звук приложения".to_string(),
        },
    }
}

fn layout_para(
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    max_w: f32,
    scale: f32,
) -> Paragraph {
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, style);
    para.layout(ts, max_w, scale);
    para
}

fn para_width_dp(para: &Paragraph, scale: f32) -> f32 {
    para.lines().iter().map(|l| l.width).fold(0.0_f32, f32::max) / scale
}

fn draw_text_at(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    bounds: Rect,
    scale: f32,
) {
    let para = layout_para(ts, text, style, bounds.w, scale);
    ts.draw_paragraph(
        list,
        &para,
        snap_dp(bounds.x, scale),
        snap_dp(bounds.y, scale),
    );
}

fn draw_text_vcenter(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    bounds: Rect,
    scale: f32,
) {
    let para = layout_para(ts, text, style, bounds.w, scale);
    let ph = para.height_px() as f32 / scale;
    ts.draw_paragraph(
        list,
        &para,
        snap_dp(bounds.x, scale),
        snap_dp(bounds.y + (bounds.h - ph) * 0.5, scale),
    );
}

fn draw_section_label(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    x: f32,
    y: f32,
    s: f32,
) {
    draw_text_at(
        list,
        ts,
        text,
        TextStyle::sans_bold(12.0, palette::TEXT_SECONDARY),
        Rect::new(x, y, 320.0, LABEL_H),
        s,
    );
}

fn draw_segment_button(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    scale: f32,
) {
    let fill = if active {
        palette::ACCENT
    } else if hovered {
        palette::SURFACE
    } else {
        palette::CODE_BG
    };
    list.rounded_rect(rect, [6.0; 4], fill);
    if !active {
        list.rounded_rect_border(rect, [6.0; 4], 1.0, palette::BORDER);
    }
    let color = if active {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let para = layout_para(
        ts,
        label,
        TextStyle::sans(12.5, color),
        (rect.w - 12.0).max(20.0),
        scale,
    );
    let tx = snap_dp(rect.x + (rect.w - para_width_dp(&para, scale)) * 0.5, scale);
    let ty = snap_dp(
        rect.y + (rect.h - para.height_px() as f32 / scale) * 0.5,
        scale,
    );
    ts.draw_paragraph(list, &para, tx, ty);
}
