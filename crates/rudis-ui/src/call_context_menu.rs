//! Right-click participant context menu for the active call panel:
//! route ping breakdown, local volume / mic gain slider, and admin remote mic controls.

use std::time::{Duration, Instant};

use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, CoreCommand,
};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::CallParticipantState;
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::call_panel::{
    draw_text, effective_mic_gain, is_visible_call_participant, slider_x_to_gain,
};
use crate::settings_modal::{VAD_MAX_DB, VAD_MIN_DB};
use crate::widgets::{
    apply_pointer_cursor, draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp,
    snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

const MENU_W: f32 = 304.0;
const MENU_MARGIN: f32 = 8.0;
const ADMIN_SEND_THROTTLE: Duration = Duration::from_millis(200);
const DEFAULT_VAD_DB: f32 = -42.0;
const DEFAULT_MIC_GAIN: f32 = 1.0;

/// Identifies which slider is actively being dragged inside [`CallContextMenuState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMenuSliderKind {
    LocalVolume,
    AdminVad,
    AdminMicGain,
}

/// Active right-click context menu state for a call participant tile.
#[derive(Clone, Debug, PartialEq)]
pub struct CallContextMenuState {
    pub call_id: Uuid,
    pub user_id: Uuid,
    pub anchor_dp: (f32, f32),
    pub dragging: Option<ContextMenuSliderKind>,
    pub admin_vad_draft: Option<f32>,
    pub admin_mic_gain_draft: Option<f32>,
    last_admin_send: Option<Instant>,
    last_sent_admin_vad: Option<f32>,
    last_sent_admin_mic_gain: Option<f32>,
}

impl CallContextMenuState {
    pub fn new(call_id: Uuid, user_id: Uuid, anchor_dp: (f32, f32)) -> Self {
        Self {
            call_id,
            user_id,
            anchor_dp,
            dragging: None,
            admin_vad_draft: None,
            admin_mic_gain_draft: None,
            last_admin_send: None,
            last_sent_admin_vad: None,
            last_sent_admin_mic_gain: None,
        }
    }
}

/// Recorded hit-boxes for the active participant context menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallContextMenuLayout {
    pub menu_rect: Rect,
    pub volume_slider_rect: Option<Rect>,
    pub admin_vad_slider_rect: Option<Rect>,
    pub admin_mic_gain_slider_rect: Option<Rect>,
}

/// Returns the local client RTT to the server in milliseconds, if known.
pub fn local_rtt_ms(snapshot: &AppStateSnapshot) -> Option<u32> {
    snapshot
        .connection_quality
        .rtt_ms
        .or(snapshot.call_pipeline_telemetry.network_rtt_ms)
}

/// Sums local and remote RTTs through the server (`None` if either leg is missing).
pub fn route_ping_ms(my_rtt: Option<u32>, peer_rtt: Option<u32>) -> Option<u32> {
    Some(my_rtt?.saturating_add(peer_rtt?))
}

/// Returns the quality indicator colour for a ping value in milliseconds.
pub fn route_ping_color(rtt_ms: u32) -> Color {
    if rtt_ms < 80 {
        palette::SUCCESS
    } else if rtt_ms < 180 {
        palette::WARNING
    } else {
        palette::ERROR
    }
}

/// Returns `true` iff the admin remote microphone section should be shown for `participant`.
pub fn is_admin_remote_mic_visible(
    snapshot: &AppStateSnapshot,
    participant: &CallParticipantView,
) -> bool {
    snapshot
        .me
        .as_ref()
        .is_some_and(|u| u.is_admin && u.id != participant.user_id)
        && participant.state == CallParticipantState::Joined
}

/// Formats the primary route-ping line and its status colour for a remote participant.
pub fn format_route_ping_line(my_rtt: Option<u32>, peer_rtt: Option<u32>) -> (String, Color) {
    match route_ping_ms(my_rtt, peer_rtt) {
        Some(total) => (
            format!("Пинг маршрута: {total} мс"),
            route_ping_color(total),
        ),
        None => ("Пинг маршрута: —".to_string(), palette::TEXT_SECONDARY),
    }
}

