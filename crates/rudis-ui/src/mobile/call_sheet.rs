//! Bottom sheets (`CallMore` `⋯` and `AudioOutputPicker`) for [`MobileCallScreen`].

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::NetworkModePreference;
use rudis_text::{TextStyle, TextSystem};
use uuid::Uuid;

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

const VOLUME_MIN: f32 = 0.0;
const VOLUME_MAX: f32 = 2.0;
const VOLUME_STEP: f32 = 0.1;

fn update_volume_sheet_hits(
    sheet_hits: &mut [(GestureNodeId, Rect, CallSheetHitAction)],
    target_user_id: Uuid,
    is_screen: bool,
    new_gain: f32,
) {
    let mut matching: [Option<(usize, f32)>; 2] = [None, None];
    let mut count = 0_usize;
    for (idx, (_, _, action)) in sheet_hits.iter().enumerate() {
        let gain = match (is_screen, action) {
            (false, CallSheetHitAction::AdjustPeerVolume { user_id, gain })
                if *user_id == target_user_id =>
            {
                Some(*gain)
            }
            (true, CallSheetHitAction::AdjustScreenVolume { user_id, gain })
                if *user_id == target_user_id =>
            {
                Some(*gain)
            }
            _ => None,
        };
        if let Some(g) = gain
            && count < 2
        {
            matching[count] = Some((idx, g));
            count += 1;
        }
    }

    let minus_gain = (new_gain - VOLUME_STEP).clamp(VOLUME_MIN, VOLUME_MAX);
    let plus_gain = (new_gain + VOLUME_STEP).clamp(VOLUME_MIN, VOLUME_MAX);

    if let (Some((i0, g0)), Some((i1, g1))) = (matching[0], matching[1]) {
        let (minus_idx, plus_idx) = if g0 <= g1 { (i0, i1) } else { (i1, i0) };
        if let Some((_, _, action)) = sheet_hits.get_mut(minus_idx) {
            set_hit_volume_gain(action, minus_gain);
        }
        if let Some((_, _, action)) = sheet_hits.get_mut(plus_idx) {
            set_hit_volume_gain(action, plus_gain);
        }
    }
}

