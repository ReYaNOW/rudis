//! Participant video/avatar tile and per-peer local volume popover rendering
//! helpers for [`super::CallPanelState`].

use std::collections::{HashMap, HashSet};

use rudis_core::traits::{UiVideoFrame, VideoSlot};
use rudis_core::ui_contract::{
    AppStateSnapshot, CallParticipantView, IncomingCallState, RemoteAudioOverrideView,
};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_text::{Icon, IconRasterizer, TextStyle, TextSystem};

use super::{
    CallButton, CallPanelState, active_group_banner_summary, draw_text, layout_para, srect,
};
use crate::UiCursor;
use crate::call_context_menu::context_menu_cursor;
use crate::sidebar::draw_avatar;
use crate::widgets::{
    Button, ButtonState, ButtonStyle, apply_pointer_cursor, draw_button, draw_card,
    draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp,
};

const CALL_VIDEO_TEX_BASE: u32 = 0x5000_0000;

/// Reusable GPU texture pool for call video slots (zero per-frame allocations).
#[derive(Clone, Debug)]
pub struct VideoTexturePool {
    next_tex_id: u32,
    entries: HashMap<VideoSlot, (TextureId, u64)>,
}

impl Default for VideoTexturePool {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoTexturePool {
    pub fn new() -> Self {
        Self {
            next_tex_id: CALL_VIDEO_TEX_BASE,
            entries: HashMap::new(),
        }
    }

    /// Returns the stable [`TextureId`] for `frame.slot`, uploading pixels only
    /// when `frame.version` changes.
    pub fn bind_frame(&mut self, list: &mut DrawList, frame: &UiVideoFrame) -> TextureId {
        if let Some((tex_id, uploaded_ver)) = self.entries.get_mut(&frame.slot) {
            if *uploaded_ver != frame.version {
                list.upload_texture(*tex_id, frame.width, frame.height, &frame.premul_rgba);
                *uploaded_ver = frame.version;
            }
            return *tex_id;
        }
        let tex_id = TextureId(self.next_tex_id);
        self.next_tex_id = self.next_tex_id.saturating_add(1);
        list.upload_texture(tex_id, frame.width, frame.height, &frame.premul_rgba);
        self.entries.insert(frame.slot, (tex_id, frame.version));
        tex_id
    }

    /// Returns the assigned [`TextureId`] for `slot`, if any.
    pub fn texture_id(&self, slot: VideoSlot) -> Option<TextureId> {
        self.entries.get(&slot).map(|(tid, _)| *tid)
    }

    /// Frees GPU textures for any slots not present in `active_slots`.
    pub fn reclaim_inactive(&mut self, list: &mut DrawList, active_slots: &HashSet<VideoSlot>) {
        self.entries.retain(|slot, (tex_id, _)| {
            if active_slots.contains(slot) {
                true
            } else {
                list.free_texture(*tex_id);
                false
            }
        });
    }

    /// Frees all GPU textures currently held by the pool.
    pub fn clear_all(&mut self, list: &mut DrawList) {
        for (_, (tex_id, _)) in self.entries.drain() {
            list.free_texture(tex_id);
        }
    }
}

pub(super) struct TileRenderInfo<'a> {
    pub(super) tile: Rect,
    pub(super) participant: &'a CallParticipantView,
    pub(super) is_self: bool,
    pub(super) effective_mic_gain: f32,
    pub(super) voice_tag: &'a str,
    pub(super) frame: Option<&'a UiVideoFrame>,
    pub(super) vol_rect: Option<Rect>,
    pub(super) vol_hovered: bool,
    pub(super) scale: f32,
}

