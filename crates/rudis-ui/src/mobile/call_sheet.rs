//! Bottom sheets (`CallMore` `⋯` and `AudioOutputPicker`) for [`MobileCallScreen`].

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::NetworkModePreference;
use rudis_text::{TextStyle, TextSystem};

use crate::call_context_menu::{format_route_breakdown_line, format_self_rtt_line, local_rtt_ms};
use crate::widgets::snap_rect;

use super::{
    CallSheetHitAction, CallTapOutcome, MobileCallScreen, NODE_CALL_SHEET_BODY,
    NODE_CALL_SHEET_DYNAMIC_BASE, NODE_CALL_SHEET_NET_AUTO, NODE_CALL_SHEET_NET_LOWBW,
    NODE_CALL_SHEET_NET_NORMAL, NODE_CALL_SHEET_SCRIM, NODE_CALL_SHEET_SETTINGS,
    draw_centered_text, draw_left_text,
};
use crate::mobile::gesture::GestureNodeId;
use crate::mobile::stack::ScreenId;

pub(super) struct CallSheetRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub snapshot: &'a AppStateSnapshot,
    pub vp: (f32, f32),
    pub bot_dp: f32,
    pub drag_dp: f32,
    pub s: f32,
}

impl MobileCallScreen {
    pub(super) fn handle_sheet_tap(&mut self, node_id: GestureNodeId) -> CallTapOutcome {
        let Some(action) = self
            .sheet_hits
            .iter()
            .rev()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return CallTapOutcome::default();
        };