/// Formats the secondary route-ping leg breakdown for a remote participant.
pub fn format_route_breakdown_line(my_rtt: Option<u32>, peer_rtt: Option<u32>) -> String {
    let my_s = my_rtt.map_or_else(|| "—".to_string(), |v| format!("{v} мс"));
    let peer_s = peer_rtt.map_or_else(|| "—".to_string(), |v| format!("{v} мс"));
    format!("Вы → сервер: {my_s}  ·  Участник → сервер: {peer_s}")
}

/// Formats the self RTT line and its status colour.
pub fn format_self_rtt_line(my_rtt: Option<u32>) -> (String, Color) {
    match my_rtt {
        Some(my) => (format!("Ваш RTT до сервера: {my} мс"), route_ping_color(my)),
        None => ("Ваш RTT до сервера: —".to_string(), palette::TEXT_SECONDARY),
    }
}

/// Computes the snapped layout of the participant context menu clamped inside `panel_rect`.
pub(crate) fn compute_context_menu_layout(
    menu: &CallContextMenuState,
    snapshot: &AppStateSnapshot,
    participant: &CallParticipantView,
    panel_rect: Rect,
    viewport: Viewport,
) -> CallContextMenuLayout {
    let s = safe_scale(viewport.scale);
    let is_self = snapshot
        .me
        .as_ref()
        .is_some_and(|u| u.id == participant.user_id);
    let show_admin = is_admin_remote_mic_visible(snapshot, participant);

    let vol_offset = if is_self { 74.0 } else { 90.0 };
    let menu_h = if show_admin {
        vol_offset + 158.0
    } else {
        vol_offset + 46.0
    };

    let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
    let menu_w = MENU_W.min((panel_rect.w - MENU_MARGIN * 2.0).max(220.0));
    let min_x = panel_rect.x + MENU_MARGIN;
    let max_x = (panel_rect.right() - menu_w - MENU_MARGIN)
        .min(vw - menu_w - MENU_MARGIN)
        .max(min_x);
    let px = menu.anchor_dp.0.clamp(min_x, max_x);

    let py = if panel_rect.h >= menu_h + MENU_MARGIN * 2.0 {
        let min_y = panel_rect.y + MENU_MARGIN;
        let max_y = (panel_rect.bottom() - menu_h - MENU_MARGIN).max(min_y);
        menu.anchor_dp.1.clamp(min_y, max_y)
    } else {
        let max_y = (vh - menu_h - MENU_MARGIN).max(MENU_MARGIN);
        menu.anchor_dp.1.clamp(MENU_MARGIN, max_y)
    };

    let menu_rect = snap_rect(Rect::new(px, py, menu_w, menu_h), s);
    let slider_x = menu_rect.x + 14.0;
    let slider_w = (menu_rect.w - 28.0).max(80.0);
    let vol_y = menu_rect.y + vol_offset;

    let volume_slider_rect = Some(snap_rect(
        Rect::new(slider_x, vol_y + 22.0, slider_w, 8.0),
        s,
    ));
    let (admin_vad_slider_rect, admin_mic_gain_slider_rect) = if show_admin {
        (
            Some(snap_rect(
                Rect::new(slider_x, vol_y + 90.0, slider_w, 8.0),
                s,
            )),
            Some(snap_rect(
                Rect::new(slider_x, vol_y + 128.0, slider_w, 8.0),
                s,
            )),
        )
    } else {
        (None, None)
    };

    CallContextMenuLayout {
        menu_rect,
        volume_slider_rect,
        admin_vad_slider_rect,
        admin_mic_gain_slider_rect,
    }
}

