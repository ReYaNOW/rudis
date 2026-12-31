//! Draggable 6dp horizontal call-panel splitter, Discord-style screen-share tiles,
//! Focus/Fullscreen layout helpers, compact control bar, active screen menu,
//! and audio warning banner.

use std::time::{Duration, Instant};

use rudis_core::traits::UiVideoFrame;
use rudis_core::ui_contract::{
    ActiveCallState, ClientSettingsView, ConnectionQuality, CoreCommand,
};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::CallParticipantState;
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::call_panel::{VideoTexturePool, draw_text};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, draw_card_with_fill, rect_contains, safe_scale,
    snap_dp, snap_rect,
};
use crate::{ElementState, MouseButtonKind, UiAction, UiInputEvent, Viewport};

/// Height of the draggable horizontal splitter bar between the expanded call panel and chat feed.
pub const CALL_SPLITTER_HEIGHT_DP: f32 = 6.0;

/// Debounce window before leaving Focus mode when a focused tile disappears (e.g. live republish).
pub const FOCUS_LOST_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Height of the Focus mode top header row inside the call stage.
pub const FOCUS_TOP_BAR_H: f32 = 34.0;

/// Height of the collapsible thumbnail strip at the bottom of Focus mode.
pub const FOCUS_STRIP_H: f32 = 84.0;

/// Height of the compact amber `audio_warning` banner above call controls.
pub const AUDIO_WARNING_BANNER_H: f32 = 34.0;

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);
const SCREEN_MENU_W: f32 = 236.0;
const SCREEN_MENU_H: f32 = 84.0;

/// Unified tile identity in the Discord-style call grid and focus strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallTile {
    Participant(Uuid),
    ScreenShare { user_id: Uuid, is_local: bool },
}

/// Active call display mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallViewMode {
    #[default]
    Grid,
    Focus(CallTile),
}

/// Target audio stream controlled by the local volume popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VolumeTarget {
    Voice(Uuid),
    Screen(Uuid),
}

impl VolumeTarget {
    pub fn user_id(self) -> Uuid {
        match self {
            Self::Voice(id) | Self::Screen(id) => id,
        }
    }
}

/// Responsive density mode for the 6-button call control bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlBarDensity {
    #[default]
    Full,
    Compact,
    IconOnly,
}

impl ControlBarDensity {
    pub fn is_compact(self) -> bool {
        !matches!(self, Self::Full)
    }
}

/// Computed rectangles and density for the 6-button call control bar.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ControlBarLayout {
    pub mute: Rect,
    pub deafen: Rect,
    pub camera: Rect,
    pub screen_share: Rect,
    pub settings: Rect,
    pub leave: Rect,
    pub density: ControlBarDensity,
}

/// Computed layout for Focus mode inside `grid_rect`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusLayout {
    pub bar_rect: Rect,
    pub grid_btn_rect: Rect,
    pub fullscreen_btn_rect: Rect,
    pub strip_toggle_btn_rect: Option<Rect>,
    pub stage_rect: Rect,
    pub strip_rect: Option<Rect>,
    pub strip_tiles: Vec<(CallTile, Rect)>,
}

/// Builds the ordered list of call tiles: joined participants first, then local and remote screens.
pub fn build_call_tiles(call: &ActiveCallState, me_id: Option<Uuid>) -> Vec<CallTile> {
    let mut tiles = Vec::with_capacity(call.participants.len() + 2);
    for p in &call.participants {
        if p.state == CallParticipantState::Joined {
            tiles.push(CallTile::Participant(p.user_id));
        }
    }
    if call.local_screen_share.is_some()
        && let Some(mid) = me_id
    {
        tiles.push(CallTile::ScreenShare {
            user_id: mid,
            is_local: true,
        });
    }
    for p in &call.participants {
        if p.state == CallParticipantState::Joined && p.screen_sharing && me_id != Some(p.user_id) {
            tiles.push(CallTile::ScreenShare {
                user_id: p.user_id,
                is_local: false,
            });
        }
    }
    tiles
}

/// Computes an aspect-preserving `contain` destination rectangle centered inside `dst`.
/// Never crops video edges; always snaps to integer pixel coordinates.
pub fn contain_rect(dst: Rect, src_w: f32, src_h: f32, scale: f32) -> Rect {
    let s = safe_scale(scale);
    if dst.w <= 0.0 || dst.h <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return snap_rect(dst, s);
    }
    let src_ar = src_w / src_h;
    let dst_ar = dst.w / dst.h;
    let (w, h) = if src_ar > dst_ar {
        (dst.w, (dst.w / src_ar).min(dst.h))
    } else {
        ((dst.h * src_ar).min(dst.w), dst.h)
    };
    let x = dst.x + (dst.w - w) * 0.5;
    let y = dst.y + (dst.h - h) * 0.5;
    snap_rect(Rect::new(x, y, w.max(1.0), h.max(1.0)), s)
}

