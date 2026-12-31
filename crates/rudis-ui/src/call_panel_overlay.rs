//! Participant video/avatar tile and per-peer local volume popover rendering
//! helpers for [`super::CallPanelState`].

use rudis_core::traits::VideoSlot;
use rudis_core::ui_contract::{AppStateSnapshot, CallParticipantView};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, TextStyle, TextSystem};

use super::{CallRenderCtx, draw_text, layout_para, srect};
use crate::avatar_cache::{UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash};
use crate::widgets::{draw_card_with_fill, round_px, safe_scale, snap_dp};

pub(super) struct TileRenderInfo<'a> {
    pub(super) tile: Rect,
    pub(super) participant: &'a CallParticipantView,
    pub(super) is_self: bool,
    pub(super) voice_tag: &'a str,
    pub(super) slot: VideoSlot,
    pub(super) vol_rect: Option<Rect>,
    pub(super) vol_hovered: bool,
    pub(super) scale: f32,
}

pub(super) fn render_participant_tile(
    ctx: &mut CallRenderCtx<'_>,
    snapshot: &AppStateSnapshot,
    info: TileRenderInfo<'_>,
) {
    let list = &mut *ctx.list;
    let ts = &mut *ctx.ts;
    let icons = &mut *ctx.icons;
    let video_textures = &mut *ctx.video_textures;
    let avatars = &mut *ctx.avatars;
    let frame = ctx.video_frames.get(&info.slot);
    let (tile, p, s) = (info.tile, info.participant, safe_scale(info.scale));
    let speaking = p.speaking && !p.muted;
    let badge_bg = Color::hex(0x161820).with_alpha(0.78);

    list.rounded_rect(tile, [10.0; 4], palette::CODE_BG);
    if p.camera_on
        && let Some(frame) = frame
        && frame.width > 0
        && frame.height > 0
    {
        let tex_id = video_textures.bind_frame(list, frame);
        let uv = cover_uv(tile.w, tile.h, frame.width as f32, frame.height as f32);
        list.image(tile, tex_id, uv, 10.0, 1.0);
        let tag_r = srect(tile.x + 8.0, tile.y + 8.0, 96.0, 20.0, s);
        list.rounded_rect(tag_r, [6.0; 4], Color::hex(0x161820).with_alpha(0.75));
        let res = format!("{}x{}", frame.width, frame.height);
        let st = TextStyle::mono(10.5, palette::TEXT_SECONDARY);
        draw_text(
            list,
            ts,
            (tag_r.x + 6.0, tag_r.y + 3.0),
            tag_r.w - 8.0,
            &res,
            st,
            s,
        );
    } else {
        let av_sz = (tile.h * 0.36).clamp(40.0, 64.0);
        let ax = tile.x + (tile.w - av_sz) * 0.5;
        let ay = tile.y + (tile.h - av_sz) * 0.46;
        let chat_id = snapshot.active_call.as_ref().map(|c| c.chat_id);
        let av_hash = resolve_user_avatar_hash(snapshot, chat_id, p.user_id);
        draw_user_avatar(
            list,
            ts,
            avatars,
            snapshot,
            UserAvatarSpec {
                rect: srect(ax, ay, av_sz, av_sz, s),
                display_name: &p.display_name,
                user_id: p.user_id,
                avatar_hash: av_hash,
                is_group: false,
                scale: s,
            },
        );
        if info.is_self {
            let st = TextStyle::sans(11.0, palette::TEXT_MUTED);
            draw_text(
                list,
                ts,
                (tile.x + 10.0, tile.y + 8.0),
                tile.w - 16.0,
                "Вы · превью",
                st,
                s,
            );
        }
    }

    let label = if info.is_self {
        format!("{} (Вы)", p.display_name)
    } else {
        p.display_name.clone()
    };
    let name_st = TextStyle::sans(12.0, palette::TEXT).ellipsis();
    let name_p = layout_para(ts, &label, name_st, (tile.w - 104.0).max(52.0), s);
    let extra_w =
        if speaking { 12.0 } else { 0.0 } + if p.muted || p.deafened { 18.0 } else { 0.0 };
    let pill_w =
        (name_p.max_line_width_px() / s + 16.0 + extra_w).clamp(44.0, (tile.w - 92.0).max(44.0));
    let pill = srect(tile.x + 8.0, tile.bottom() - 32.0, pill_w, 24.0, s);
    list.rounded_rect(pill, [6.0; 4], badge_bg);

    let mut cx = pill.x + 8.0;
    if speaking {
        list.rounded_rect(
            srect(cx, pill.y + 9.0, 6.0, 6.0, s),
            [3.0; 4],
            palette::SUCCESS,
        );
        cx += 10.0;
    }
    let ny = snap_dp(pill.y + ((pill.h - name_p.height_dp()) * 0.5).max(2.0), s);
    ts.draw_paragraph(list, &name_p, snap_dp(cx, s), ny);
    if p.muted || p.deafened {
        let ic = if p.deafened {
            Icon::HeadphonesOff
        } else {
            Icon::MicOff
        };
        ts.draw_icon(
            list,
            icons,
            ic,
            srect(pill.right() - 18.0, pill.y + 5.0, 14.0, 14.0, s),
            palette::ERROR,
        );
    }

    if let Some(vr) = info.vol_rect {
        let vol_bg = if !info.is_self && info.vol_hovered {
            Color::hex(0x3B3E4D).with_alpha(0.92)
        } else {
            badge_bg
        };
        list.rounded_rect(vr, [6.0; 4], vol_bg);
        if info.is_self {
            let vp = layout_para(
                ts,
                info.voice_tag,
                TextStyle::sans(11.0, palette::TEXT_SECONDARY),
                vr.w - 8.0,
                s,
            );
            let vx = snap_dp(
                vr.x + ((vr.w - vp.max_line_width_px() / s) * 0.5).max(4.0),
                s,
            );
            let vy = snap_dp(vr.y + ((vr.h - vp.height_dp()) * 0.5).max(2.0), s);
            ts.draw_paragraph(list, &vp, vx, vy);
        } else {
            let fg = if info.vol_hovered {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            ts.draw_icon(
                list,
                icons,
                Icon::Volume,
                srect(vr.x + 6.0, vr.y + 5.0, 14.0, 14.0, s),
                fg,
            );
            let pct = format!(
                "{}%",
                (p.local_volume.clamp(0.0, 2.0) * 100.0).round() as u32
            );
            draw_text(
                list,
                ts,
                (vr.x + 24.0, vr.y + 5.0),
                vr.w - 24.0,
                &pct,
                TextStyle::sans(11.5, fg),
                s,
            );
        }
    }

    let (bw, bc) = if speaking {
        (2.0, palette::SUCCESS)
    } else {
        (1.0, palette::BORDER)
    };
    list.rounded_rect_border(tile, [10.0; 4], bw, bc);
}

pub(super) fn render_volume_popover(
    list: &mut DrawList,
    ts: &mut TextSystem,
    pop_rect: Rect,
    slider_rect: Rect,
    display_name: &str,
    gain: f32,
    scale: f32,
) {
    let s = safe_scale(scale);
    draw_card_with_fill(list, pop_rect, 10.0, palette::SURFACE, palette::BORDER, s);

    let pct = (gain.clamp(0.0, 2.0) * 100.0).round() as u32;
    let title = format!("Громкость: {display_name}");
    draw_text(
        list,
        ts,
        (pop_rect.x + 14.0, pop_rect.y + 12.0),
        (pop_rect.w - 72.0).max(60.0),
        &title,
        TextStyle::sans_bold(12.5, palette::TEXT).ellipsis(),
        s,
    );
    let pct_p = layout_para(
        ts,
        &format!("{pct}%"),
        TextStyle::sans_bold(12.5, palette::TEXT),
        52.0,
        s,
    );
    let pct_x = snap_dp(pop_rect.right() - 14.0 - pct_p.max_line_width_px() / s, s);
    ts.draw_paragraph(list, &pct_p, pct_x, snap_dp(pop_rect.y + 12.0, s));

    list.rounded_rect(slider_rect, [4.0; 4], palette::CODE_BG);
    let fill_w = (slider_rect.w * (gain / 2.0).clamp(0.0, 1.0)).max(0.0);
    if fill_w > 0.0 {
        list.rounded_rect(
            srect(slider_rect.x, slider_rect.y, fill_w, slider_rect.h, s),
            [4.0; 4],
            palette::ACCENT,
        );
    }
    let kx = round_px(slider_rect.x + fill_w - 7.0, s) / s;
    let ky = round_px(slider_rect.y + (slider_rect.h - 14.0) * 0.5, s) / s;
    list.rounded_rect(srect(kx, ky, 14.0, 14.0, s), [7.0; 4], palette::TEXT);

    let ly = snap_dp(slider_rect.bottom() + 10.0, s);
    for (text, frac_x) in [("0%", 0.0f32), ("100%", 0.5f32), ("200%", 1.0f32)] {
        let lp = layout_para(
            ts,
            text,
            TextStyle::sans(10.5, palette::TEXT_MUTED),
            40.0,
            s,
        );
        let lx = snap_dp(
            slider_rect.x + slider_rect.w * frac_x - (lp.max_line_width_px() / s) * frac_x,
            s,
        );
        ts.draw_paragraph(list, &lp, lx, ly);
    }
}

fn cover_uv(dst_w: f32, dst_h: f32, src_w: f32, src_h: f32) -> [f32; 4] {
    if dst_w <= 0.0 || dst_h <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let (dst_ar, src_ar) = (dst_w / dst_h, src_w / src_h);
    if src_ar > dst_ar {
        let pad = (1.0 - (dst_ar / src_ar).clamp(0.01, 1.0)) * 0.5;
        [pad, 0.0, 1.0 - pad, 1.0]
    } else {
        let pad = (1.0 - (src_ar / dst_ar).clamp(0.01, 1.0)) * 0.5;
        [0.0, pad, 1.0, 1.0 - pad]
    }
}
