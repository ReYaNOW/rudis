//! Participant video/avatar tile and per-peer local volume popover rendering
//! helpers for [`super::CallPanelState`].

use std::collections::{HashMap, HashSet};

use rudis_core::traits::{UiVideoFrame, VideoColorSpace, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, CoreCommand, IncomingCallState,
};
use rudis_draw::{Color, DrawList, Rect, TextureId, YuvColorSpace, YuvImageParams, palette};
use rudis_proto::CallSummaryDto;
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use super::{
    CallButton, CallPanelLayout, CallPanelOutcome, CallPanelState, CallRenderCtx, CallTile,
    CallViewMode, ControlBarDensity, GroupCallBannerLayout, IncomingCallLayout, VolumePopoverState,
    VolumeTarget, active_group_banner_summary, draw_text, effective_mic_gain, group_banner_label,
    is_visible_call_participant, layout_para, slider_x_to_gain, srect,
};
use crate::avatar_cache::{RenderCtx, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash};
use crate::call_context_menu::context_menu_cursor;
use crate::call_panel_screen::{
    AudioWarningBannerInfo, FocusTopBarInfo, ScreenTileRenderInfo, format_screen_quality_badge,
    render_audio_warning_banner, render_focus_top_bar, render_screen_tile,
};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, apply_pointer_cursor, draw_button, draw_card,
    draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent};

const CALL_VIDEO_TEX_BASE: u32 = 0x5000_0000;

/// Reusable GPU texture pool for call video slots (zero per-frame allocations).
#[derive(Clone, Debug)]
pub struct VideoTexturePool {
    next_tex_id: u32,
    entries: HashMap<VideoSlot, (TextureId, u64, bool)>,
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

    fn slot_texture(&mut self, slot: VideoSlot, version: u64, is_yuv: bool) -> (TextureId, bool) {
        if let Some((tex_id, uploaded_ver, uploaded_yuv)) = self.entries.get_mut(&slot) {
            let needs_upload = *uploaded_ver != version || *uploaded_yuv != is_yuv;
            if needs_upload {
                *uploaded_ver = version;
                *uploaded_yuv = is_yuv;
            }
            return (*tex_id, needs_upload);
        }
        let tex_id = TextureId(self.next_tex_id);
        self.next_tex_id = self.next_tex_id.saturating_add(1);
        self.entries.insert(slot, (tex_id, version, is_yuv));
        (tex_id, true)
    }

    /// Returns the stable [`TextureId`] for `frame.slot`, uploading RGBA pixels
    /// only when `frame.version` (or format) changes.
    pub fn bind_frame(&mut self, list: &mut DrawList, frame: &UiVideoFrame) -> TextureId {
        let (tex_id, upload) = self.slot_texture(frame.slot, frame.version, false);
        if upload {
            list.upload_texture(tex_id, frame.width, frame.height, &frame.premul_rgba);
        }
        tex_id
    }