/// Formats the resolution/FPS quality badge for a screen share tile.
/// Never emits `"0 FPS"`: when `fps == 0`, only resolution is returned (or `None`).
pub fn format_screen_quality_badge(width: u32, height: u32, fps: u32) -> Option<String> {
    let _ = width;
    let res = (height > 0).then(|| format!("{height}p"));
    if fps > 0 {
        match res {
            Some(r) => Some(format!("{r} {fps} FPS")),
            None => Some(format!("{fps} FPS")),
        }
    } else {
        res
    }
}

/// Computes responsive rects for the 6 call control buttons so they never clip outside `panel_rect`.
pub fn compute_control_bar_layout(
    panel_rect: Rect,
    ctrl_y: f32,
    no_camera: bool,
    camera_on: bool,
    screen_active: bool,
    scale: f32,
) -> ControlBarLayout {
    let s = safe_scale(scale);
    let btn_h = 34.0;
    let cam_w = if no_camera && !camera_on {
        130.0
    } else {
        106.0
    };
    let screen_w = if screen_active { 108.0 } else { 98.0 };

    let full_widths = [118.0, 88.0, cam_w, screen_w, 36.0, 94.0];
    let full_gap = 8.0;
    let full_total: f32 = full_widths.iter().sum::<f32>() + full_gap * 5.0;

    let compact_widths = [70.0, 66.0, 66.0, 74.0, 34.0, 70.0];
    let compact_gap = 6.0;
    let compact_total: f32 = compact_widths.iter().sum::<f32>() + compact_gap * 5.0;

    let (widths, gap, density) = if panel_rect.w >= full_total + 24.0 {
        (full_widths, full_gap, ControlBarDensity::Full)
    } else if panel_rect.w >= compact_total + 24.0 {
        (compact_widths, compact_gap, ControlBarDensity::Compact)
    } else {
        let icon_gap = 6.0;
        let max_btn_w = ((panel_rect.w - 16.0 - icon_gap * 5.0) / 6.0).clamp(24.0, 36.0);
        ([max_btn_w; 6], icon_gap, ControlBarDensity::IconOnly)
    };

    let total_w: f32 = widths.iter().sum::<f32>() + gap * 5.0;
    let mut x = snap_dp(panel_rect.x + ((panel_rect.w - total_w) * 0.5).max(8.0), s);
    let mut rects = [Rect::default(); 6];
    for (slot, w) in rects.iter_mut().zip(widths) {
        *slot = snap_rect(Rect::new(x, ctrl_y, w, btn_h), s);
        x = snap_dp(x + w + gap, s);
    }

    ControlBarLayout {
        mute: rects[0],
        deafen: rects[1],
        camera: rects[2],
        screen_share: rects[3],
        settings: rects[4],
        leave: rects[5],
        density,
    }
}