/// Handles input events while the participant context menu is open.
/// Returns `true` when the event was consumed.
pub(crate) fn handle_context_menu_event(
    menu_slot: &mut Option<CallContextMenuState>,
    layout: &CallContextMenuLayout,
    event: &UiInputEvent,
    snapshot: &AppStateSnapshot,
    call: &ActiveCallState,
    actions: &mut Vec<UiAction>,
) -> bool {
    let Some(menu) = menu_slot.as_mut() else {
        return false;
    };
    if menu.call_id != call.call_id {
        *menu_slot = None;
        return false;
    }
    let Some(participant) = call
        .participants
        .iter()
        .find(|p| p.user_id == menu.user_id && is_visible_call_participant(p))
    else {
        *menu_slot = None;
        return false;
    };
    let is_self = snapshot
        .me
        .as_ref()
        .is_some_and(|u| u.id == participant.user_id);
    let can_admin_mic = is_admin_remote_mic_visible(snapshot, participant);

    match event {
        UiInputEvent::KeyDown {
            key: KeyCode::Escape,
            ..
        } => {
            *menu_slot = None;
            true
        }
        UiInputEvent::FocusChanged(false) => {
            if let Some(kind) = menu.dragging.take()
                && can_admin_mic
            {
                flush_admin_drag_release(menu, kind, call.call_id, actions);
            }
            false
        }
        UiInputEvent::MouseMove { x_dp, y_dp } => {
            let Some(kind) = menu.dragging else {
                return rect_contains(layout.menu_rect, *x_dp, *y_dp);
            };
            match kind {
                ContextMenuSliderKind::LocalVolume => {
                    if let Some(slider) = layout.volume_slider_rect {
                        emit_local_volume(
                            is_self,
                            menu.user_id,
                            slider_x_to_gain(*x_dp, slider),
                            actions,
                        );
                    }
                }
                ContextMenuSliderKind::AdminVad => {
                    if !can_admin_mic {
                        menu.dragging = None;
                    } else if let Some(slider) = layout.admin_vad_slider_rect {
                        let db = slider_x_to_vad_db(*x_dp, slider);
                        menu.admin_vad_draft = Some(db);
                        maybe_emit_throttled_admin_vad(menu, call.call_id, db, false, actions);
                    }
                }
                ContextMenuSliderKind::AdminMicGain => {
                    if !can_admin_mic {
                        menu.dragging = None;
                    } else if let Some(slider) = layout.admin_mic_gain_slider_rect {
                        let gain = slider_x_to_gain(*x_dp, slider);
                        menu.admin_mic_gain_draft = Some(gain);
                        maybe_emit_throttled_admin_gain(menu, call.call_id, gain, false, actions);
                    }
                }
            }
            true
        }
        UiInputEvent::Scroll { x_dp, y_dp, .. } => {
            menu.dragging.is_some() || rect_contains(layout.menu_rect, *x_dp, *y_dp)
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp,
            y_dp,
            ..
        } => {
            let Some(kind) = menu.dragging.take() else {
                return rect_contains(layout.menu_rect, *x_dp, *y_dp);
            };
            match kind {
                ContextMenuSliderKind::LocalVolume => {}
                ContextMenuSliderKind::AdminVad if can_admin_mic => {
                    if let Some(slider) = layout.admin_vad_slider_rect
                        && x_dp.is_finite()
                    {
                        menu.admin_vad_draft = Some(slider_x_to_vad_db(*x_dp, slider));
                    }
                    flush_admin_drag_release(menu, kind, call.call_id, actions);
                }
                ContextMenuSliderKind::AdminMicGain if can_admin_mic => {
                    if let Some(slider) = layout.admin_mic_gain_slider_rect
                        && x_dp.is_finite()
                    {
                        menu.admin_mic_gain_draft = Some(slider_x_to_gain(*x_dp, slider));
                    }
                    flush_admin_drag_release(menu, kind, call.call_id, actions);
                }
                ContextMenuSliderKind::AdminVad | ContextMenuSliderKind::AdminMicGain => {}
            }
            true
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } => {
            if !rect_contains(layout.menu_rect, *x_dp, *y_dp) {
                *menu_slot = None;
                return true;
            }
            if let Some(slider) = layout.volume_slider_rect
                && rect_contains(slider_hit_rect(slider), *x_dp, *y_dp)
            {
                menu.dragging = Some(ContextMenuSliderKind::LocalVolume);
                emit_local_volume(
                    is_self,
                    menu.user_id,
                    slider_x_to_gain(*x_dp, slider),
                    actions,
                );
            } else if can_admin_mic
                && let Some(slider) = layout.admin_vad_slider_rect
                && rect_contains(slider_hit_rect(slider), *x_dp, *y_dp)
            {
                let db = slider_x_to_vad_db(*x_dp, slider);
                menu.dragging = Some(ContextMenuSliderKind::AdminVad);
                menu.admin_vad_draft = Some(db);
                maybe_emit_throttled_admin_vad(menu, call.call_id, db, true, actions);
            } else if can_admin_mic
                && let Some(slider) = layout.admin_mic_gain_slider_rect
                && rect_contains(slider_hit_rect(slider), *x_dp, *y_dp)
            {
                let gain = slider_x_to_gain(*x_dp, slider);
                menu.dragging = Some(ContextMenuSliderKind::AdminMicGain);
                menu.admin_mic_gain_draft = Some(gain);
                maybe_emit_throttled_admin_gain(menu, call.call_id, gain, true, actions);
            }
            true
        }
        UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } => {
            if rect_contains(layout.menu_rect, *x_dp, *y_dp) {
                true
            } else {
                *menu_slot = None;
                false
            }
        }
        _ => false,
    }
}