        let mut out = CallTapOutcome::default();
        match action {
            CallSheetHitAction::ScrimTap => out.dismiss_sheet_scrim = true,
            CallSheetHitAction::ConsumeSheetTap => {}
            CallSheetHitAction::OpenSettings => {
                out.close_sheet = true;
                out.push_screen = Some(ScreenId::Settings);
            }
            CallSheetHitAction::AdjustPeerVolume { user_id, gain } => {
                out.commands.push(CoreCommand::SetPeerVolume {
                    user_id,
                    gain: gain.clamp(0.0, 2.0),
                });
            }
            CallSheetHitAction::AdjustScreenVolume { user_id, gain } => {
                out.commands.push(CoreCommand::SetScreenShareVolume {
                    user_id,
                    gain: gain.clamp(0.0, 2.0),
                });
            }
            CallSheetHitAction::SelectAudioOutput(dev_id) => {
                out.commands.push(CoreCommand::SelectDevices {
                    audio_in: self.cached.selected_audio_in.clone(),
                    audio_out: Some(dev_id),
                    camera: self.cached.selected_camera.clone(),
                });
                out.close_sheet = true;
            }
            CallSheetHitAction::SetNetworkMode(pref) => {
                out.commands
                    .push(CoreCommand::SetNetworkModePreference(pref));
            }
        }
        out
    }

    pub(super) fn render_more_sheet(&mut self, args: CallSheetRenderArgs<'_>) {
        let CallSheetRenderArgs {
            list,
            text,
            snapshot,
            vp,
            bot_dp,
            drag_dp,
            s,
        } = args;
        let (vw, vh) = vp;
        let full = Rect::new(0.0, 0.0, vw, vh);
        list.rounded_rect(full, [0.0; 4], palette::CODE_BG.with_alpha(0.65));
        self.sheet_hits
            .push((NODE_CALL_SHEET_SCRIM, full, CallSheetHitAction::ScrimTap));

        let max_h = (vh - 56.0).max(0.0);
        let min_h = 280.0_f32.min(max_h);
        let sheet_h = (vh * 0.58).clamp(min_h, max_h).round();
        let sy = (vh - sheet_h + drag_dp.max(0.0)).max(40.0).round();
        let sr = snap_rect(Rect::new(0.0, sy, vw, (vh - sy).max(0.0)), s);
        self.layout.sheet_rect = Some(sr);
        list.rounded_rect(sr, [16.0, 16.0, 0.0, 0.0], palette::BG_PANEL);
        list.rounded_rect_border(sr, [16.0, 16.0, 0.0, 0.0], 1.0, palette::BORDER);
        self.sheet_hits.push((
            NODE_CALL_SHEET_BODY,
            sr,
            CallSheetHitAction::ConsumeSheetTap,
        ));

        let handle = snap_rect(
            Rect::new(((vw - 36.0) * 0.5).round(), sy + 10.0, 36.0, 4.0),
            s,
        );
        list.rounded_rect(handle, [2.0; 4], palette::TEXT_MUTED);

        let pad = 16.0;
        let iw = (vw - pad * 2.0).max(120.0);
        let mut cy = (sy + 24.0).round();

        draw_left_text(
            list,
            text,
            Rect::new(pad, cy, iw, 24.0),
            "Звонок и громкость",
            TextStyle::sans_bold(16.0, palette::TEXT),
            s,
        );
        cy = (cy + 30.0).round();

        let my_rtt = local_rtt_ms(snapshot);
        let (self_line, self_col) = format_self_rtt_line(my_rtt);
        self.layout.more_sheet_route_lines.push(self_line.clone());
        draw_left_text(
            list,
            text,
            Rect::new(pad, cy, iw, 20.0),
            &self_line,
            TextStyle::sans(12.5, self_col),
            s,
        );
        cy = (cy + 26.0).round();

        // Quick 3-position network mode selector.
        draw_left_text(
            list,
            text,
            Rect::new(pad, cy, iw, 18.0),
            "Режим сети",
            TextStyle::sans_bold(12.0, palette::TEXT_SECONDARY),
            s,
        );
        cy = (cy + 20.0).round();
        let gap = 4.0;
        let seg_w = ((iw - gap * 2.0) / 3.0).max(40.0).floor();
        let seg_h = 32.0;
        let active_pref = snapshot.network_mode_pref;
        let net_items = [
            (
                NODE_CALL_SHEET_NET_AUTO,
                NetworkModePreference::Auto,
                "Авто",
            ),
            (
                NODE_CALL_SHEET_NET_NORMAL,
                NetworkModePreference::Normal,
                "Обычный",
            ),
            (
                NODE_CALL_SHEET_NET_LOWBW,
                NetworkModePreference::LowBandwidth,
                "12–15 КБ/с",
            ),
        ];
        for (idx, (node, pref, label)) in net_items.into_iter().enumerate() {
            let sx = (pad + (seg_w + gap) * idx as f32).round();
            let sw = if idx == 2 {
                (pad + iw - sx).max(seg_w).round()
            } else {
                seg_w
            };
            let rect = snap_rect(Rect::new(sx, cy, sw, seg_h), s);
            let is_selected = active_pref == pref;
            list.rounded_rect(
                rect,
                [8.0; 4],
                if is_selected {
                    palette::ACCENT
                } else {
                    palette::BG
                },
            );
            draw_centered_text(
                list,
                text,
                rect,
                label,
                12.0,
                if is_selected {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
                s,
            );
            match pref {
                NetworkModePreference::Auto => self.layout.sheet_network_auto_rect = Some(rect),
                NetworkModePreference::Normal => self.layout.sheet_network_normal_rect = Some(rect),
                NetworkModePreference::LowBandwidth => {
                    self.layout.sheet_network_lowbw_rect = Some(rect)
                }
            }
            self.sheet_hits
                .push((node, rect, CallSheetHitAction::SetNetworkMode(pref)));
        }
        cy = (cy + seg_h + 10.0).round();

        let me_id = snapshot.me.as_ref().map(|u| u.id);
        let mut next_node = NODE_CALL_SHEET_DYNAMIC_BASE;
        let footer_limit = (vh - bot_dp - 64.0).round();

        if let Some(call) = snapshot.active_call.as_ref() {
            for p in &call.participants {
                if Some(p.user_id) == me_id || cy + 56.0 > footer_limit {
                    continue;
                }
                let pct = (p.local_volume * 100.0).round() as i32;
                let row_title = format!("{} · {pct}%", p.display_name);
                draw_left_text(
                    list,
                    text,
                    Rect::new(pad, cy, (iw - 84.0).max(60.0), 24.0),
                    &row_title,
                    TextStyle::sans_bold(14.0, palette::TEXT),
                    s,
                );

                let minus = snap_rect(Rect::new(pad + iw - 76.0, cy, 34.0, 26.0), s);
                let plus = snap_rect(Rect::new(pad + iw - 36.0, cy, 34.0, 26.0), s);
                list.rounded_rect(minus, [8.0; 4], palette::BTN_NEUTRAL);
                list.rounded_rect(plus, [8.0; 4], palette::BTN_NEUTRAL);
                draw_centered_text(list, text, minus, "−", 14.0, palette::TEXT, s);
                draw_centered_text(list, text, plus, "+", 14.0, palette::TEXT, s);

                self.sheet_hits.push((
                    GestureNodeId(next_node),
                    minus,
                    CallSheetHitAction::AdjustPeerVolume {
                        user_id: p.user_id,
                        gain: (p.local_volume - 0.1).max(0.0),
                    },
                ));
                next_node = next_node.saturating_add(1);
                self.sheet_hits.push((
                    GestureNodeId(next_node),
                    plus,
                    CallSheetHitAction::AdjustPeerVolume {
                        user_id: p.user_id,
                        gain: (p.local_volume + 0.1).min(2.0),
                    },
                ));
                next_node = next_node.saturating_add(1);

                let breakdown = format_route_breakdown_line(my_rtt, p.rtt_ms);
                self.layout.more_sheet_route_lines.push(breakdown.clone());
                draw_left_text(
                    list,
                    text,
                    Rect::new(pad, cy + 26.0, iw, 20.0),
                    &breakdown,
                    TextStyle::sans(11.5, palette::TEXT_SECONDARY),
                    s,
                );
                cy = (cy + 52.0).round();

                if p.screen_sharing && cy + 32.0 <= footer_limit {
                    let spct = (p.screen_local_volume * 100.0).round() as i32;
                    let sline = format!("Звук экрана · {spct}%");
                    draw_left_text(
                        list,
                        text,
                        Rect::new(pad, cy, (iw - 84.0).max(60.0), 24.0),
                        &sline,
                        TextStyle::sans(12.5, palette::TEXT_SECONDARY),
                        s,
                    );
                    let sminus = snap_rect(Rect::new(pad + iw - 76.0, cy, 34.0, 24.0), s);
                    let splus = snap_rect(Rect::new(pad + iw - 36.0, cy, 34.0, 24.0), s);
                    list.rounded_rect(sminus, [8.0; 4], palette::BTN_NEUTRAL);
                    list.rounded_rect(splus, [8.0; 4], palette::BTN_NEUTRAL);
                    draw_centered_text(list, text, sminus, "−", 13.0, palette::TEXT, s);
                    draw_centered_text(list, text, splus, "+", 13.0, palette::TEXT, s);
                    self.sheet_hits.push((
                        GestureNodeId(next_node),
                        sminus,
                        CallSheetHitAction::AdjustScreenVolume {
                            user_id: p.user_id,
                            gain: (p.screen_local_volume - 0.1).max(0.0),
                        },
                    ));
                    next_node = next_node.saturating_add(1);
                    self.sheet_hits.push((
                        GestureNodeId(next_node),
                        splus,
                        CallSheetHitAction::AdjustScreenVolume {
                            user_id: p.user_id,
                            gain: (p.screen_local_volume + 0.1).min(2.0),
                        },
                    ));
                    next_node = next_node.saturating_add(1);
                    cy = (cy + 32.0).round();
                }
            }
        }

        let btn = snap_rect(
            Rect::new(pad, (vh - bot_dp - 54.0).max(cy + 6.0).round(), iw, 44.0),
            s,
        );
        list.rounded_rect(btn, [12.0; 4], palette::BTN_NEUTRAL);
        draw_centered_text(
            list,
            text,
            btn,
            "Настройки звука и видео",
            14.0,
            palette::TEXT,
            s,
        );
        self.sheet_hits.push((
            NODE_CALL_SHEET_SETTINGS,
            btn,
            CallSheetHitAction::OpenSettings,
        ));
    }

    pub(super) fn render_audio_output_sheet(&mut self, args: CallSheetRenderArgs<'_>) {
        let CallSheetRenderArgs {
            list,
            text,
            snapshot,
            vp,
            bot_dp,
            drag_dp,
            s,
        } = args;
        let (vw, vh) = vp;
        let full = Rect::new(0.0, 0.0, vw, vh);
        list.rounded_rect(full, [0.0; 4], palette::CODE_BG.with_alpha(0.65));
        self.sheet_hits
            .push((NODE_CALL_SHEET_SCRIM, full, CallSheetHitAction::ScrimTap));

        let rows = snapshot.audio_outputs.len().max(1);
        let max_h = (vh * 0.55).max(0.0);
        let min_h = 180.0_f32.min(max_h);
        let sheet_h = ((rows as f32 * 52.0) + 90.0 + bot_dp)
            .clamp(min_h, max_h)
            .round();
        let sy = (vh - sheet_h + drag_dp.max(0.0)).max(60.0).round();
        let sr = snap_rect(Rect::new(0.0, sy, vw, (vh - sy).max(0.0)), s);
        self.layout.sheet_rect = Some(sr);
        list.rounded_rect(sr, [16.0, 16.0, 0.0, 0.0], palette::BG_PANEL);
        list.rounded_rect_border(sr, [16.0, 16.0, 0.0, 0.0], 1.0, palette::BORDER);
        self.sheet_hits.push((
            NODE_CALL_SHEET_BODY,
            sr,
            CallSheetHitAction::ConsumeSheetTap,
        ));

        let pad = 16.0;
        let iw = (vw - pad * 2.0).max(120.0);
        let mut cy = (sy + 20.0).round();
        draw_left_text(
            list,
            text,
            Rect::new(pad, cy, iw, 24.0),
            "Вывод звука",
            TextStyle::sans_bold(16.0, palette::TEXT),
            s,
        );
        cy = (cy + 34.0).round();

        let active_id = snapshot
            .active_audio_output
            .as_deref()
            .or(snapshot.settings.selected_audio_output.as_deref());

        if snapshot.audio_outputs.is_empty() {
            draw_left_text(
                list,
                text,
                Rect::new(pad, cy, iw, 36.0),
                "Динамик / Авто",
                TextStyle::sans(14.0, palette::TEXT_SECONDARY),
                s,
            );
            return;
        }

        for (i, dev) in snapshot.audio_outputs.iter().enumerate() {
            if cy + 44.0 > vh - bot_dp {
                break;
            }
            let selected = active_id == Some(dev.id.as_str());
            let r = snap_rect(Rect::new(pad, cy, iw, 44.0), s);
            let bg = if selected {
                palette::ACCENT.with_alpha(0.24)
            } else {
                palette::BG
            };
            list.rounded_rect(r, [10.0; 4], bg);
            let style = if selected {
                TextStyle::sans_bold(14.0, palette::TEXT)
            } else {
                TextStyle::sans(14.0, palette::TEXT)
            };
            draw_left_text(
                list,
                text,
                Rect::new(r.x + 12.0, r.y, (r.w - 24.0).max(40.0), r.h),
                &dev.name,
                style,
                s,
            );
            let node = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE.saturating_add(i as u64));
            self.sheet_hits.push((
                node,
                r,
                CallSheetHitAction::SelectAudioOutput(dev.id.clone()),
            ));
            cy = (cy + 50.0).round();
        }
    }
}