/// Computes Focus mode layout (top bar, main stage, and optional collapsible thumbnail strip).
pub fn compute_focus_layout(
    grid_rect: Rect,
    focused: CallTile,
    all_tiles: &[CallTile],
    strip_collapsed: bool,
    scale: f32,
) -> FocusLayout {
    let s = safe_scale(scale);
    let bar_h = FOCUS_TOP_BAR_H.min(grid_rect.h.max(0.0));
    let bar_rect = snap_rect(Rect::new(grid_rect.x, grid_rect.y, grid_rect.w, bar_h), s);

    let compact = grid_rect.w < 500.0;
    let btn_h = (bar_h - 6.0).clamp(0.0, bar_h);
    let btn_y = snap_dp(bar_rect.y + (bar_rect.h - btn_h) * 0.5, s);
    let gap = 6.0;

    let fs_w = if compact { 84.0 } else { 118.0 };
    let grid_w = if compact { 58.0 } else { 74.0 };
    let strip_w = if compact { 60.0 } else { 96.0 };

    let fullscreen_btn_rect = snap_rect(
        Rect::new(
            (bar_rect.right() - fs_w).max(bar_rect.x),
            btn_y,
            fs_w.min(bar_rect.w),
            btn_h,
        ),
        s,
    );
    let grid_btn_rect = snap_rect(
        Rect::new(
            (fullscreen_btn_rect.x - gap - grid_w).max(bar_rect.x),
            btn_y,
            grid_w.min(bar_rect.w),
            btn_h,
        ),
        s,
    );

    let others: Vec<CallTile> = all_tiles
        .iter()
        .copied()
        .filter(|t| *t != focused)
        .collect();
    let strip_toggle_btn_rect =
        if !others.is_empty() && grid_btn_rect.x - bar_rect.x > strip_w + 64.0 {
            Some(snap_rect(
                Rect::new(grid_btn_rect.x - gap - strip_w, btn_y, strip_w, btn_h),
                s,
            ))
        } else {
            None
        };

    let stage_top = snap_dp((bar_rect.bottom() + 6.0).min(grid_rect.bottom()), s);
    let avail_h = (grid_rect.bottom() - stage_top).max(0.0);

    let (stage_rect, strip_rect, strip_tiles) =
        if !strip_collapsed && !others.is_empty() && avail_h >= 136.0 {
            let strip_h = FOCUS_STRIP_H.min((avail_h * 0.32).max(56.0)).floor();
            let stage_h = (avail_h - strip_h - 8.0).max(0.0).floor();
            let stage_r = snap_rect(Rect::new(grid_rect.x, stage_top, grid_rect.w, stage_h), s);
            let strip_y = snap_dp((stage_r.bottom() + 8.0).min(grid_rect.bottom()), s);
            let strip_h_clamped = strip_h.min((grid_rect.bottom() - strip_y).max(0.0));
            let mut strip_r = snap_rect(
                Rect::new(grid_rect.x, strip_y, grid_rect.w, strip_h_clamped),
                s,
            );
            if strip_r.bottom() > grid_rect.bottom() {
                strip_r.h = (grid_rect.bottom() - strip_r.y).max(0.0);
            }

            let count = others.len();
            let t_gap = 8.0;
            let raw_w = (strip_r.w - t_gap * (count.saturating_sub(1) as f32)) / count as f32;
            let tile_w = raw_w.clamp(72.0, 168.0).round();
            let max_fit = (((strip_r.w + t_gap) / (tile_w + t_gap)).floor() as usize).max(1);
            let shown = count.min(max_fit);
            let total_w = shown as f32 * tile_w + (shown.saturating_sub(1) as f32) * t_gap;
            let mut tx = snap_dp(strip_r.x + ((strip_r.w - total_w) * 0.5).max(0.0), s);
            let mut tiles = Vec::with_capacity(shown);
            for tile in others.into_iter().take(shown) {
                tiles.push((
                    tile,
                    snap_rect(Rect::new(tx, strip_r.y, tile_w, strip_r.h), s),
                ));
                tx = snap_dp(tx + tile_w + t_gap, s);
            }
            (stage_r, Some(strip_r), tiles)
        } else {
            let mut stage_r = snap_rect(Rect::new(grid_rect.x, stage_top, grid_rect.w, avail_h), s);
            if stage_r.bottom() > grid_rect.bottom() {
                stage_r.h = (grid_rect.bottom() - stage_r.y).max(0.0);
            }
            (stage_r, None, Vec::new())
        };

    FocusLayout {
        bar_rect,
        grid_btn_rect,
        fullscreen_btn_rect,
        strip_toggle_btn_rect,
        stage_rect,
        strip_rect,
        strip_tiles,
    }
}

/// Computes rectangles for the compact amber `audio_warning` banner above call controls.
pub fn compute_audio_warning_layout(panel_rect: Rect, y: f32, scale: f32) -> (Rect, Rect, Rect) {
    let s = safe_scale(scale);
    let pad = 14.0;
    let banner = snap_rect(
        Rect::new(
            panel_rect.x + pad,
            y,
            (panel_rect.w - pad * 2.0).max(120.0),
            AUDIO_WARNING_BANNER_H,
        ),
        s,
    );
    let btn_h = 24.0;
    let btn_y = snap_dp(banner.y + (banner.h - btn_h) * 0.5, s);
    let dismiss_w = 24.0;
    let dismiss = snap_rect(
        Rect::new(banner.right() - 8.0 - dismiss_w, btn_y, dismiss_w, btn_h),
        s,
    );
    let enable_w = if banner.w < 420.0 { 128.0 } else { 188.0 };
    let enable = snap_rect(
        Rect::new(
            (dismiss.x - 8.0 - enable_w).max(banner.x + 8.0),
            btn_y,
            enable_w.min((dismiss.x - banner.x - 16.0).max(60.0)),
            btn_h,
        ),
        s,
    );
    (banner, enable, dismiss)
}