/// Renders the active participant context menu overlay.
pub(crate) fn render_call_context_menu(
    list: &mut DrawList,
    ts: &mut TextSystem,
    menu: &CallContextMenuState,
    layout: &CallContextMenuLayout,
    snapshot: &AppStateSnapshot,
    participant: &CallParticipantView,
    scale: f32,
) {
    let s = safe_scale(scale);
    let r = layout.menu_rect;
    let is_self = snapshot
        .me
        .as_ref()
        .is_some_and(|u| u.id == participant.user_id);
    let show_admin = is_admin_remote_mic_visible(snapshot, participant);

    draw_card_with_fill(list, r, 10.0, palette::SURFACE, palette::BORDER, s);

    // Header: participant name + optional "Вы" badge.
    let badge_w = if is_self { 34.0 } else { 0.0 };
    let name_w = (r.w - 28.0 - badge_w - if is_self { 8.0 } else { 0.0 }).max(80.0);
    draw_text(
        list,
        ts,
        (r.x + 14.0, r.y + 10.0),
        name_w,
        &participant.display_name,
        TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
        s,
    );
    if is_self {
        let badge = snap_rect(
            Rect::new(r.right() - 14.0 - 34.0, r.y + 10.0, 34.0, 18.0),
            s,
        );
        list.rounded_rect(badge, [5.0; 4], palette::ACCENT.with_alpha(0.24));
        let mut bp = Paragraph::new(Wrap::Words);
        bp.push("Вы", TextStyle::sans_bold(10.5, palette::ACCENT_FOCUS));
        bp.layout(ts, badge.w, s);
        let bx = snap_dp(
            badge.x + ((badge.w - bp.max_line_width_px() / s) * 0.5).max(2.0),
            s,
        );
        let by = snap_dp(badge.y + ((badge.h - bp.height_dp()) * 0.5).max(1.0), s);
        ts.draw_paragraph(list, &bp, bx, by);
    }

    draw_separator(list, r, r.y + 34.0, s);

    // Route ping block.
    let my_rtt = local_rtt_ms(snapshot);
    let vol_offset = if is_self {
        let (line, col) = format_self_rtt_line(my_rtt);
        draw_text(
            list,
            ts,
            (r.x + 14.0, r.y + 42.0),
            r.w - 28.0,
            &line,
            TextStyle::sans_bold(12.5, col).ellipsis(),
            s,
        );
        draw_separator(list, r, r.y + 66.0, s);
        74.0
    } else {
        let (line1, col1) = format_route_ping_line(my_rtt, participant.rtt_ms);
        draw_text(
            list,
            ts,
            (r.x + 14.0, r.y + 42.0),
            r.w - 28.0,
            &line1,
            TextStyle::sans_bold(12.5, col1).ellipsis(),
            s,
        );
        let line2 = format_route_breakdown_line(my_rtt, participant.rtt_ms);
        draw_text(
            list,
            ts,
            (r.x + 14.0, r.y + 61.0),
            r.w - 28.0,
            &line2,
            TextStyle::sans(11.0, palette::TEXT_MUTED).ellipsis(),
            s,
        );
        draw_separator(list, r, r.y + 82.0, s);
        90.0
    };

    // Local volume / microphone gain slider.
    let vol_y = r.y + vol_offset;
    let (vol_label, vol_gain) = if is_self {
        ("Громкость микрофона", effective_mic_gain(snapshot))
    } else {
        (
            "Громкость участника",
            participant.local_volume.clamp(0.0, 2.0),
        )
    };
    let vol_pct = format!("{}%", (vol_gain * 100.0).round() as u32);
    draw_slider_row_header(list, ts, r, vol_y, vol_label, &vol_pct, s);
    if let Some(slider) = layout.volume_slider_rect {
        draw_gain_slider(list, slider, (vol_gain / 2.0).clamp(0.0, 1.0), true, s);
    }

    if show_admin {
        draw_separator(list, r, vol_y + 42.0, s);
        draw_text(
            list,
            ts,
            (r.x + 14.0, vol_y + 50.0),
            r.w - 28.0,
            "НАСТРОЙКА МИКРОФОНА (АДМИН)",
            TextStyle::sans_bold(10.5, palette::TEXT_MUTED).ellipsis(),
            s,
        );

        let vad_db = menu
            .admin_vad_draft
            .or(participant.vad_threshold_db)
            .unwrap_or(DEFAULT_VAD_DB)
            .clamp(VAD_MIN_DB, VAD_MAX_DB);
        let vad_val = format!("{vad_db:.0} дБ");
        draw_slider_row_header(list, ts, r, vol_y + 70.0, "Порог VAD", &vad_val, s);
        if let Some(slider) = layout.admin_vad_slider_rect {
            let frac = ((vad_db - VAD_MIN_DB) / (VAD_MAX_DB - VAD_MIN_DB)).clamp(0.0, 1.0);
            draw_gain_slider(list, slider, frac, false, s);
        }

        let admin_gain = menu
            .admin_mic_gain_draft
            .or(participant.mic_gain)
            .unwrap_or(DEFAULT_MIC_GAIN)
            .clamp(0.0, 2.0);
        let gain_val = format!("{}%", (admin_gain * 100.0).round() as u32);
        draw_slider_row_header(
            list,
            ts,
            r,
            vol_y + 108.0,
            "Усиление микрофона",
            &gain_val,
            s,
        );
        if let Some(slider) = layout.admin_mic_gain_slider_rect {
            draw_gain_slider(list, slider, (admin_gain / 2.0).clamp(0.0, 1.0), true, s);
        }
    }
}

