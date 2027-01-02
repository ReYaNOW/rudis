//! "Сеть" tab layout, input handling, and rendering for [`SettingsModalState`]:
//! - 3-position network mode selector (`Авто` / `Обычный` / `12–15 КБ/с`)
//! - Hardware H.264 (MFT) disable toggle for screen sharing

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Rect, palette};
use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};
use rudis_text::{TextStyle, TextSystem};

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::settings_modal::{SettingsModalLayout, SettingsModalState};
use crate::settings_tabs::{ToggleRowView, draw_toggle_row, flat_btn};
use crate::widgets::{
    ButtonState, ButtonStyle, apply_button_cursor, apply_pointer_cursor, draw_button,
    draw_card_with_fill, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{UiAction, UiCursor};

const MODE_CARD_H: f32 = 164.0;
const CARD_GAP: f32 = 14.0;
const ENCODER_CARD_H: f32 = 124.0;

pub(crate) fn compute_network_layout(
    layout: &mut SettingsModalLayout,
    area: Rect,
    _ts: &mut TextSystem,
    scale: f32,
) {
    let s = safe_scale(scale);
    let (cx, cy, cw) = (area.x, area.y, area.w);

    let gap = 8.0;
    let inner_w = (cw - 32.0).max(252.0);
    let seg_w = ((inner_w - gap * 2.0) / 3.0).floor().max(80.0);
    let seg_y = snap_dp(cy + 82.0, s);
    let seg_h = 34.0;
    let x0 = snap_dp(cx + 16.0, s);
    let x1 = snap_dp(x0 + seg_w + gap, s);
    let x2 = snap_dp(x1 + seg_w + gap, s);
    let last_w = (cx + cw - 16.0 - x2).max(seg_w);

    layout.network_mode_auto_rect = Some(snap_rect(Rect::new(x0, seg_y, seg_w, seg_h), s));
    layout.network_mode_normal_rect = Some(snap_rect(Rect::new(x1, seg_y, seg_w, seg_h), s));
    layout.network_mode_lowbw_rect = Some(snap_rect(Rect::new(x2, seg_y, last_w, seg_h), s));

    let enc_y = snap_dp(cy + MODE_CARD_H + CARD_GAP, s);
    let sw_x = snap_dp(cx + cw - 58.0, s);
    let sw_y = snap_dp(enc_y + 42.0, s);
    layout.toggle_hw_h264_disabled_rect = Some(snap_rect(Rect::new(sw_x, sw_y, 42.0, 22.0), s));
    layout.toggle_hw_h264_disabled_row_rect = Some(snap_rect(
        Rect::new(cx + 12.0, sw_y - 4.0, (cw - 24.0).max(160.0), 68.0),
        s,
    ));
}

impl SettingsModalState {
    pub(crate) fn handle_network_click(
        &self,
        x_dp: f32,
        y_dp: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        let mode_hits = [
            (
                self.layout.network_mode_auto_rect,
                NetworkModePreference::Auto,
            ),
            (
                self.layout.network_mode_normal_rect,
                NetworkModePreference::Normal,
            ),
            (
                self.layout.network_mode_lowbw_rect,
                NetworkModePreference::LowBandwidth,
            ),
        ];
        for (rect_opt, pref) in mode_hits {
            if rect_opt.is_some_and(|r| rect_contains(r, x_dp, y_dp)) {
                actions.push(UiAction::Core(CoreCommand::SetNetworkModePreference(pref)));
                return;
            }
        }
        let hit_hw_toggle = self
            .layout
            .toggle_hw_h264_disabled_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
            || self
                .layout
                .toggle_hw_h264_disabled_row_rect
                .is_some_and(|r| rect_contains(r, x_dp, y_dp));
        if hit_hw_toggle {
            actions.push(UiAction::Core(CoreCommand::SetHwH264Disabled(
                !snapshot.hw_h264_disabled,
            )));
        }
    }

    pub(crate) fn render_network_tab(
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

        let mode_card = snap_rect(Rect::new(rect.x, rect.y, rect.w, MODE_CARD_H), s);
        draw_card_with_fill(list, mode_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(mode_card.x + 16.0, s),
                snap_dp(mode_card.y + 14.0, s),
            ),
            (mode_card.w - 32.0).max(120.0),
            "РЕЖИМ СЕТИ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        draw_text(
            list,
            ts,
            (
                snap_dp(mode_card.x + 16.0, s),
                snap_dp(mode_card.y + 36.0, s),
            ),
            (mode_card.w - 32.0).max(120.0),
            "Подстраивает голос, видео и загрузку медиа под канал. В режиме 12–15 КБ/с приоритет у голоса и текста.",
            TextStyle::sans(12.0, palette::TEXT_SECONDARY),
            s,
        );

        let mode_buttons = [
            (
                self.layout.network_mode_auto_rect,
                NetworkModePreference::Auto,
                "Авто",
            ),
            (
                self.layout.network_mode_normal_rect,
                NetworkModePreference::Normal,
                "Обычный",
            ),
            (
                self.layout.network_mode_lowbw_rect,
                NetworkModePreference::LowBandwidth,
                "12–15 КБ/с",
            ),
        ];
        for (rect_opt, pref, label) in mode_buttons {
            if let Some(btn_r) = rect_opt {
                let active = snapshot.network_mode_pref == pref;
                let hovered = self.open && self.is_hovered(btn_r);
                let pressed = hovered && self.is_pressed(btn_r);
                let state = ButtonState {
                    hovered,
                    pressed,
                    disabled: false,
                };
                if hovered {
                    apply_button_cursor(state, cursor);
                }
                let style = if active {
                    ButtonStyle::Primary
                } else {
                    ButtonStyle::Secondary
                };
                draw_button(
                    list,
                    ts,
                    icons,
                    btn_r,
                    flat_btn(label, None, style, state),
                    s,
                );
            }
        }

        let (status_text, status_color) = match snapshot.effective_network_mode {
            EffectiveNetworkMode::Survival => (
                "Текущий режим: 12–15 КБ/с (режим выживания)",
                palette::WARNING,
            ),
            EffectiveNetworkMode::Normal => ("Текущий режим: Обычный", palette::TEXT_SECONDARY),
        };
        draw_text(
            list,
            ts,
            (
                snap_dp(mode_card.x + 16.0, s),
                snap_dp(mode_card.y + 128.0, s),
            ),
            (mode_card.w - 32.0).max(120.0),
            status_text,
            TextStyle::sans(12.0, status_color),
            s,
        );

        let enc_y = snap_dp(rect.y + MODE_CARD_H + CARD_GAP, s);
        let enc_card = snap_rect(Rect::new(rect.x, enc_y, rect.w, ENCODER_CARD_H), s);
        draw_card_with_fill(list, enc_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (snap_dp(enc_card.x + 16.0, s), snap_dp(enc_card.y + 14.0, s)),
            (enc_card.w - 32.0).max(120.0),
            "ВИДЕО И КОДИРОВАНИЕ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );
        if let Some(sw) = self.layout.toggle_hw_h264_disabled_rect {
            let hit = self.layout.toggle_hw_h264_disabled_row_rect.unwrap_or(sw);
            let hovered = self.open && (self.is_hovered(sw) || self.is_hovered(hit));
            let pressed = hovered && (self.is_pressed(sw) || self.is_pressed(hit));
            if hovered {
                apply_pointer_cursor(hit, pointer, false, cursor);
            }
            draw_toggle_row(
                list,
                ts,
                ToggleRowView {
                    label_x: enc_card.x + 16.0,
                    sw,
                    label: "Отключить аппаратный H.264 (MFT)",
                    enabled: snapshot.hw_h264_disabled,
                    hovered,
                    pressed,
                    scale: s,
                },
            );
            draw_text(
                list,
                ts,
                (snap_dp(enc_card.x + 16.0, s), snap_dp(sw.y + 24.0, s)),
                (sw.x - (enc_card.x + 16.0) - 12.0).max(80.0),
                "Использовать программный кодек для демонстрации экрана при проблемах с GPU",
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
                s,
            );
            draw_text(
                list,
                ts,
                (snap_dp(enc_card.x + 16.0, s), snap_dp(sw.y + 44.0, s)),
                (enc_card.w - 32.0).max(120.0),
                "Применится со следующего запуска демки или звонка",
                TextStyle::sans(11.5, palette::TEXT_MUTED),
                s,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::Utc;
    use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
    use rudis_draw::DrawList;
    use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, UserDto, UserKind};
    use rudis_text::{IconRasterizer, TextSystem};
    use uuid::Uuid;

    use crate::avatar_cache::AvatarTextureCache;
    use crate::call_panel::{CallRenderCtx, VideoTexturePool};
    use crate::settings_modal::{SettingsModalState, SettingsTab};
    use crate::{ElementState, Modifiers, MouseButtonKind, UiAction, UiInputEvent, Viewport};

    fn click_center(
        modal: &mut SettingsModalState,
        snap: &AppStateSnapshot,
        ts: &mut TextSystem,
        vp: Viewport,
        rect: rudis_draw::Rect,
    ) -> Vec<UiAction> {
        let cx = rect.x + rect.w * 0.5;
        let cy = rect.y + rect.h * 0.5;
        let mut actions = modal.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: cx,
                y_dp: cy,
                modifiers: Modifiers::default(),
            },
            snap,
            ts,
            vp,
        );
        actions.extend(modal.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp: cx,
                y_dp: cy,
                modifiers: Modifiers::default(),
            },
            snap,
            ts,
            vp,
        ));
        actions
    }

    #[test]
    fn settings_network_mode_selector_emits_set_network_mode_preference() {
        let mut ts = TextSystem::without_fallback();
        let vp = Viewport::new(2560, 1440, 1.333);
        let mut icons = IconRasterizer::new(vp.scale);
        let mut avatars = AvatarTextureCache::new();
        let mut video_textures = VideoTexturePool::new();
        let video_frames = HashMap::new();
        let mut snap = AppStateSnapshot {
            me: Some(UserDto {
                id: Uuid::from_u128(0x01),
                username: Some("admin".to_string()),
                display_name: "Admin".to_string(),
                kind: UserKind::Registered,
                is_admin: true,
                disabled_at: None,
                created_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            }),
            network_mode_pref: NetworkModePreference::Auto,
            effective_network_mode: EffectiveNetworkMode::Normal,
            hw_h264_disabled: false,
            ..AppStateSnapshot::default()
        };

        let mut modal = SettingsModalState::new();
        modal.open_on_tab(SettingsTab::Network, &snap);

        let mut list = DrawList::new();
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        let mut ctx = CallRenderCtx {
            list: &mut list,
            ts: &mut ts,
            icons: &mut icons,
            video_frames: &video_frames,
            video_textures: &mut video_textures,
            avatars: &mut avatars,
        };
        modal.render(&mut ctx, &snap, vp);

        let layout = modal.layout().clone();
        // Verify all 7 tabs are present for admin and fit cleanly inside the modal card without overlap.
        assert_eq!(layout.nav_tabs.len(), 7);
        assert!(
            layout
                .nav_tabs
                .iter()
                .any(|(t, _)| *t == SettingsTab::Network)
        );
        for pair in layout.nav_tabs.windows(2) {
            let (_, a) = pair[0];
            let (_, b) = pair[1];
            assert!(
                a.bottom() <= b.y,
                "nav tab overlap: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
            assert!(a.bottom() <= layout.card_rect.bottom());
            assert!(b.bottom() <= layout.card_rect.bottom());
        }

        let auto_r = layout.network_mode_auto_rect.expect("auto rect");
        let normal_r = layout.network_mode_normal_rect.expect("normal rect");
        let lowbw_r = layout.network_mode_lowbw_rect.expect("lowbw rect");
        assert!(auto_r.right() <= normal_r.x);
        assert!(normal_r.right() <= lowbw_r.x);

        let actions = click_center(&mut modal, &snap, &mut ts, vp, lowbw_r);
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::SetNetworkModePreference(
                NetworkModePreference::LowBandwidth
            )))
        );

        let actions = click_center(&mut modal, &snap, &mut ts, vp, normal_r);
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::SetNetworkModePreference(
                NetworkModePreference::Normal
            )))
        );

        let actions = click_center(&mut modal, &snap, &mut ts, vp, auto_r);
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::SetNetworkModePreference(
                NetworkModePreference::Auto
            )))
        );

        let hw_r = layout.toggle_hw_h264_disabled_rect.expect("hw h264 toggle");
        let actions = click_center(&mut modal, &snap, &mut ts, vp, hw_r);
        assert!(actions.contains(&UiAction::Core(CoreCommand::SetHwH264Disabled(true))));

        snap.hw_h264_disabled = true;
        let actions = click_center(&mut modal, &snap, &mut ts, vp, hw_r);
        assert!(actions.contains(&UiAction::Core(CoreCommand::SetHwH264Disabled(false))));
    }

    #[test]
    fn settings_network_hw_h264_row_fits_without_overlap_on_desktop_viewports() {
        let snap = AppStateSnapshot::default();
        for vp in [
            Viewport::new(2560, 1440, 1.333),
            Viewport::new(1280, 720, 1.0),
        ] {
            let mut ts = TextSystem::without_fallback();
            let mut icons = IconRasterizer::new(vp.scale);
            let mut avatars = AvatarTextureCache::new();
            let mut video_textures = VideoTexturePool::new();
            let video_frames = HashMap::new();
            let mut modal = SettingsModalState::new();
            modal.open_on_tab(SettingsTab::Network, &snap);

            let mut list = DrawList::new();
            list.begin(vp.width_px, vp.height_px, vp.scale, None);
            ts.begin_frame(&mut list);
            let mut ctx = CallRenderCtx {
                list: &mut list,
                ts: &mut ts,
                icons: &mut icons,
                video_frames: &video_frames,
                video_textures: &mut video_textures,
                avatars: &mut avatars,
            };
            modal.render(&mut ctx, &snap, vp);

            let layout = modal.layout();
            let mode_r = layout.network_mode_auto_rect.expect("mode rect");
            let hw_sw = layout.toggle_hw_h264_disabled_rect.expect("hw toggle");
            let hw_row = layout
                .toggle_hw_h264_disabled_row_rect
                .expect("hw toggle row");
            assert!(
                mode_r.bottom() < hw_row.y,
                "mode buttons must not overlap hw h264 row on {vp:?}"
            );
            assert!(
                hw_row.y <= hw_sw.y && hw_sw.bottom() <= hw_row.bottom(),
                "hw switch must sit inside its row rect on {vp:?}"
            );
            assert!(
                hw_row.bottom() <= layout.card_rect.bottom(),
                "hw h264 row must fit inside modal card on {vp:?}"
            );
        }
    }
}