pub(super) fn render_participant_tile(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    video_textures: &mut VideoTexturePool,
    info: TileRenderInfo<'_>,
) {
    let (tile, p, s) = (info.tile, info.participant, safe_scale(info.scale));
    let speaking = p.speaking && !p.muted;
    let badge_bg = Color::hex(0x161820).with_alpha(0.78);

    list.rounded_rect(tile, [10.0; 4], palette::CODE_BG);
    if p.camera_on
        && let Some(frame) = info.frame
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
        draw_avatar(
            list,
            ts,
            srect(ax, ay, av_sz, av_sz, s),
            &p.display_name,
            p.user_id,
            true,
            s,
        );
        if info.is_self {
            let st = TextStyle::sans(11.0, palette::TEXT_MUTED);
            draw_text(
                list,
                ts,
                (tile.x + 10.0, tile.y + 8.0),
                (tile.w - 116.0).max(60.0),
                "Вы · превью",
                st,
                s,
            );
        }
    }

    if info.is_self {
        let tag_p = layout_para(
            ts,
            info.voice_tag,
            TextStyle::sans(10.5, palette::TEXT_SECONDARY),
            110.0,
            s,
        );
        let tag_w = (tag_p.max_line_width_px() / s + 12.0).clamp(36.0, 116.0);
        let tag_r = srect(tile.right() - tag_w - 8.0, tile.y + 8.0, tag_w, 20.0, s);
        list.rounded_rect(tag_r, [6.0; 4], badge_bg);
        let tx = snap_dp(
            tag_r.x + ((tag_r.w - tag_p.max_line_width_px() / s) * 0.5).max(4.0),
            s,
        );
        let ty = snap_dp(tag_r.y + ((tag_r.h - tag_p.height_dp()) * 0.5).max(2.0), s);
        ts.draw_paragraph(list, &tag_p, tx, ty);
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
        let vol_bg = if info.vol_hovered {
            Color::hex(0x3B3E4D).with_alpha(0.92)
        } else {
            badge_bg
        };
        list.rounded_rect(vr, [6.0; 4], vol_bg);
        let fg = if info.vol_hovered {
            palette::TEXT
        } else {
            palette::TEXT_SECONDARY
        };
        let (icon, gain) = if info.is_self {
            (Icon::Mic, info.effective_mic_gain.clamp(0.0, 2.0))
        } else {
            (Icon::Volume, p.local_volume.clamp(0.0, 2.0))
        };
        ts.draw_icon(
            list,
            icons,
            icon,
            srect(vr.x + 6.0, vr.y + 5.0, 14.0, 14.0, s),
            fg,
        );
        let pct = format!("{}%", (gain * 100.0).round() as u32);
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

    let (bw, bc) = if speaking {
        (2.0, palette::SUCCESS)
    } else {
        (1.0, palette::BORDER)
    };
    list.rounded_rect_border(tile, [10.0; 4], bw, bc);
}

pub(super) struct RemoteOverrideBannerView<'a> {
    pub(super) banner_rect: Rect,
    pub(super) reset_rect: Rect,
    pub(super) override_view: &'a RemoteAudioOverrideView,
    pub(super) hovered: bool,
    pub(super) pressed: bool,
    pub(super) scale: f32,
}

pub(super) fn render_remote_override_banner(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    view: RemoteOverrideBannerView<'_>,
) {
    let RemoteOverrideBannerView {
        banner_rect,
        reset_rect,
        override_view,
        hovered,
        pressed,
        scale,
    } = view;
    let s = safe_scale(scale);
    draw_card_with_fill(
        list,
        banner_rect,
        6.0,
        palette::WARNING.with_alpha(0.14),
        palette::WARNING.with_alpha(0.75),
        s,
    );
    let mut text = if override_view.actor_display_name.trim().is_empty() {
        "Микрофон настроен админом".to_string()
    } else {
        format!(
            "Микрофон настроен админом ({})",
            override_view.actor_display_name.trim()
        )
    };
    if let Some(db) = override_view.vad_threshold_db {
        text.push_str(&format!(" · VAD {db:.0} дБ"));
    }
    if let Some(gain) = override_view.mic_gain {
        text.push_str(&format!(
            " · {}%",
            (gain.clamp(0.0, 2.0) * 100.0).round() as u32
        ));
    }
    let text_w = (reset_rect.x - banner_rect.x - 18.0).max(60.0);
    let p = layout_para(
        ts,
        &text,
        TextStyle::sans(11.5, palette::WARNING).ellipsis(),
        text_w,
        s,
    );
    let ty = snap_dp(
        banner_rect.y + ((banner_rect.h - p.height_dp()) * 0.5).max(2.0),
        s,
    );
    ts.draw_paragraph(list, &p, snap_dp(banner_rect.x + 10.0, s), ty);

    let btn = Button {
        label: "Сбросить",
        icon: None,
        style: ButtonStyle::Secondary,
        state: ButtonState {
            hovered,
            pressed,
            disabled: false,
        },
    };
    draw_button(list, ts, icons, reset_rect, btn, s);
}

pub(super) struct VolumePopoverView<'a> {
    pub(super) pop_rect: Rect,
    pub(super) slider_rect: Rect,
    pub(super) display_name: &'a str,
    pub(super) is_self: bool,
    pub(super) gain: f32,
    pub(super) scale: f32,
}