/// Computes the cursor shape when the pointer lies over the open context menu.
pub(crate) fn context_menu_cursor(
    layout: &CallContextMenuLayout,
    pointer: Option<(f32, f32)>,
) -> Option<UiCursor> {
    let (x, y) = pointer?;
    if !rect_contains(layout.menu_rect, x, y) {
        return None;
    }
    let mut cursor = UiCursor::Default;
    for slider in [
        layout.volume_slider_rect,
        layout.admin_vad_slider_rect,
        layout.admin_mic_gain_slider_rect,
    ]
    .into_iter()
    .flatten()
    {
        apply_pointer_cursor(slider_hit_rect(slider), pointer, false, &mut cursor);
    }
    Some(cursor)
}

fn slider_hit_rect(slider: Rect) -> Rect {
    Rect::new(
        slider.x - 6.0,
        slider.y - 9.0,
        slider.w + 12.0,
        slider.h + 18.0,
    )
}

fn slider_x_to_vad_db(x_dp: f32, slider: Rect) -> f32 {
    if slider.w <= 0.0 || !x_dp.is_finite() {
        return DEFAULT_VAD_DB;
    }
    let frac = ((x_dp - slider.x) / slider.w).clamp(0.0, 1.0);
    (VAD_MIN_DB + frac * (VAD_MAX_DB - VAD_MIN_DB)).round()
}