    /// Uploads (when version changed) and draws `frame` into `rect`, supporting
    /// both planar YUV I420 and premultiplied RGBA frames, `cover` cropping,
    /// `rotation_deg` (`0 | 90 | 180 | 270`), and horizontal `mirror`.
    pub fn draw_frame(
        &mut self,
        list: &mut DrawList,
        rect: Rect,
        frame: &UiVideoFrame,
        cover: bool,
        radius: f32,
        alpha: f32,
    ) {
        if frame.width == 0 || frame.height == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let rot = match frame.rotation_deg % 360 {
            90 | 180 | 270 => frame.rotation_deg % 360,
            _ => 0,
        };
        let quarter = matches!(rot, 90 | 270);
        let angle_rad = (rot as f32).to_radians();
        let (draw_rect, dst_w, dst_h) = if quarter {
            let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
            (
                Rect::new(cx - rect.h * 0.5, cy - rect.w * 0.5, rect.h, rect.w),
                rect.h,
                rect.w,
            )
        } else {
            (rect, rect.w, rect.h)
        };
        let mut uv = if cover {
            cover_uv(dst_w, dst_h, frame.width as f32, frame.height as f32)
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        if frame.mirror {
            uv.swap(usize::from(quarter), if quarter { 3 } else { 2 });
        }

        if let Some(yuv) = frame.yuv_i420.as_ref() {
            let (w, h) = (yuv.width as usize, yuv.height as usize);
            let (cw, ch) = (
                yuv.width.div_ceil(2) as usize,
                yuv.height.div_ceil(2) as usize,
            );
            let ok = w.checked_mul(h).is_some_and(|n| n > 0 && yuv.y.len() == n)
                && cw
                    .checked_mul(ch)
                    .is_some_and(|n| yuv.u.len() == n && yuv.v.len() == n);
            if !ok {
                return;
            }
            let (tex_id, upload) = self.slot_texture(frame.slot, frame.version, true);
            if upload {
                list.upload_yuv_i420(tex_id, yuv.width, yuv.height, &yuv.y, &yuv.u, &yuv.v);
            }
            let color_space = match yuv.color_space {
                VideoColorSpace::Bt601Limited => YuvColorSpace::Bt601Limited,
                VideoColorSpace::Bt709Limited => YuvColorSpace::Bt709Limited,
                VideoColorSpace::Bt601Full => YuvColorSpace::Bt601Full,
                VideoColorSpace::Bt709Full => YuvColorSpace::Bt709Full,
            };
            let params = YuvImageParams {
                uv,
                radius,
                alpha,
                color_space,
                angle_rad,
            };
            list.yuv_image(draw_rect, tex_id, params);
        } else {
            let ok = (frame.width as usize)
                .checked_mul(frame.height as usize)
                .and_then(|px| px.checked_mul(4))
                .is_some_and(|n| frame.premul_rgba.len() == n);
            if !ok {
                return;
            }
            let tex_id = self.bind_frame(list, frame);
            if rot == 0 {
                list.image(draw_rect, tex_id, uv, radius, alpha);
            } else {
                list.image_rotated(draw_rect, tex_id, uv, radius, alpha, angle_rad);
            }
        }
    }

    /// Returns the assigned [`TextureId`] for `slot`, if any.
    pub fn texture_id(&self, slot: VideoSlot) -> Option<TextureId> {
        self.entries.get(&slot).map(|(tid, _, _)| *tid)
    }

    /// Frees GPU textures for any slots not present in `active_slots`.
    pub fn reclaim_inactive(&mut self, list: &mut DrawList, active_slots: &HashSet<VideoSlot>) {
        self.entries.retain(|slot, (tex_id, _, _)| {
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
        for (_, (tex_id, _, _)) in self.entries.drain() {
            list.free_texture(tex_id);
        }
    }

    /// Drops tracked GPU texture handles without emitting `FreeTexture`
    /// (for EGL/GL context loss), forcing re-upload even on the same `version`.
    pub fn reset_gpu(&mut self) {
        self.entries.clear();
    }
}

pub(super) struct TileRenderInfo<'a> {
    pub(super) tile: Rect,
    pub(super) participant: &'a CallParticipantView,
    pub(super) is_self: bool,
    pub(super) effective_mic_gain: f32,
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
        video_textures.draw_frame(list, tile, frame, true, 10.0, 1.0);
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
        let av_top_pad = 4.0;
        let av_bottom_limit = (tile.bottom() - 34.0).max(tile.y + av_top_pad);
        let max_av = (av_bottom_limit - (tile.y + av_top_pad))
            .min(tile.w - 16.0)
            .max(0.0);
        let av_sz = (tile.h * 0.36).clamp(40.0, 64.0).min(max_av);
        if av_sz >= 18.0 {
            let ax = tile.x + (tile.w - av_sz) * 0.5;
            let ay = (tile.y + (tile.h - av_sz) * 0.46)
                .min(av_bottom_limit - av_sz)
                .max(tile.y + av_top_pad);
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
        }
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

pub(super) struct VolumePopoverView<'a> {
    pub(super) pop_rect: Rect,
    pub(super) slider_rect: Rect,
    pub(super) title: &'a str,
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
        title,
        gain,
        scale,
    } = view;
    let s = safe_scale(scale);
    draw_card_with_fill(list, pop_rect, 10.0, palette::SURFACE, palette::BORDER, s);

    let pct = (gain.clamp(0.0, 2.0) * 100.0).round() as u32;
    draw_text(
        list,
        ts,
        (pop_rect.x + 14.0, pop_rect.y + 12.0),
        (pop_rect.w - 72.0).max(60.0),
        title,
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

pub(crate) fn cover_uv(dst_w: f32, dst_h: f32, src_w: f32, src_h: f32) -> [f32; 4] {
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

pub(super) struct GroupBannerRenderInfo<'a> {
    pub(super) layout: &'a GroupCallBannerLayout,
    pub(super) snapshot: &'a AppStateSnapshot,
    pub(super) summary: &'a CallSummaryDto,
    pub(super) audio_state: ButtonState,
    pub(super) video_state: ButtonState,
    pub(super) scale: f32,
}

pub(super) fn render_group_banner(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    info: GroupBannerRenderInfo<'_>,
) {
    let s = safe_scale(info.scale);
    let rect = info.layout.banner_rect;
    list.rect(rect, palette::SURFACE);
    list.rect(
        snap_rect(Rect::new(rect.x, rect.bottom() - 1.0, rect.w, 1.0), s),
        palette::BORDER,
    );

    let dot = snap_rect(
        Rect::new(rect.x + 16.0, rect.y + (rect.h - 10.0) * 0.5, 10.0, 10.0),
        s,
    );
    list.rounded_rect(dot, [5.0; 4], palette::SUCCESS);

    let label = group_banner_label(info.summary);
    let tx = snap_dp(dot.right() + 10.0, s);
    let text_w = (info.layout.join_audio_rect.x - 10.0 - tx).max(0.0);
    if text_w >= 8.0 {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(&label, TextStyle::sans_bold(13.5, palette::TEXT).ellipsis());
        if info.snapshot.livekit_degraded {
            p.push(
                " · LiveKit ограничен",
                TextStyle::sans(12.5, palette::WARNING).ellipsis(),
            );
        }
        p.layout(ts, text_w, s);
        ts.draw_paragraph(
            list,
            &p,
            tx,
            snap_dp(rect.y + ((rect.h - p.height_dp()) * 0.5).max(4.0), s),
        );
    }

    draw_button(
        list,
        ts,
        icons,
        info.layout.join_audio_rect,
        Button {
            label: "Присоединиться",
            icon: Some(Icon::Phone),
            style: ButtonStyle::Success,
            state: info.audio_state,
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        info.layout.join_video_rect,
        Button {
            label: "С камерой",
            icon: Some(Icon::Video),
            style: ButtonStyle::Secondary,
            state: info.video_state,
        },
        s,
    );
}

pub(super) struct IncomingOverlayRenderInfo<'a> {
    pub(super) layout: &'a IncomingCallLayout,
    pub(super) snapshot: &'a AppStateSnapshot,
    pub(super) incoming: &'a IncomingCallState,
    pub(super) audio_state: ButtonState,
    pub(super) video_state: ButtonState,
    pub(super) decline_state: ButtonState,
    pub(super) scale: f32,
}

pub(super) fn render_incoming_overlay(
    ctx: &mut RenderCtx<'_>,
    info: IncomingOverlayRenderInfo<'_>,
) {
    let list = &mut *ctx.list;
    let ts = &mut *ctx.ts;
    let icons = &mut *ctx.icons;
    let s = safe_scale(info.scale);
    let card = info.layout.card_rect;
    draw_card(list, card, 12.0, s);

    let av = srect(card.x + 14.0, card.y + 14.0, 38.0, 38.0, s);
    let av_hash = resolve_user_avatar_hash(
        info.snapshot,
        Some(info.incoming.chat_id),
        info.incoming.caller_id,
    );
    draw_user_avatar(
        list,
        ts,
        ctx.avatars,
        info.snapshot,
        UserAvatarSpec {
            rect: av,
            display_name: &info.incoming.caller_name,
            user_id: info.incoming.caller_id,
            avatar_hash: av_hash,
            is_group: false,
            scale: s,
        },
    );

    let tx = av.right() + 12.0;
    let tw = (card.right() - 14.0 - tx).max(80.0);
    let title = format!("Входящий звонок · {}", info.incoming.caller_name);
    draw_text(
        list,
        ts,
        (tx, card.y + 14.0),
        tw,
        &title,
        TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
        s,
    );
    let (sub_text, sub_col) = if info.snapshot.livekit_degraded {
        ("LiveKit недоступен", palette::WARNING)
    } else if info.incoming.with_video {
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

    draw_button(
        list,
        ts,
        icons,
        info.layout.accept_audio_rect,
        Button {
            label: "Принять",
            icon: Some(Icon::Phone),
            style: ButtonStyle::Success,
            state: info.audio_state,
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        info.layout.accept_video_rect,
        Button {
            label: "С камерой",
            icon: Some(Icon::Video),
            style: ButtonStyle::Secondary,
            state: info.video_state,
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        info.layout.decline_rect,
        Button {
            label: "",
            icon: Some(Icon::Close),
            style: ButtonStyle::Danger,
            state: info.decline_state,
        },
        s,
    );
}

pub(super) fn handle_volume_popover_event(
    volume_popover: &mut Option<VolumePopoverState>,
    layout: &CallPanelLayout,
    me_id: Option<Uuid>,
    event: &UiInputEvent,
    actions: &mut Vec<UiAction>,
) -> bool {
    let emit_volume = |target: VolumeTarget, gain: f32, actions: &mut Vec<UiAction>| match target {
        VolumeTarget::Voice(user_id) if me_id == Some(user_id) => {
            actions.push(UiAction::Core(CoreCommand::SetMicGain(gain)));
        }
        VolumeTarget::Voice(user_id) => {
            actions.push(UiAction::Core(CoreCommand::SetPeerVolume { user_id, gain }));
        }
        VolumeTarget::Screen(user_id) => {
            actions.push(UiAction::Core(CoreCommand::SetScreenShareVolume {
                user_id,
                gain,
            }));
        }
    };
    match event {
        UiInputEvent::KeyDown {
            key: KeyCode::Escape,
            ..
        } => {
            *volume_popover = None;
            true
        }
        UiInputEvent::FocusChanged(false) => {
            if let Some(pop) = volume_popover.as_mut() {
                pop.dragging = false;
            }
            false
        }
        UiInputEvent::MouseMove { x_dp, y_dp } => {
            let dragging = volume_popover.as_ref().is_some_and(|p| p.dragging);
            if dragging
                && let (Some(slider), Some(pop)) =
                    (layout.popover_slider_rect, volume_popover.as_ref())
            {
                emit_volume(pop.target, slider_x_to_gain(*x_dp, slider), actions);
                return true;
            }
            layout
                .popover_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
        }
        UiInputEvent::Scroll { x_dp, y_dp, .. } => {
            volume_popover.as_ref().is_some_and(|p| p.dragging)
                || layout
                    .popover_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } => {
            let Some(pop_rect) = layout.popover_rect else {
                return false;
            };
            if rect_contains(pop_rect, *x_dp, *y_dp) {
                if let Some(slider) = layout.popover_slider_rect {
                    let hit = Rect::new(
                        slider.x - 6.0,
                        slider.y - 10.0,
                        slider.w + 12.0,
                        slider.h + 20.0,
                    );
                    if rect_contains(hit, *x_dp, *y_dp)
                        && let Some(pop) = volume_popover.as_mut()
                    {
                        pop.dragging = true;
                        emit_volume(pop.target, slider_x_to_gain(*x_dp, slider), actions);
                    }
                }
                return true;
            }
            *volume_popover = None;
            true
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp,
            y_dp,
            ..
        } => {
            if let Some(pop) = volume_popover.as_mut()
                && pop.dragging
            {
                pop.dragging = false;
                return true;
            }
            layout
                .popover_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
        }
        _ => false,
    }
}

pub(super) struct ScreenMenuUiState<'a> {
    pub(super) open: &'a mut bool,
    pub(super) hovered: &'a mut Option<CallButton>,
    pub(super) pressed: &'a mut Option<CallButton>,
}

pub(super) fn handle_screen_menu_event(
    menu: ScreenMenuUiState<'_>,
    layout: &CallPanelLayout,
    update_disabled: bool,
    event: &UiInputEvent,
    actions: &mut Vec<UiAction>,
    outcome: &mut CallPanelOutcome,
) -> bool {
    let ScreenMenuUiState {
        open: screen_menu_open,
        hovered: hovered_button,
        pressed: pressed_button,
    } = menu;
    let hit_item = |x: f32, y: f32| -> Option<CallButton> {
        if !update_disabled
            && layout
                .screen_menu_update_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            Some(CallButton::ScreenMenuUpdate)
        } else if layout
            .screen_menu_stop_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            Some(CallButton::ScreenMenuStop)
        } else {
            None
        }
    };
    match event {
        UiInputEvent::KeyDown {
            key: KeyCode::Escape,
            ..
        } => {
            *screen_menu_open = false;
            true
        }
        UiInputEvent::MouseMove { x_dp, y_dp } => {
            if layout
                .screen_menu_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
            {
                *hovered_button = hit_item(*x_dp, *y_dp);
                return true;
            }
            false
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } => {
            if layout
                .screen_menu_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
            {
                *pressed_button = hit_item(*x_dp, *y_dp);
                return true;
            }
            *screen_menu_open = false;
            true
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp,
            y_dp,
            ..
        } => {
            let was = *pressed_button;
            if matches!(
                was,
                Some(CallButton::ScreenMenuUpdate | CallButton::ScreenMenuStop)
            ) {
                *pressed_button = None;
                let clicked = hit_item(*x_dp, *y_dp).filter(|h| Some(*h) == was);
                if let Some(btn) = clicked {
                    match btn {
                        CallButton::ScreenMenuUpdate if !update_disabled => {
                            *screen_menu_open = false;
                            *outcome = CallPanelOutcome::OpenScreenSharePickerUpdate;
                            actions.push(UiAction::Core(CoreCommand::RefreshScreenSources));
                        }
                        CallButton::ScreenMenuStop => {
                            *screen_menu_open = false;
                            actions.push(UiAction::Core(CoreCommand::StopScreenShare));
                        }
                        _ => {}
                    }
                }
                return true;
            }
            false
        }
        _ => false,
    }
}

pub(super) struct ActiveCallBodyInfo<'a> {
    pub(super) layout: &'a CallPanelLayout,
    pub(super) snapshot: &'a AppStateSnapshot,
    pub(super) call: &'a ActiveCallState,
    pub(super) view_mode: CallViewMode,
    pub(super) fullscreen: bool,
    pub(super) strip_collapsed: bool,
    pub(super) density: ControlBarDensity,
    pub(super) hovered_button: Option<CallButton>,
    pub(super) pressed_button: Option<CallButton>,
    pub(super) hovered_volume_target: Option<VolumeTarget>,
    pub(super) active_popover_target: Option<VolumeTarget>,
    pub(super) scale: f32,
}

pub(super) fn render_active_call_body(ctx: &mut CallRenderCtx<'_>, info: ActiveCallBodyInfo<'_>) {
    let s = safe_scale(info.scale);
    let call = info.call;
    let snapshot = info.snapshot;
    let layout = info.layout;
    let me_id = snapshot.me.as_ref().map(|m| m.id);
    let self_mic_gain = effective_mic_gain(snapshot);
    let voice_tag = match snapshot.settings.voice_mode {
        VoiceMode::Vad { .. } => "VAD",
        VoiceMode::PushToTalk { active: true } => "PTT · в эфире",
        VoiceMode::PushToTalk { active: false } => "PTT",
    };

    if let (CallViewMode::Focus(focused), Some(bar_rect), Some(grid_btn), Some(fs_btn)) = (
        info.view_mode,
        layout.focus_bar_rect,
        layout.focus_grid_btn_rect,
        layout.focus_fullscreen_btn_rect,
    ) {
        let (title, quality, is_live) = match focused {
            CallTile::Participant(uid) => {
                let name = call
                    .participants
                    .iter()
                    .find(|p| p.user_id == uid)
                    .map(|p| p.display_name.as_str())
                    .unwrap_or("Участник");
                (name.to_string(), None, false)
            }
            CallTile::ScreenShare { user_id, is_local } => {
                let name = call
                    .participants
                    .iter()
                    .find(|p| p.user_id == user_id)
                    .map(|p| p.display_name.as_str())
                    .unwrap_or("Участник");
                let (w, h, fps) = if is_local {
                    call.local_screen_share
                        .as_ref()
                        .map(|st| (st.width, st.height, st.fps))
                        .unwrap_or((0, 0, 0))
                } else {
                    call.participants
                        .iter()
                        .find(|p| p.user_id == user_id)
                        .map(|p| (p.screen_width, p.screen_height, p.screen_fps))
                        .unwrap_or((0, 0, 0))
                };
                (
                    format!("Экран {name}"),
                    format_screen_quality_badge(w, h, fps),
                    true,
                )
            }
        };
        render_focus_top_bar(
            ctx.list,
            ctx.ts,
            ctx.icons,
            FocusTopBarInfo {
                bar_rect,
                grid_btn_rect: grid_btn,
                fullscreen_btn_rect: fs_btn,
                strip_toggle_btn_rect: layout.focus_strip_toggle_btn_rect,
                title: &title,
                quality_badge: quality.as_deref(),
                is_live,
                is_fullscreen: info.fullscreen,
                strip_collapsed: info.strip_collapsed,
                grid_hovered: info.hovered_button == Some(CallButton::FocusGrid),
                grid_pressed: info.pressed_button == Some(CallButton::FocusGrid),
                fs_hovered: info.hovered_button == Some(CallButton::FocusFullscreen),
                fs_pressed: info.pressed_button == Some(CallButton::FocusFullscreen),
                strip_hovered: info.hovered_button == Some(CallButton::FocusStripToggle),
                strip_pressed: info.pressed_button == Some(CallButton::FocusStripToggle),
                scale: s,
            },
        );
    }

    let focused_in_strip = |idx: usize| matches!(info.view_mode, CallViewMode::Focus(_)) && idx > 0;
    for (idx, (tile_id, tile)) in layout.call_tile_rects.iter().copied().enumerate() {
        let compact = focused_in_strip(idx);
        match tile_id {
            CallTile::Participant(uid) => {
                let Some(p) = call
                    .participants
                    .iter()
                    .find(|p| p.user_id == uid && is_visible_call_participant(p))
                else {
                    continue;
                };
                let is_self = me_id == Some(p.user_id);
                let slot = if is_self {
                    VideoSlot::LocalPreview
                } else {
                    VideoSlot::Remote(p.user_id)
                };
                let vol_rect = (!compact)
                    .then(|| {
                        layout
                            .volume_btn_rects
                            .iter()
                            .find(|(id, _)| *id == uid)
                            .map(|(_, r)| *r)
                    })
                    .flatten();
                let target = VolumeTarget::Voice(p.user_id);
                let vol_hovered = info.hovered_volume_target == Some(target)
                    || info.active_popover_target == Some(target);
                render_participant_tile(
                    ctx,
                    snapshot,
                    TileRenderInfo {
                        tile,
                        participant: p,
                        is_self,
                        effective_mic_gain: self_mic_gain,
                        voice_tag,
                        slot,
                        vol_rect,
                        vol_hovered,
                        scale: s,
                    },
                );
            }
            CallTile::ScreenShare { user_id, is_local } => {
                let participant = call.participants.iter().find(|p| p.user_id == user_id);
                let display_name = participant
                    .map(|p| p.display_name.as_str())
                    .or_else(|| {
                        is_local
                            .then(|| snapshot.me.as_ref().map(|m| m.display_name.as_str()))
                            .flatten()
                    })
                    .unwrap_or("Участник");
                let (w, h, fps) = if is_local {
                    call.local_screen_share
                        .as_ref()
                        .map(|st| (st.width, st.height, st.fps))
                        .unwrap_or((0, 0, 0))
                } else {
                    participant
                        .map(|p| (p.screen_width, p.screen_height, p.screen_fps))
                        .unwrap_or((0, 0, 0))
                };
                let slot = if is_local {
                    VideoSlot::LocalScreen
                } else {
                    VideoSlot::RemoteScreen(user_id)
                };
                let target = VolumeTarget::Screen(user_id);
                let vol_rect = (!compact && !is_local)
                    .then(|| {
                        layout
                            .target_volume_btn_rects
                            .iter()
                            .find(|(t, _)| *t == target)
                            .map(|(_, r)| *r)
                    })
                    .flatten();
                let vol_hovered = info.hovered_volume_target == Some(target)
                    || info.active_popover_target == Some(target);
                render_screen_tile(
                    ctx.list,
                    ctx.ts,
                    ctx.icons,
                    ctx.video_textures,
                    ScreenTileRenderInfo {
                        tile,
                        display_name,
                        is_local,
                        width: w,
                        height: h,
                        fps,
                        frame: ctx.video_frames.get(&slot),
                        vol_rect,
                        screen_local_volume: participant
                            .map(|p| p.screen_local_volume)
                            .unwrap_or(1.0),
                        vol_hovered,
                        compact,
                        scale: s,
                    },
                );
            }
        }
    }

    let list = &mut *ctx.list;
    let ts = &mut *ctx.ts;
    let icons = &mut *ctx.icons;

    if let (Some(reason), Some(banner_r), Some(enable_r), Some(dismiss_r)) = (
        call.local_screen_share
            .as_ref()
            .and_then(|st| st.audio_warning.as_deref())
            .filter(|w| !w.is_empty()),
        layout.audio_warning_rect,
        layout.audio_warning_enable_btn_rect,
        layout.audio_warning_dismiss_btn_rect,
    ) {
        render_audio_warning_banner(
            list,
            ts,
            icons,
            AudioWarningBannerInfo {
                banner_rect: banner_r,
                enable_rect: enable_r,
                dismiss_rect: dismiss_r,
                reason,
                enable_state: ButtonState {
                    hovered: info.hovered_button == Some(CallButton::AudioWarningEnable),
                    pressed: info.pressed_button == Some(CallButton::AudioWarningEnable),
                    disabled: false,
                },
                dismiss_state: ButtonState {
                    hovered: info.hovered_button == Some(CallButton::AudioWarningDismiss),
                    pressed: info.pressed_button == Some(CallButton::AudioWarningDismiss),
                    disabled: false,
                },
                scale: s,
            },
        );
    }

    let no_camera = snapshot.cameras.is_empty();
    let screen_active = call.local_screen_share.is_some();
    let toggle_style = |active, on_style| {
        if active {
            on_style
        } else {
            ButtonStyle::Secondary
        }
    };
    let (mute_lbl, deafen_lbl, cam_lbl, screen_lbl, leave_lbl) = match info.density {
        ControlBarDensity::Full => (
            "Микрофон",
            "Звук",
            if no_camera && !call.camera_on {
                "Нет камеры"
            } else {
                "Камера"
            },
            if screen_active {
                "В эфире"
            } else {
                "Экран"
            },
            "Выйти",
        ),
        ControlBarDensity::Compact => ("Мик", "Звук", "Кам", "Экран", "Выйти"),
        ControlBarDensity::IconOnly => ("", "", "", "", ""),
    };
    let controls = [
        (
            layout.mute_btn_rect,
            CallButton::Mute,
            mute_lbl,
            if call.muted { Icon::MicOff } else { Icon::Mic },
            toggle_style(call.muted, ButtonStyle::Danger),
            false,
        ),
        (
            layout.deafen_btn_rect,
            CallButton::Deafen,
            deafen_lbl,
            if call.deafened {
                Icon::HeadphonesOff
            } else {
                Icon::Headphones
            },
            toggle_style(call.deafened, ButtonStyle::Danger),
            false,
        ),
        (
            layout.camera_btn_rect,
            CallButton::Camera,
            cam_lbl,
            if call.camera_on {
                Icon::Video
            } else {
                Icon::VideoOff
            },
            toggle_style(call.camera_on, ButtonStyle::Primary),
            no_camera && !call.camera_on,
        ),
        (
            layout.screen_share_btn_rect,
            CallButton::ScreenShare,
            screen_lbl,
            Icon::Monitor,
            toggle_style(screen_active, ButtonStyle::Primary),
            false,
        ),
        (
            layout.leave_btn_rect,
            CallButton::Leave,
            leave_lbl,
            Icon::PhoneOff,
            ButtonStyle::Danger,
            false,
        ),
    ];
    for (rect_opt, id, label, icon, style, disabled) in controls {
        if let Some(r) = rect_opt {
            draw_button(
                list,
                ts,
                icons,
                r,
                Button {
                    label,
                    icon: Some(icon),
                    style,
                    state: ButtonState {
                        hovered: info.hovered_button == Some(id),
                        pressed: info.pressed_button == Some(id),
                        disabled,
                    },
                },
                s,
            );
        }
    }
    if let Some(r) = layout.settings_btn_rect {
        let style = IconPillStyle {
            hovered: info.hovered_button == Some(CallButton::Settings),
            pressed: info.pressed_button == Some(CallButton::Settings),
            color: palette::TEXT_SECONDARY,
        };
        draw_icon_pill(list, ts, icons, r, Icon::Settings, style);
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
            call_layout.focus_grid_btn_rect,
            call_layout.focus_fullscreen_btn_rect,
            call_layout.focus_strip_toggle_btn_rect,
            call_layout.audio_warning_enable_btn_rect,
            call_layout.audio_warning_dismiss_btn_rect,
            call_layout.mute_btn_rect,
            call_layout.deafen_btn_rect,
            call_layout.screen_share_btn_rect,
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
        for (_, rect) in &call_layout.target_volume_btn_rects {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for (tile, rect) in &call_layout.call_tile_rects {
            let is_focused_stage =
                matches!(panel.view_mode(), CallViewMode::Focus(focused) if focused == *tile);
            apply_pointer_cursor(*rect, pointer, is_focused_stage, &mut cursor);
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
/// (incoming DM call card, participant context menu, volume popover, or screen menu).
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
        if panel.is_screen_menu_open()
            && call_layout
                .screen_menu_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            let mut cursor = UiCursor::Default;
            for rect in [
                call_layout.screen_menu_update_rect,
                call_layout.screen_menu_stop_rect,
            ]
            .into_iter()
            .flatten()
            {
                apply_pointer_cursor(rect, pointer, false, &mut cursor);
            }
            return Some(cursor);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::traits::YuvI420Frame;
    use rudis_draw::{DrawCmd, QuadKind};
    use std::f32::consts::{FRAC_PI_2, PI};
    use std::sync::Arc;

    fn mk_yuv(w: u32, h: u32, rot: u16, mirror: bool) -> UiVideoFrame {
        let c = w.div_ceil(2) as usize * h.div_ceil(2) as usize;
        let yuv = YuvI420Frame {
            width: w,
            height: h,
            y: Arc::from(vec![128u8; (w * h) as usize]),
            u: Arc::from(vec![128u8; c]),
            v: Arc::from(vec![128u8; c]),
            color_space: VideoColorSpace::Bt709Full,
        };
        UiVideoFrame {
            yuv_i420: Some(Arc::new(yuv)),
            premul_rgba: Arc::from([]),
            ..mk_rgba(1, w, h, rot, mirror)
        }
    }

    fn mk_rgba(ver: u64, w: u32, h: u32, rot: u16, mirror: bool) -> UiVideoFrame {
        UiVideoFrame {
            slot: VideoSlot::LocalPreview,
            version: ver,
            width: w,
            height: h,
            premul_rgba: Arc::from(vec![255u8; (w * h * 4) as usize]),
            yuv_i420: None,
            rotation_deg: rot,
            mirror,
        }
    }

    fn draw_one(pool: &mut VideoTexturePool, r: Rect, f: &UiVideoFrame, cover: bool) -> DrawList {
        let mut list = DrawList::new();
        list.begin(600, 600, 1.0, None);
        pool.draw_frame(&mut list, r, f, cover, 6.0, 1.0);
        list
    }

    #[test]
    fn test_video_pool_reset_gpu_forces_reupload_on_same_version() {
        let (mut pool, mut list) = (VideoTexturePool::new(), DrawList::new());
        let (rgba, mut yuv) = (mk_rgba(7, 4, 4, 0, false), mk_yuv(5, 3, 0, false));
        (yuv.slot, yuv.version) = (VideoSlot::Remote(Uuid::from_u128(1)), 11);
        let r = Rect::new(0.0, 0.0, 100.0, 100.0);
        for (i, reset) in [(0, false), (1, false), (2, true)] {
            if reset {
                pool.reset_gpu();
            }
            list.begin(200, 200, 1.0, None);
            pool.draw_frame(&mut list, r, &rgba, true, 0.0, 1.0);
            pool.draw_frame(&mut list, r, &yuv, true, 0.0, 1.0);
            let up_r = list
                .cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::UploadTexture(_)));
            let up_y = list
                .cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::UploadYuvI420(_)));
            let free = list
                .cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::FreeTexture(_)));
            assert!(up_r == (i != 1) && up_y == (i != 1) && !free);
        }
    }

    #[test]
    fn test_video_pool_draw_frame_yuv_and_mirror() {
        let (r, f) = (Rect::new(10.0, 20.0, 100.0, 100.0), mk_yuv(15, 9, 0, true));
        let list = draw_one(&mut VideoTexturePool::new(), r, &f, true);
        assert!(
            list.cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::UploadYuvI420(_)))
        );
        let (q, exp) = (list.quads()[0], cover_uv(100.0, 100.0, 15.0, 9.0));
        assert_eq!(q.kind(), QuadKind::YuvI420);
        assert_eq!(q.params[7] as u32, YuvColorSpace::Bt709Full as u32);
        assert!((q.uv[0] - exp[2]).abs() < 1e-5 && (q.uv[2] - exp[0]).abs() < 1e-5);
        assert!((q.uv[1] - exp[1]).abs() < 1e-5 && (q.uv[3] - exp[3]).abs() < 1e-5);
    }

    #[test]
    fn test_video_pool_draw_frame_rotation_90_270_with_mirror() {
        let r = Rect::new(20.0, 40.0, 200.0, 100.0);
        let exp = cover_uv(100.0, 200.0, 640.0, 480.0);
        for (deg, angle) in [(90u16, FRAC_PI_2), (270u16, 3.0 * FRAC_PI_2)] {
            let f = mk_yuv(640, 480, deg, true);
            let q = draw_one(&mut VideoTexturePool::new(), r, &f, true).quads()[0];
            assert_eq!(q.kind(), QuadKind::YuvI420);
            assert!((q.rect[0] - 70.0).abs() < 1e-3 && (q.rect[1] + 10.0).abs() < 1e-3);
            assert!((q.rect[2] - 100.0).abs() < 1e-3 && (q.rect[3] - 200.0).abs() < 1e-3);
            assert!((q.params[6] - angle).abs() < 1e-5);
            assert!((q.uv[0] - exp[0]).abs() < 1e-5 && (q.uv[2] - exp[2]).abs() < 1e-5);
            assert!((q.uv[1] - exp[3]).abs() < 1e-5 && (q.uv[3] - exp[1]).abs() < 1e-5);
        }
    }

    #[test]
    fn test_video_pool_draw_frame_rgba_fallback() {
        let (mut pool, r) = (VideoTexturePool::new(), Rect::new(0.0, 0.0, 120.0, 80.0));
        for (f, angle, uv) in [
            (mk_rgba(1, 16, 16, 0, false), 0.0, [0.0, 0.0, 1.0, 1.0]),
            (mk_rgba(2, 16, 16, 180, true), PI, [1.0, 0.0, 0.0, 1.0]),
        ] {
            let q = draw_one(&mut pool, r, &f, false).quads()[0];
            assert!(q.kind() == QuadKind::Image && (q.params[6] - angle).abs() < 1e-5);
            assert_eq!(q.uv, uv);
        }
    }

    #[test]
    fn test_video_pool_draw_frame_invalid_dims_or_buffers_no_panic() {
        let (mut pool, mut list) = (VideoTexturePool::new(), DrawList::new());
        let r = Rect::new(0.0, 0.0, 100.0, 100.0);
        list.begin(200, 200, 1.0, None);
        let mut bad = [
            mk_rgba(1, 0, 10, 0, false),
            mk_rgba(2, 4, 4, 0, false),
            mk_yuv(4, 4, 90, true),
        ];
        bad[1].premul_rgba = Arc::from([1u8, 2, 3]);
        if let Some(y) = bad[2].yuv_i420.as_mut() {
            Arc::make_mut(y).y = Arc::from(vec![0u8; 8]);
        }
        for f in &bad {
            pool.draw_frame(&mut list, r, f, true, 0.0, 1.0);
        }
        assert!(list.quads().is_empty() && list.cmds().is_empty());
        assert!(pool.texture_id(VideoSlot::LocalPreview).is_none());
    }
}