/// Computes floating menu rectangles anchored above the active `ScreenShare` button.
pub fn compute_screen_menu_layout(anchor: Rect, viewport: Viewport) -> (Rect, Rect, Rect) {
    let s = safe_scale(viewport.scale);
    let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
    let w = SCREEN_MENU_W.min((vw - 24.0).max(180.0));
    let h = SCREEN_MENU_H;
    let x = (anchor.x + (anchor.w - w) * 0.5).clamp(12.0, (vw - w - 12.0).max(12.0));
    let y = (anchor.y - h - 8.0).clamp(12.0, (vh - h - 12.0).max(12.0));
    let menu = snap_rect(Rect::new(x, y, w, h), s);
    let row_h = 34.0;
    let update = snap_rect(
        Rect::new(menu.x + 6.0, menu.y + 6.0, menu.w - 12.0, row_h),
        s,
    );
    let stop = snap_rect(
        Rect::new(menu.x + 6.0, update.bottom() + 4.0, menu.w - 12.0, row_h),
        s,
    );
    (menu, update, stop)
}

/// Parameters for rendering a single screen-share tile.
pub struct ScreenTileRenderInfo<'a> {
    pub tile: Rect,
    pub display_name: &'a str,
    pub is_local: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frame: Option<&'a UiVideoFrame>,
    pub vol_rect: Option<Rect>,
    pub screen_local_volume: f32,
    pub vol_hovered: bool,
    pub compact: bool,
    pub scale: f32,
}

/// Renders a Discord-style screen-share tile (`contain` video, quality + LIVE badges, author pill).
pub fn render_screen_tile(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    video_textures: &mut VideoTexturePool,
    info: ScreenTileRenderInfo<'_>,
) {
    let s = safe_scale(info.scale);
    let tile = snap_rect(info.tile, s);
    let badge_bg = Color::hex(0x161820).with_alpha(0.82);

    list.rounded_rect(tile, [10.0; 4], Color::hex(0x0E1015));

    if let Some(frame) = info.frame
        && frame.width > 0
        && frame.height > 0
    {
        let tex_id = video_textures.bind_frame(list, frame);
        let dst = contain_rect(tile, frame.width as f32, frame.height as f32, s);
        list.image(dst, tex_id, [0.0, 0.0, 1.0, 1.0], 6.0, 1.0);
    } else {
        let icon_sz = if info.compact { 22.0 } else { 32.0 };
        let ix = snap_dp(tile.x + (tile.w - icon_sz) * 0.5, s);
        let iy = snap_dp(
            tile.y + (tile.h - icon_sz) * if info.compact { 0.45 } else { 0.40 },
            s,
        );
        ts.draw_icon(
            list,
            icons,
            Icon::Monitor,
            snap_rect(Rect::new(ix, iy, icon_sz, icon_sz), s),
            palette::TEXT_MUTED,
        );
        if !info.compact && tile.w >= 140.0 && tile.h >= 96.0 {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(
                "Демонстрация экрана",
                TextStyle::sans(11.5, palette::TEXT_MUTED),
            );
            p.layout(ts, (tile.w - 24.0).max(60.0), s);
            let px = snap_dp(
                tile.x + ((tile.w - p.max_line_width_px() / s) * 0.5).max(8.0),
                s,
            );
            ts.draw_paragraph(list, &p, px, snap_dp(iy + icon_sz + 8.0, s));
        }
    }

    // Top-right red "В ЭФИРЕ" badge and optional quality badge (e.g. "720p 60 FPS").
    let live_label = if info.compact {
        "LIVE"
    } else {
        "В ЭФИРЕ"
    };
    let mut live_p = Paragraph::new(Wrap::Words);
    live_p.push(live_label, TextStyle::sans_bold(10.0, palette::TEXT));
    live_p.layout(ts, 80.0, s);
    let live_w = (live_p.max_line_width_px() / s + 12.0).clamp(36.0, (tile.w - 16.0).max(36.0));
    let live_h = 20.0;
    let live_r = snap_rect(
        Rect::new(tile.right() - 8.0 - live_w, tile.y + 8.0, live_w, live_h),
        s,
    );
    list.rounded_rect(live_r, [5.0; 4], palette::ERROR);
    ts.draw_paragraph(
        list,
        &live_p,
        snap_dp(
            live_r.x + ((live_r.w - live_p.max_line_width_px() / s) * 0.5).max(4.0),
            s,
        ),
        snap_dp(
            live_r.y + ((live_r.h - live_p.height_dp()) * 0.5).max(2.0),
            s,
        ),
    );

    if !info.compact
        && let Some(q_text) = format_screen_quality_badge(info.width, info.height, info.fps)
    {
        let mut qp = Paragraph::new(Wrap::Words);
        qp.push(&q_text, TextStyle::mono(10.5, palette::TEXT_SECONDARY));
        qp.layout(ts, 120.0, s);
        let qw = (qp.max_line_width_px() / s + 12.0).clamp(36.0, 116.0);
        let qx = live_r.x - 6.0 - qw;
        if qx >= tile.x + 8.0 {
            let qr = snap_rect(Rect::new(qx, tile.y + 8.0, qw, live_h), s);
            list.rounded_rect(qr, [5.0; 4], badge_bg);
            ts.draw_paragraph(
                list,
                &qp,
                snap_dp(qr.x + 6.0, s),
                snap_dp(qr.y + ((qr.h - qp.height_dp()) * 0.5).max(2.0), s),
            );
        }
    }

    // Bottom-left pill: monitor icon + sharer name.
    let label = if info.is_local {
        format!("{} (Вы)", info.display_name)
    } else {
        info.display_name.to_string()
    };
    let right_reserve = if info.vol_rect.is_some() { 86.0 } else { 16.0 };
    let max_pill_w = (tile.w - right_reserve).max(48.0);
    let mut name_p = Paragraph::new(Wrap::Words);
    name_p.push(&label, TextStyle::sans(11.5, palette::TEXT).ellipsis());
    name_p.layout(ts, (max_pill_w - 28.0).max(24.0), s);
    let pill_w = (name_p.max_line_width_px() / s + 30.0).clamp(48.0, max_pill_w);
    let pill_h = 24.0;
    let pill = snap_rect(
        Rect::new(tile.x + 8.0, tile.bottom() - 8.0 - pill_h, pill_w, pill_h),
        s,
    );
    list.rounded_rect(pill, [6.0; 4], badge_bg);
    ts.draw_icon(
        list,
        icons,
        Icon::Monitor,
        snap_rect(Rect::new(pill.x + 6.0, pill.y + 5.0, 14.0, 14.0), s),
        palette::ACCENT,
    );
    ts.draw_paragraph(
        list,
        &name_p,
        snap_dp(pill.x + 24.0, s),
        snap_dp(pill.y + ((pill.h - name_p.height_dp()) * 0.5).max(2.0), s),
    );

    // Bottom-right volume pill (only for remote screen shares with screen_audio_active).
    if let Some(vr) = info.vol_rect {
        let vol_bg = if info.vol_hovered {
            Color::hex(0x3B3E4D).with_alpha(0.92)
        } else {
            badge_bg
        };
        let fg = if info.vol_hovered {
            palette::TEXT
        } else {
            palette::TEXT_SECONDARY
        };
        list.rounded_rect(vr, [6.0; 4], vol_bg);
        ts.draw_icon(
            list,
            icons,
            Icon::Volume,
            snap_rect(Rect::new(vr.x + 6.0, vr.y + 5.0, 14.0, 14.0), s),
            fg,
        );
        let pct = format!(
            "{}%",
            (info.screen_local_volume.clamp(0.0, 2.0) * 100.0).round() as u32
        );
        draw_text(
            list,
            ts,
            (vr.x + 24.0, vr.y + 5.0),
            (vr.w - 24.0).max(16.0),
            &pct,
            TextStyle::sans(11.5, fg),
            s,
        );
    }

    let border_col = if info.is_local {
        palette::ACCENT.with_alpha(0.75)
    } else {
        palette::BORDER
    };
    list.rounded_rect_border(tile, [10.0; 4], 1.0, border_col);
}