fn emit_local_volume(is_self: bool, user_id: Uuid, gain: f32, actions: &mut Vec<UiAction>) {
    let cmd = if is_self {
        CoreCommand::SetMicGain(gain)
    } else {
        CoreCommand::SetPeerVolume { user_id, gain }
    };
    actions.push(UiAction::Core(cmd));
}

fn maybe_emit_throttled_admin_vad(
    menu: &mut CallContextMenuState,
    call_id: Uuid,
    db: f32,
    force: bool,
    actions: &mut Vec<UiAction>,
) {
    let now = Instant::now();
    let throttled_ok = force
        || menu
            .last_admin_send
            .is_none_or(|prev| now.duration_since(prev) >= ADMIN_SEND_THROTTLE);
    if throttled_ok && menu.last_sent_admin_vad != Some(db) {
        actions.push(UiAction::Core(CoreCommand::AdminSetRemoteMic {
            call_id,
            target_user_id: menu.user_id,
            vad_threshold_db: Some(db),
            mic_gain: None,
        }));
        menu.last_sent_admin_vad = Some(db);
        menu.last_admin_send = Some(now);
    }
}

fn maybe_emit_throttled_admin_gain(
    menu: &mut CallContextMenuState,
    call_id: Uuid,
    gain: f32,
    force: bool,
    actions: &mut Vec<UiAction>,
) {
    let now = Instant::now();
    let throttled_ok = force
        || menu
            .last_admin_send
            .is_none_or(|prev| now.duration_since(prev) >= ADMIN_SEND_THROTTLE);
    if throttled_ok && menu.last_sent_admin_mic_gain != Some(gain) {
        actions.push(UiAction::Core(CoreCommand::AdminSetRemoteMic {
            call_id,
            target_user_id: menu.user_id,
            vad_threshold_db: None,
            mic_gain: Some(gain),
        }));
        menu.last_sent_admin_mic_gain = Some(gain);
        menu.last_admin_send = Some(now);
    }
}

fn flush_admin_drag_release(
    menu: &mut CallContextMenuState,
    kind: ContextMenuSliderKind,
    call_id: Uuid,
    actions: &mut Vec<UiAction>,
) {
    match kind {
        ContextMenuSliderKind::AdminVad => {
            if let Some(db) = menu.admin_vad_draft {
                maybe_emit_throttled_admin_vad(menu, call_id, db, true, actions);
            }
        }
        ContextMenuSliderKind::AdminMicGain => {
            if let Some(gain) = menu.admin_mic_gain_draft {
                maybe_emit_throttled_admin_gain(menu, call_id, gain, true, actions);
            }
        }
        ContextMenuSliderKind::LocalVolume => {}
    }
}

fn draw_separator(list: &mut DrawList, menu_rect: Rect, y: f32, s: f32) {
    list.rect(
        snap_rect(
            Rect::new(menu_rect.x + 12.0, y, (menu_rect.w - 24.0).max(20.0), 1.0),
            s,
        ),
        palette::BORDER.with_alpha(0.75),
    );
}

fn draw_slider_row_header(
    list: &mut DrawList,
    ts: &mut TextSystem,
    menu_rect: Rect,
    y: f32,
    label: &str,
    value: &str,
    s: f32,
) {
    draw_text(
        list,
        ts,
        (menu_rect.x + 14.0, y),
        (menu_rect.w - 86.0).max(80.0),
        label,
        TextStyle::sans(12.0, palette::TEXT_SECONDARY).ellipsis(),
        s,
    );
    let mut vp = Paragraph::new(Wrap::Words);
    vp.push(value, TextStyle::sans_bold(12.0, palette::TEXT));
    vp.layout(ts, 64.0, s);
    let vx = snap_dp(menu_rect.right() - 14.0 - vp.max_line_width_px() / s, s);
    ts.draw_paragraph(list, &vp, vx, snap_dp(y, s));
}