pub(super) fn render_volume_popover(
    list: &mut DrawList,
    ts: &mut TextSystem,
    view: VolumePopoverView<'_>,
) {
    let VolumePopoverView {
        pop_rect,
        slider_rect,
        display_name,
        is_self,
        gain,
        scale,
    } = view;
    let s = safe_scale(scale);
    draw_card_with_fill(list, pop_rect, 10.0, palette::SURFACE, palette::BORDER, s);

    let pct = (gain.clamp(0.0, 2.0) * 100.0).round() as u32;
    let title = if is_self {
        "Громкость микрофона".to_string()
    } else {
        format!("Громкость: {display_name}")
    };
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

/// Computes the desired cursor over the active call top zone or group call banner.
pub(crate) fn call_panel_top_cursor(
    panel: &CallPanelState,
    snapshot: &AppStateSnapshot,
    pointer: Option<(f32, f32)>,
) -> UiCursor {
    let mut cursor = UiCursor::Default;
    let call_layout = panel.call_layout();
    if let Some(call) = snapshot.active_call.as_ref()
        && call_layout.panel_rect.w > 0.0
        && call_layout.panel_rect.h > 0.0
    {
        apply_pointer_cursor(call_layout.collapse_btn_rect, pointer, false, &mut cursor);
        for rect in [
            call_layout.remote_override_reset_rect,
            call_layout.mute_btn_rect,
            call_layout.deafen_btn_rect,
            call_layout.settings_btn_rect,
            call_layout.leave_btn_rect,
        ]
        .into_iter()
        .flatten()
        {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if let Some(rect) = call_layout.camera_btn_rect {
            let disabled = snapshot.cameras.is_empty() && !call.camera_on;
            apply_pointer_cursor(rect, pointer, disabled, &mut cursor);
        }
        for (_, rect) in &call_layout.volume_btn_rects {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
    } else if active_group_banner_summary(snapshot).is_some()
        && panel.banner_layout().banner_rect.w > 0.0
        && panel.banner_layout().banner_rect.h > 0.0
    {
        let banner = panel.banner_layout();
        apply_pointer_cursor(
            banner.join_audio_rect,
            pointer,
            snapshot.livekit_degraded,
            &mut cursor,
        );
        apply_pointer_cursor(
            banner.join_video_rect,
            pointer,
            snapshot.livekit_degraded || snapshot.cameras.is_empty(),
            &mut cursor,
        );
    }
    cursor
}

/// Returns `Some(cursor)` when `pointer` lies over a floating call overlay
/// (incoming DM call card, participant context menu, or volume popover).
pub(crate) fn call_panel_overlay_cursor(
    panel: &CallPanelState,
    snapshot: &AppStateSnapshot,
    pointer: Option<(f32, f32)>,
) -> Option<UiCursor> {
    let (x, y) = pointer?;
    let incoming = panel.incoming_layout();
    if snapshot.incoming_call.is_some() && rect_contains(incoming.card_rect, x, y) {
        let mut cursor = UiCursor::Default;
        apply_pointer_cursor(
            incoming.accept_audio_rect,
            pointer,
            snapshot.livekit_degraded,
            &mut cursor,
        );
        apply_pointer_cursor(
            incoming.accept_video_rect,
            pointer,
            snapshot.livekit_degraded || snapshot.cameras.is_empty(),
            &mut cursor,
        );
        apply_pointer_cursor(incoming.decline_rect, pointer, false, &mut cursor);
        return Some(cursor);
    }
    let call_layout = panel.call_layout();
    if snapshot.active_call.is_some() {
        if panel.context_menu.is_some()
            && let Some(menu_layout) = call_layout.context_menu_layout.as_ref()
            && let Some(c) = context_menu_cursor(menu_layout, pointer)
        {
            return Some(c);
        }
        if panel.volume_popover.is_some()
            && call_layout
                .popover_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            let mut cursor = UiCursor::Default;
            if let Some(slider) = call_layout.popover_slider_rect {
                apply_pointer_cursor(slider, pointer, false, &mut cursor);
            }
            return Some(cursor);
        }
    }
    None
}

impl CallPanelState {
    pub(super) fn render_incoming_overlay(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        incoming: &IncomingCallState,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let card = self.incoming_layout.card_rect;
        draw_card(list, card, 12.0, s);

        let av = srect(card.x + 14.0, card.y + 14.0, 38.0, 38.0, s);
        draw_avatar(
            list,
            ts,
            av,
            &incoming.caller_name,
            incoming.caller_id,
            true,
            s,
        );

        let tx = av.right() + 12.0;
        let tw = (card.right() - 14.0 - tx).max(80.0);
        let title = format!("Входящий звонок · {}", incoming.caller_name);
        draw_text(
            list,
            ts,
            (tx, card.y + 14.0),
            tw,
            &title,
            TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
            s,
        );
        let (sub_text, sub_col) = if snapshot.livekit_degraded {
            ("LiveKit недоступен", palette::WARNING)
        } else if incoming.with_video {
            ("Личный видеозвонок", palette::TEXT_SECONDARY)
        } else {
            ("Личный звонок", palette::TEXT_SECONDARY)
        };
        draw_text(
            list,
            ts,
            (tx, card.y + 34.0),
            tw,
            sub_text,
            TextStyle::sans(12.0, sub_col),
            s,
        );

        let il = &self.incoming_layout;
        self.draw_buttons(
            list,
            ts,
            icons,
            &[
                (
                    il.accept_audio_rect,
                    CallButton::IncomingAcceptAudio,
                    "Принять",
                    Some(Icon::Phone),
                    ButtonStyle::Success,
                    snapshot.livekit_degraded,
                ),
                (
                    il.accept_video_rect,
                    CallButton::IncomingAcceptVideo,
                    "С камерой",
                    Some(Icon::Video),
                    ButtonStyle::Secondary,
                    snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                ),
                (
                    il.decline_rect,
                    CallButton::IncomingDecline,
                    "",
                    Some(Icon::Close),
                    ButtonStyle::Danger,
                    false,
                ),
            ],
            s,
        );
    }
}