/// Parameters for rendering the Focus mode top bar.
pub struct FocusTopBarInfo<'a> {
    pub bar_rect: Rect,
    pub grid_btn_rect: Rect,
    pub fullscreen_btn_rect: Rect,
    pub strip_toggle_btn_rect: Option<Rect>,
    pub title: &'a str,
    pub quality_badge: Option<&'a str>,
    pub is_live: bool,
    pub is_fullscreen: bool,
    pub strip_collapsed: bool,
    pub grid_hovered: bool,
    pub grid_pressed: bool,
    pub fs_hovered: bool,
    pub fs_pressed: bool,
    pub strip_hovered: bool,
    pub strip_pressed: bool,
    pub scale: f32,
}

/// Renders the Focus mode top bar («Экран <Имя>», quality/LIVE badges, Сетка, На весь экран).
pub fn render_focus_top_bar(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    info: FocusTopBarInfo<'_>,
) {
    let s = safe_scale(info.scale);
    let bar = snap_rect(info.bar_rect, s);
    list.rounded_rect(bar, [8.0; 4], palette::SURFACE);
    list.rounded_rect_border(bar, [8.0; 4], 1.0, palette::BORDER);

    let left_limit = info
        .strip_toggle_btn_rect
        .map_or(info.grid_btn_rect.x, |r| r.x)
        - 8.0;
    let text_w = (left_limit - (bar.x + 10.0)).max(40.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        info.title,
        TextStyle::sans_bold(12.5, palette::TEXT).ellipsis(),
    );
    if let Some(badge) = info.quality_badge {
        p.push(
            &format!("  ·  {badge}"),
            TextStyle::mono(11.0, palette::TEXT_SECONDARY),
        );
    }
    if info.is_live {
        p.push("  ·  В ЭФИРЕ", TextStyle::sans_bold(11.0, palette::ERROR));
    }
    p.layout(ts, text_w, s);
    ts.draw_paragraph(
        list,
        &p,
        snap_dp(bar.x + 10.0, s),
        snap_dp(bar.y + ((bar.h - p.height_dp()) * 0.5).max(2.0), s),
    );

    if let Some(sr) = info.strip_toggle_btn_rect {
        let lbl = if info.strip_collapsed {
            "Лента"
        } else {
            "Скрыть"
        };
        draw_button(
            list,
            ts,
            icons,
            sr,
            Button {
                label: lbl,
                icon: None,
                style: ButtonStyle::Secondary,
                state: ButtonState {
                    hovered: info.strip_hovered,
                    pressed: info.strip_pressed,
                    disabled: false,
                },
            },
            s,
        );
    }
    draw_button(
        list,
        ts,
        icons,
        info.grid_btn_rect,
        Button {
            label: "Сетка",
            icon: None,
            style: ButtonStyle::Secondary,
            state: ButtonState {
                hovered: info.grid_hovered,
                pressed: info.grid_pressed,
                disabled: false,
            },
        },
        s,
    );
    let fs_label = if info.is_fullscreen {
        "Выйти"
    } else if info.fullscreen_btn_rect.w < 100.0 {
        "Весь экран"
    } else {
        "На весь экран"
    };
    draw_button(
        list,
        ts,
        icons,
        info.fullscreen_btn_rect,
        Button {
            label: fs_label,
            icon: None,
            style: if info.is_fullscreen {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            },
            state: ButtonState {
                hovered: info.fs_hovered,
                pressed: info.fs_pressed,
                disabled: false,
            },
        },
        s,
    );
}