fn draw_gain_slider(list: &mut DrawList, slider: Rect, frac: f32, show_mid_tick: bool, s: f32) {
    list.rounded_rect(slider, [4.0; 4], palette::CODE_BG);
    if show_mid_tick {
        let mid_x = snap_dp(slider.x + slider.w * 0.5, s);
        list.rect(
            snap_rect(Rect::new(mid_x, slider.y - 2.0, 1.0, slider.h + 4.0), s),
            palette::TEXT_MUTED.with_alpha(0.45),
        );
    }
    let fill_w = (slider.w * frac.clamp(0.0, 1.0)).max(0.0);
    if fill_w > 0.0 {
        list.rounded_rect(
            snap_rect(Rect::new(slider.x, slider.y, fill_w, slider.h), s),
            [4.0; 4],
            palette::ACCENT,
        );
    }
    let kx = round_px(slider.x + fill_w - 6.0, s) / s;
    let ky = round_px(slider.y + (slider.h - 12.0) * 0.5, s) / s;
    list.rounded_rect(
        snap_rect(Rect::new(kx, ky, 12.0, 12.0), s),
        [6.0; 4],
        palette::TEXT,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_ping_sums_legs_and_handles_missing_values() {
        assert_eq!(route_ping_ms(Some(25), Some(40)), Some(65));
        assert_eq!(route_ping_ms(None, Some(40)), None);
        assert_eq!(route_ping_ms(Some(25), None), None);
        assert_eq!(route_ping_ms(None, None), None);

        let (ok_text, ok_col) = format_route_ping_line(Some(25), Some(40));
        assert_eq!(ok_text, "Пинг маршрута: 65 мс");
        assert_eq!(ok_col, palette::SUCCESS);

        let (warn_text, warn_col) = format_route_ping_line(Some(60), Some(70));
        assert_eq!(warn_text, "Пинг маршрута: 130 мс");
        assert_eq!(warn_col, palette::WARNING);

        let (bad_text, bad_col) = format_route_ping_line(Some(100), Some(95));
        assert_eq!(bad_text, "Пинг маршрута: 195 мс");
        assert_eq!(bad_col, palette::ERROR);

        let (missing_text, missing_col) = format_route_ping_line(Some(25), None);
        assert_eq!(missing_text, "Пинг маршрута: —");
        assert_eq!(missing_col, palette::TEXT_SECONDARY);
        assert_eq!(
            format_route_breakdown_line(Some(25), None),
            "Вы → сервер: 25 мс  ·  Участник → сервер: —"
        );
    }

    #[test]
    fn self_rtt_formats_value_or_dash() {
        let (t, c) = format_self_rtt_line(Some(32));
        assert_eq!(t, "Ваш RTT до сервера: 32 мс");
        assert_eq!(c, palette::SUCCESS);
        let (t_none, c_none) = format_self_rtt_line(None);
        assert_eq!(t_none, "Ваш RTT до сервера: —");
        assert_eq!(c_none, palette::TEXT_SECONDARY);
    }

    fn test_call_and_snapshot(
        is_admin: bool,
        peer_state: CallParticipantState,
    ) -> (AppStateSnapshot, ActiveCallState, Uuid, Uuid) {
        let now = chrono::Utc::now();
        let me_id = Uuid::from_u128(1);
        let peer_id = Uuid::from_u128(2);
        let call_id = Uuid::from_u128(700);
        let call = ActiveCallState {
            call_id,
            chat_id: Uuid::from_u128(10),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: now,
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: vec![CallParticipantView {
                user_id: peer_id,
                display_name: "Олег".to_string(),
                state: peer_state,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(30),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            }],
        };
        let snap = AppStateSnapshot {
            me: Some(rudis_proto::UserDto {
                id: me_id,
                username: Some("sergey".to_string()),
                display_name: "Сергей".to_string(),
                kind: rudis_proto::UserKind::Registered,
                is_admin,
                disabled_at: None,
                created_at: now,
                last_seen_at: Some(now),
                avatar_hash: None,
            }),
            active_call: Some(call.clone()),
            ..AppStateSnapshot::default()
        };
        (snap, call, call_id, peer_id)
    }

    #[test]
    fn admin_drag_release_and_focus_loss_skip_flush_when_not_authorized() {
        let (mut snap, mut call, call_id, peer_id) =
            test_call_and_snapshot(true, CallParticipantState::Joined);
        let panel_rect = Rect::new(0.0, 0.0, 800.0, 360.0);
        let vp = Viewport::new(1600, 960, 1.0);
        let mut menu_slot = Some(CallContextMenuState::new(call_id, peer_id, (100.0, 40.0)));
        let layout = compute_context_menu_layout(
            menu_slot.as_ref().expect("menu"),
            &snap,
            &call.participants[0],
            panel_rect,
            vp,
        );
        let vad_slider = layout.admin_vad_slider_rect.expect("vad slider");

        // 1. Revoke admin mid-drag -> MouseButton::Left Released clears dragging without emitting.
        if let Some(m) = menu_slot.as_mut() {
            m.dragging = Some(ContextMenuSliderKind::AdminVad);
            m.admin_vad_draft = Some(-30.0);
        }
        if let Some(me) = snap.me.as_mut() {
            me.is_admin = false;
        }
        let mut actions = Vec::new();
        let consumed = handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp: vad_slider.x + vad_slider.w * 0.8,
                y_dp: vad_slider.y + vad_slider.h * 0.5,
                modifiers: crate::Modifiers::default(),
            },
            &snap,
            &call,
            &mut actions,
        );
        assert!(consumed);
        assert!(actions.is_empty(), "revoked admin must not emit on release");
        assert!(menu_slot.as_ref().expect("menu").dragging.is_none());

        // 2. Peer leaves Joined (becomes Ringing) mid-drag -> FocusChanged(false) skips flush.
        if let Some(me) = snap.me.as_mut() {
            me.is_admin = true;
        }
        call.participants[0].state = CallParticipantState::Ringing;
        if let Some(m) = menu_slot.as_mut() {
            m.dragging = Some(ContextMenuSliderKind::AdminMicGain);
            m.admin_mic_gain_draft = Some(1.7);
        }
        let consumed = handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::FocusChanged(false),
            &snap,
            &call,
            &mut actions,
        );
        assert!(!consumed);
        assert!(
            actions.is_empty(),
            "non-Joined target must not emit on focus loss"
        );
        assert!(menu_slot.as_ref().expect("menu").dragging.is_none());
    }

    #[test]
    fn context_menu_consumes_mouse_move_and_scroll_only_inside_menu_rect() {
        let (snap, call, call_id, peer_id) =
            test_call_and_snapshot(false, CallParticipantState::Joined);
        let panel_rect = Rect::new(0.0, 0.0, 800.0, 360.0);
        let vp = Viewport::new(1600, 960, 1.0);
        let mut menu_slot = Some(CallContextMenuState::new(call_id, peer_id, (100.0, 40.0)));
        let layout = compute_context_menu_layout(
            menu_slot.as_ref().expect("menu"),
            &snap,
            &call.participants[0],
            panel_rect,
            vp,
        );
        let inside = (
            layout.menu_rect.x + layout.menu_rect.w * 0.5,
            layout.menu_rect.y + layout.menu_rect.h * 0.5,
        );
        let outside = (
            layout.menu_rect.right() + 30.0,
            layout.menu_rect.bottom() + 30.0,
        );
        let mut actions = Vec::new();

        assert!(handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::MouseMove {
                x_dp: inside.0,
                y_dp: inside.1,
            },
            &snap,
            &call,
            &mut actions,
        ));
        assert!(!handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::MouseMove {
                x_dp: outside.0,
                y_dp: outside.1,
            },
            &snap,
            &call,
            &mut actions,
        ));
        assert!(handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: 40.0,
                x_dp: inside.0,
                y_dp: inside.1,
            },
            &snap,
            &call,
            &mut actions,
        ));
        assert!(!handle_context_menu_event(
            &mut menu_slot,
            &layout,
            &UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: 40.0,
                x_dp: outside.0,
                y_dp: outside.1,
            },
            &snap,
            &call,
            &mut actions,
        ));
    }
}