fn set_hit_volume_gain(action: &mut CallSheetHitAction, new_gain: f32) {
    match action {
        CallSheetHitAction::AdjustPeerVolume { gain, .. }
        | CallSheetHitAction::AdjustScreenVolume { gain, .. } => {
            *gain = new_gain;
        }
        _ => {}
    }
}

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
                let clamped = gain.clamp(VOLUME_MIN, VOLUME_MAX);
                update_volume_sheet_hits(&mut self.sheet_hits, user_id, false, clamped);
                out.commands.push(CoreCommand::SetPeerVolume {
                    user_id,
                    gain: clamped,
                });
            }
            CallSheetHitAction::AdjustScreenVolume { user_id, gain } => {
                let clamped = gain.clamp(VOLUME_MIN, VOLUME_MAX);
                update_volume_sheet_hits(&mut self.sheet_hits, user_id, true, clamped);
                out.commands.push(CoreCommand::SetScreenShareVolume {
                    user_id,
                    gain: clamped,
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
                        gain: (p.local_volume - VOLUME_STEP).clamp(VOLUME_MIN, VOLUME_MAX),
                    },
                ));
                next_node = next_node.saturating_add(1);
                self.sheet_hits.push((
                    GestureNodeId(next_node),
                    plus,
                    CallSheetHitAction::AdjustPeerVolume {
                        user_id: p.user_id,
                        gain: (p.local_volume + VOLUME_STEP).clamp(VOLUME_MIN, VOLUME_MAX),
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
                            gain: (p.screen_local_volume - VOLUME_STEP)
                                .clamp(VOLUME_MIN, VOLUME_MAX),
                        },
                    ));
                    next_node = next_node.saturating_add(1);
                    self.sheet_hits.push((
                        GestureNodeId(next_node),
                        splus,
                        CallSheetHitAction::AdjustScreenVolume {
                            user_id: p.user_id,
                            gain: (p.screen_local_volume + VOLUME_STEP)
                                .clamp(VOLUME_MIN, VOLUME_MAX),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_peer_gain(out: &CallTapOutcome, expected_user: Uuid) -> f32 {
        assert_eq!(out.commands.len(), 1);
        match out.commands[0] {
            CoreCommand::SetPeerVolume { user_id, gain } => {
                assert_eq!(user_id, expected_user);
                gain
            }
            ref other => panic!("expected SetPeerVolume, got {other:?}"),
        }
    }

    fn extract_screen_gain(out: &CallTapOutcome, expected_user: Uuid) -> f32 {
        assert_eq!(out.commands.len(), 1);
        match out.commands[0] {
            CoreCommand::SetScreenShareVolume { user_id, gain } => {
                assert_eq!(user_id, expected_user);
                gain
            }
            ref other => panic!("expected SetScreenShareVolume, got {other:?}"),
        }
    }

    #[test]
    fn test_call_more_rapid_plus_taps_monotonically_increase_without_render() {
        let mut screen = MobileCallScreen::new();
        let user_id = Uuid::new_v4();
        let minus_node = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE);
        let plus_node = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE + 1);
        screen.sheet_hits.push((
            minus_node,
            Rect::new(0.0, 0.0, 34.0, 26.0),
            CallSheetHitAction::AdjustPeerVolume { user_id, gain: 0.9 },
        ));
        screen.sheet_hits.push((
            plus_node,
            Rect::new(40.0, 0.0, 34.0, 26.0),
            CallSheetHitAction::AdjustPeerVolume { user_id, gain: 1.1 },
        ));

        let g1 = extract_peer_gain(&screen.handle_sheet_tap(plus_node), user_id);
        let g2 = extract_peer_gain(&screen.handle_sheet_tap(plus_node), user_id);
        let g3 = extract_peer_gain(&screen.handle_sheet_tap(plus_node), user_id);
        assert!(
            g1 < g2 && g2 < g3,
            "expected monotonic gains: {g1}, {g2}, {g3}"
        );
        assert!((g1 - 1.1).abs() < 1e-5);
        assert!((g2 - 1.2).abs() < 1e-5);
        assert!((g3 - 1.3).abs() < 1e-5);

        let g4 = extract_peer_gain(&screen.handle_sheet_tap(minus_node), user_id);
        assert!((g4 - 1.2).abs() < 1e-5);
    }

    #[test]
    fn test_call_more_rapid_volume_taps_clamp_upper_and_lower_bounds() {
        let mut screen = MobileCallScreen::new();
        let user_id = Uuid::new_v4();
        let peer_minus = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE);
        let peer_plus = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE + 1);
        let screen_minus = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE + 2);
        let screen_plus = GestureNodeId(NODE_CALL_SHEET_DYNAMIC_BASE + 3);

        screen.sheet_hits.push((
            peer_minus,
            Rect::new(0.0, 0.0, 34.0, 26.0),
            CallSheetHitAction::AdjustPeerVolume {
                user_id,
                gain: 1.75,
            },
        ));
        screen.sheet_hits.push((
            peer_plus,
            Rect::new(40.0, 0.0, 34.0, 26.0),
            CallSheetHitAction::AdjustPeerVolume {
                user_id,
                gain: 1.95,
            },
        ));
        screen.sheet_hits.push((
            screen_minus,
            Rect::new(0.0, 40.0, 34.0, 24.0),
            CallSheetHitAction::AdjustScreenVolume {
                user_id,
                gain: 0.05,
            },
        ));
        screen.sheet_hits.push((
            screen_plus,
            Rect::new(40.0, 40.0, 34.0, 24.0),
            CallSheetHitAction::AdjustScreenVolume {
                user_id,
                gain: 0.25,
            },
        ));

        let p1 = extract_peer_gain(&screen.handle_sheet_tap(peer_plus), user_id);
        let p2 = extract_peer_gain(&screen.handle_sheet_tap(peer_plus), user_id);
        let p3 = extract_peer_gain(&screen.handle_sheet_tap(peer_plus), user_id);
        assert!((p1 - 1.95).abs() < 1e-5);
        assert!((p2 - 2.0).abs() < 1e-5);
        assert!((p3 - 2.0).abs() < 1e-5);
        let p_back = extract_peer_gain(&screen.handle_sheet_tap(peer_minus), user_id);
        assert!((p_back - 1.9).abs() < 1e-5);

        let s1 = extract_screen_gain(&screen.handle_sheet_tap(screen_minus), user_id);
        let s2 = extract_screen_gain(&screen.handle_sheet_tap(screen_minus), user_id);
        let s3 = extract_screen_gain(&screen.handle_sheet_tap(screen_minus), user_id);
        assert!((s1 - 0.05).abs() < 1e-5);
        assert!(s2.abs() < 1e-5);
        assert!(s3.abs() < 1e-5);
        let s_back = extract_screen_gain(&screen.handle_sheet_tap(screen_plus), user_id);
        assert!((s_back - 0.1).abs() < 1e-5);
    }
}