/// Parameters for rendering the compact amber `audio_warning` banner.
pub struct AudioWarningBannerInfo<'a> {
    pub banner_rect: Rect,
    pub enable_rect: Rect,
    pub dismiss_rect: Rect,
    pub reason: &'a str,
    pub enable_state: ButtonState,
    pub dismiss_state: ButtonState,
    pub scale: f32,
}

/// Renders the compact amber `audio_warning` banner above call controls.
pub fn render_audio_warning_banner(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    info: AudioWarningBannerInfo<'_>,
) {
    let s = safe_scale(info.scale);
    let bar = snap_rect(info.banner_rect, s);
    list.rounded_rect(bar, [8.0; 4], palette::WARNING.with_alpha(0.16));
    list.rounded_rect_border(bar, [8.0; 4], 1.0, palette::WARNING.with_alpha(0.65));

    let msg_w = (info.enable_rect.x - 10.0 - (bar.x + 10.0)).max(40.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        info.reason,
        TextStyle::sans(12.0, palette::WARNING).ellipsis(),
    );
    p.layout(ts, msg_w, s);
    ts.draw_paragraph(
        list,
        &p,
        snap_dp(bar.x + 10.0, s),
        snap_dp(bar.y + ((bar.h - p.height_dp()) * 0.5).max(2.0), s),
    );

    let enable_lbl = if info.enable_rect.w < 140.0 {
        "Общий звук"
    } else {
        "Включить общий звук"
    };
    draw_button(
        list,
        ts,
        icons,
        info.enable_rect,
        Button {
            label: enable_lbl,
            icon: None,
            style: ButtonStyle::Secondary,
            state: info.enable_state,
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        info.dismiss_rect,
        Button {
            label: "",
            icon: Some(Icon::Close),
            style: ButtonStyle::Secondary,
            state: info.dismiss_state,
        },
        s,
    );
}

/// Parameters for rendering the active screen-share action menu.
pub struct ActiveScreenMenuInfo {
    pub menu_rect: Rect,
    pub update_rect: Rect,
    pub stop_rect: Rect,
    pub hovered_update: bool,
    pub hovered_stop: bool,
    pub scale: f32,
}

/// Renders the active screen-share action menu («Изменить качество / звук», «Остановить эфир»).
pub fn render_active_screen_menu(
    list: &mut DrawList,
    ts: &mut TextSystem,
    info: ActiveScreenMenuInfo,
) {
    let s = safe_scale(info.scale);
    draw_card_with_fill(
        list,
        info.menu_rect,
        10.0,
        palette::SURFACE,
        palette::BORDER,
        s,
    );

    if info.hovered_update {
        list.rounded_rect(info.update_rect, [6.0; 4], palette::CODE_BG);
    }
    let mut up = Paragraph::new(Wrap::Words);
    up.push(
        "Изменить качество / звук",
        TextStyle::sans(12.5, palette::TEXT).ellipsis(),
    );
    up.layout(ts, (info.update_rect.w - 16.0).max(40.0), s);
    ts.draw_paragraph(
        list,
        &up,
        snap_dp(info.update_rect.x + 10.0, s),
        snap_dp(
            info.update_rect.y + ((info.update_rect.h - up.height_dp()) * 0.5).max(2.0),
            s,
        ),
    );

    if info.hovered_stop {
        list.rounded_rect(info.stop_rect, [6.0; 4], palette::ERROR.with_alpha(0.14));
    }
    let mut sp = Paragraph::new(Wrap::Words);
    sp.push(
        "Остановить эфир",
        TextStyle::sans_bold(12.5, palette::ERROR).ellipsis(),
    );
    sp.layout(ts, (info.stop_rect.w - 16.0).max(40.0), s);
    ts.draw_paragraph(
        list,
        &sp,
        snap_dp(info.stop_rect.x + 10.0, s),
        snap_dp(
            info.stop_rect.y + ((info.stop_rect.h - sp.height_dp()) * 0.5).max(2.0),
            s,
        ),
    );
}

/// Clamps a desired call panel height (dp) safely for any center column height,
/// including the minimum `480x360` window, without zeroing the chat feed or panicking.
pub fn clamp_call_panel_height_dp(raw_h: f32, center_h: f32) -> f32 {
    let min_call_h = 160.0_f32.min((center_h - 120.0).max(80.0));
    let max_call_h = (center_h - 120.0).max(min_call_h);
    if !raw_h.is_finite() {
        return min_call_h;
    }
    raw_h.clamp(min_call_h, max_call_h)
}

/// Formats compact telemetry for an active screen share (`codec`, `HW`/`SW`, `bitrate_kbps`).
/// Returns `None` when no screen-share metrics are populated.
pub fn format_screen_hud_stats(q: &ConnectionQuality) -> Option<String> {
    let codec = q
        .screen_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hw_tag = q.screen_hw_encoder.map(|hw| if hw { "HW" } else { "SW" });
    let bitrate = q.screen_bitrate_kbps.filter(|&kbps| kbps > 0);

    if codec.is_none() && hw_tag.is_none() && bitrate.is_none() {
        return None;
    }

    let mut parts = Vec::with_capacity(2);
    match (codec, hw_tag) {
        (Some(c), Some(tag)) => parts.push(format!("{c} ({tag})")),
        (Some(c), None) => parts.push(c.to_string()),
        (None, Some(tag)) => parts.push(tag.to_string()),
        (None, None) => {}
    }
    if let Some(kbps) = bitrate {
        parts.push(format!("{kbps} kbps"));
    }
    Some(format!("Экран: {}", parts.join(" · ")))
}

/// Interactive state for the 6dp horizontal splitter below the expanded call panel.
#[derive(Clone, Debug, Default)]
pub struct CallSplitterState {
    rect: Rect,
    hovered: bool,
    dragging: bool,
    custom_height_dp: Option<f32>,
    drag_start_height_dp: f32,
    drag_start_y_dp: f32,
    drag_moved: bool,
    last_click_at: Option<Instant>,
}

impl CallSplitterState {
    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn custom_height_dp(&self) -> Option<f32> {
        self.custom_height_dp
    }

    pub fn set_rect(&mut self, rect: Rect) {
        self.rect = rect;
        if rect.h <= 0.0 && !self.dragging {
            self.hovered = false;
        }
    }

    pub fn clear_hover(&mut self) {
        self.hovered = false;
    }

    pub fn reset_interaction(&mut self) {
        self.dragging = false;
        self.hovered = false;
        self.custom_height_dp = None;
        self.drag_start_height_dp = 0.0;
        self.drag_start_y_dp = 0.0;
        self.drag_moved = false;
        self.last_click_at = None;
    }

    /// Synchronizes persisted height from [`ClientSettingsView::call_panel_height_dp`]
    /// when no drag is currently in progress.
    pub fn sync_from_snapshot(&mut self, snapshot_height: Option<f32>) {
        if !self.dragging {
            self.custom_height_dp = snapshot_height.filter(|h| h.is_finite() && *h > 0.0);
        }
    }

    pub fn update_hover(&mut self, pointer: Option<(f32, f32)>) {
        if self.rect.h <= 0.0 {
            self.hovered = self.dragging;
            return;
        }
        self.hovered = self.dragging
            || pointer.is_some_and(|(x, y)| {
                x.is_finite() && y.is_finite() && rect_contains(self.rect, x, y)
            });
    }

    /// Handles pointer events for dragging and double-click resetting the call panel height.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        center_rect: Rect,
        splitter_rect: Rect,
        current_call_h: f32,
        settings: &mut ClientSettingsView,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        self.rect = splitter_rect;

        if self.dragging {
            match event {
                UiInputEvent::MouseMove { y_dp, .. } if y_dp.is_finite() => {
                    if (*y_dp - self.drag_start_y_dp).abs() > 1.0 {
                        self.drag_moved = true;
                        self.last_click_at = None;
                    }
                    let raw_h = self.drag_start_height_dp + (*y_dp - self.drag_start_y_dp);
                    let clamped = clamp_call_panel_height_dp(raw_h, center_rect.h).round();
                    self.custom_height_dp = Some(clamped);
                    self.hovered = true;
                    return true;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    x_dp,
                    y_dp,
                    ..
                } => {
                    self.finish_drag(settings, actions);
                    self.update_hover(
                        (x_dp.is_finite() && y_dp.is_finite()).then_some((*x_dp, *y_dp)),
                    );
                    return true;
                }
                _ => return false,
            }
        }

        if splitter_rect.h <= 0.0 {
            self.hovered = false;
            return false;
        }

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } if x_dp.is_finite() && y_dp.is_finite() => {
                self.hovered = rect_contains(splitter_rect, *x_dp, *y_dp);
                false
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } if x_dp.is_finite() && y_dp.is_finite() => {
                if !rect_contains(splitter_rect, *x_dp, *y_dp) {
                    return false;
                }
                let is_double_click = self
                    .last_click_at
                    .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW);
                if is_double_click {
                    self.last_click_at = None;
                    self.dragging = false;
                    self.drag_moved = false;
                    self.custom_height_dp = None;
                    if settings.call_panel_height_dp.is_some() {
                        settings.call_panel_height_dp = None;
                        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                            settings.clone(),
                        ))));
                    }
                    return true;
                }
                self.last_click_at = Some(Instant::now());
                self.dragging = true;
                self.drag_start_height_dp = current_call_h;
                self.drag_start_y_dp = *y_dp;
                self.drag_moved = false;
                self.hovered = true;
                true
            }
            _ => false,
        }
    }

    /// Ends an active drag and persists `call_panel_height_dp` if the height changed.
    pub fn finish_drag(&mut self, settings: &mut ClientSettingsView, actions: &mut Vec<UiAction>) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        if self.drag_moved {
            self.drag_moved = false;
            if let Some(new_h) = self.custom_height_dp
                && (new_h - self.drag_start_height_dp).abs() > 0.01
            {
                settings.call_panel_height_dp = Some(new_h);
                actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                    settings.clone(),
                ))));
            }
        }
    }
}

/// Renders the 6dp horizontal splitter bar with hover/drag highlight and centered grip handle.
pub fn render_call_splitter(
    list: &mut DrawList,
    splitter_rect: Rect,
    hovered: bool,
    dragging: bool,
    scale: f32,
) {
    if splitter_rect.h <= 0.0 || splitter_rect.w <= 0.0 {
        return;
    }
    let s = safe_scale(scale);
    let bar = snap_rect(splitter_rect, s);
    let bg = if dragging {
        palette::ACCENT.with_alpha(0.22)
    } else if hovered {
        palette::ACCENT.with_alpha(0.12)
    } else {
        palette::BG
    };
    list.rect(bar, bg);

    let border_color = if dragging {
        palette::ACCENT.with_alpha(0.85)
    } else if hovered {
        palette::ACCENT.with_alpha(0.55)
    } else {
        palette::BORDER
    };
    list.rect(
        snap_rect(Rect::new(bar.x, bar.bottom() - 1.0, bar.w, 1.0), s),
        border_color,
    );

    let grip_w = 36.0_f32.min((bar.w - 16.0).max(12.0));
    let grip_h = 2.0;
    let grip = snap_rect(
        Rect::new(
            bar.x + (bar.w - grip_w) * 0.5,
            bar.y + (bar.h - grip_h) * 0.5,
            grip_w,
            grip_h,
        ),
        s,
    );
    let grip_color = if dragging {
        palette::ACCENT
    } else if hovered {
        palette::ACCENT.with_alpha(0.75)
    } else {
        palette::BORDER
    };
    list.rounded_rect(grip, [1.0; 4], grip_color);
}
