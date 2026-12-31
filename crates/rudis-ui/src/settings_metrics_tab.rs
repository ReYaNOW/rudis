//! "Метрики" tab layout, input handling, and rendering for [`SettingsModalState`]:
//! - Block 1 (all users): live client audio/video pipeline telemetry, xrun counters, and log path.
//! - Block 2 (admins only): historical server telemetry (1ч / 24ч / 7д, call quality, errors).

use rudis_core::traits::CallPipelineTelemetry;
use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{AdminTelemetryErrorItemDto, AdminTelemetrySummaryDto, TelemetryEventKind};
use rudis_text::{Icon, TextStyle, TextSystem};

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::settings_modal::{SettingsModalLayout, SettingsModalState, is_admin_user};
use crate::settings_tabs::flat_btn;
use crate::update_modal::truncate_path_middle;
use crate::widgets::{
    ButtonState, ButtonStyle, apply_button_cursor, draw_button, draw_card_with_fill,
    measure_button_width, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{UiAction, UiCursor};

const MAX_RECENT_ERRORS: usize = 9;
const ERROR_ROW_H: f32 = 26.0;
const TILE_H: f32 = 44.0;
const TILE_ROW_GAP: f32 = 6.0;
const TILE_COL_GAP: f32 = 8.0;

const AUDIO_CARD_H: f32 = 148.0;
const VIDEO_CARD_H: f32 = 132.0;
const XRUN_CARD_H: f32 = 160.0;
const LIVE_CARD_GAP: f32 = 8.0;
const LIVE_BLOCK_H: f32 = AUDIO_CARD_H + LIVE_CARD_GAP + VIDEO_CARD_H + LIVE_CARD_GAP + XRUN_CARD_H;
const ADMIN_SECTION_GAP: f32 = 12.0;
const ADMIN_HEADER_H: f32 = 18.0;
const ADMIN_TOOLBAR_H: f32 = 30.0;

fn recent_errors_card_height(error_count: usize) -> f32 {
    if error_count == 0 {
        72.0
    } else {
        let rows = error_count.min(MAX_RECENT_ERRORS) as f32;
        44.0 + rows * ERROR_ROW_H
    }
}

fn metrics_content_height(snapshot: &AppStateSnapshot) -> f32 {
    let mut h = LIVE_BLOCK_H;
    if !is_admin_user(snapshot) {
        return h;
    }
    h += ADMIN_SECTION_GAP + ADMIN_HEADER_H + ADMIN_TOOLBAR_H + 10.0;
    if snapshot.admin_telemetry_error.is_some() {
        h += 42.0;
    }
    if snapshot.admin_telemetry_loading && snapshot.admin_telemetry.is_none() {
        h += 64.0;
    } else if let Some(summary) = snapshot.admin_telemetry.as_ref() {
        h += 122.0 + 94.0 + recent_errors_card_height(summary.recent_errors.len());
    } else {
        h += 64.0;
    }
    h + 8.0
}

pub(crate) fn compute_metrics_layout(
    modal: &mut SettingsModalState,
    layout: &mut SettingsModalLayout,
    snapshot: &AppStateSnapshot,
    area: Rect,
    ts: &mut TextSystem,
    scale: f32,
) {
    let s = safe_scale(scale);
    let vp = snap_rect(area, s);
    layout.metrics_viewport_rect = Some(vp);

    let content_h = metrics_content_height(snapshot);
    modal.metrics_scroll.set_bounds(vp.h, content_h, s);

    if !is_admin_user(snapshot) {
        return;
    }

    let scroll_y = modal.metrics_scroll.offset_dp(s);
    let toolbar_y = area.y - scroll_y + LIVE_BLOCK_H + ADMIN_SECTION_GAP + ADMIN_HEADER_H;
    let (cx, cw) = (area.x, area.w);

    let w_1h = measure_button_width(ts, "1ч", None, ButtonStyle::Primary, s).max(48.0);
    let w_24h = measure_button_width(ts, "24ч", None, ButtonStyle::Primary, s).max(56.0);
    let w_7d = measure_button_width(ts, "7д", None, ButtonStyle::Primary, s).max(48.0);
    let w_refresh = measure_button_width(
        ts,
        "Обновить",
        Some(Icon::Refresh),
        ButtonStyle::Secondary,
        s,
    )
    .max(114.0)
    .min((cw - w_1h - w_24h - w_7d - 32.0).max(96.0));

    let gap = 8.0;
    let x_1h = cx;
    let x_24h = x_1h + w_1h + gap;
    let x_7d = x_24h + w_24h + gap;
    let x_refresh = (cx + cw - w_refresh).max(x_7d + w_7d + gap);

    layout.metrics_period_1h_rect = Some(snap_rect(
        Rect::new(x_1h, toolbar_y, w_1h, ADMIN_TOOLBAR_H),
        s,
    ));
    layout.metrics_period_24h_rect = Some(snap_rect(
        Rect::new(x_24h, toolbar_y, w_24h, ADMIN_TOOLBAR_H),
        s,
    ));
    layout.metrics_period_7d_rect = Some(snap_rect(
        Rect::new(x_7d, toolbar_y, w_7d, ADMIN_TOOLBAR_H),
        s,
    ));
    layout.metrics_refresh_rect = Some(snap_rect(
        Rect::new(x_refresh, toolbar_y, w_refresh, ADMIN_TOOLBAR_H),
        s,
    ));
}

impl SettingsModalState {
    pub(crate) fn handle_metrics_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if !is_admin_user(snapshot) {
            return;
        }
        if self
            .layout
            .metrics_viewport_rect
            .is_some_and(|vp| !rect_contains(vp, x, y))
        {
            return;
        }
        if self
            .layout
            .metrics_period_1h_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminLoadTelemetry { hours: 1 }));
        } else if self
            .layout
            .metrics_period_24h_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminLoadTelemetry {
                hours: 24,
            }));
        } else if self
            .layout
            .metrics_period_7d_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminLoadTelemetry {
                hours: 168,
            }));
        } else if !snapshot.admin_telemetry_loading
            && self
                .layout
                .metrics_refresh_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminLoadTelemetry {
                hours: snapshot.admin_telemetry_hours.max(1),
            }));
        }
    }

    pub(crate) fn render_metrics_tab(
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
        let vp = self.layout.metrics_viewport_rect.unwrap_or(rect);
        let scroll_y = self.metrics_scroll.offset_dp(s);
        let top_y = rect.y - scroll_y;
        let pointer_in_vp = self
            .pointer_pos()
            .is_some_and(|(x, y)| rect_contains(vp, x, y));

        list.push_clip(vp);

        // Block 1 (visible to all users): Live client pipeline telemetry.
        render_live_client_telemetry(list, ts, snapshot, rect.x, top_y, rect.w, s);

        // Block 2 (visible to admins only): Historical server telemetry.
        if is_admin_user(snapshot) {
            let admin_y = top_y + LIVE_BLOCK_H + ADMIN_SECTION_GAP;
            draw_text(
                list,
                ts,
                (snap_dp(rect.x, s), snap_dp(admin_y, s)),
                rect.w,
                "СЕРВЕРНАЯ ТЕЛЕМЕТРИЯ",
                TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
                s,
            );

            let btn_state_in_vp = |r: Rect, disabled: bool| {
                if pointer_in_vp {
                    self.button_state(r, disabled)
                } else {
                    ButtonState {
                        hovered: false,
                        pressed: false,
                        disabled,
                    }
                }
            };

            let selected_hours = snapshot.admin_telemetry_hours;
            for (hours, label, btn_rect) in [
                (1u32, "1ч", self.layout.metrics_period_1h_rect),
                (24u32, "24ч", self.layout.metrics_period_24h_rect),
                (168u32, "7д", self.layout.metrics_period_7d_rect),
            ] {
                if let Some(r) = btn_rect {
                    let st = btn_state_in_vp(r, false);
                    apply_button_cursor(st, cursor);
                    let style = if selected_hours == hours {
                        ButtonStyle::Primary
                    } else {
                        ButtonStyle::Secondary
                    };
                    draw_button(list, ts, icons, r, flat_btn(label, None, style, st), s);
                }
            }
            if let Some(r) = self.layout.metrics_refresh_rect {
                let st = btn_state_in_vp(r, snapshot.admin_telemetry_loading);
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    r,
                    flat_btn("Обновить", Some(Icon::Refresh), ButtonStyle::Secondary, st),
                    s,
                );
            }

            let mut cur_y = admin_y + ADMIN_HEADER_H + ADMIN_TOOLBAR_H + 10.0;

            if let Some(err) = snapshot.admin_telemetry_error.as_deref() {
                let err_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 34.0), s);
                draw_card_with_fill(
                    list,
                    err_card,
                    8.0,
                    palette::ERROR.with_alpha(0.14),
                    palette::ERROR,
                    s,
                );
                draw_text(
                    list,
                    ts,
                    (snap_dp(err_card.x + 12.0, s), snap_dp(err_card.y + 9.0, s)),
                    (err_card.w - 24.0).max(40.0),
                    err,
                    TextStyle::sans(12.0, palette::ERROR).ellipsis(),
                    s,
                );
                cur_y += 42.0;
            }

            if snapshot.admin_telemetry_loading && snapshot.admin_telemetry.is_none() {
                let card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 64.0), s);
                draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
                draw_text(
                    list,
                    ts,
                    (snap_dp(card.x + 16.0, s), snap_dp(card.y + 22.0, s)),
                    (card.w - 32.0).max(80.0),
                    "Загрузка метрик…",
                    TextStyle::sans(13.5, palette::TEXT_SECONDARY).ellipsis(),
                    s,
                );
            } else if let Some(summary) = snapshot.admin_telemetry.as_ref() {
                let call_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 112.0), s);
                draw_call_quality_card(list, ts, call_card, summary, s);
                cur_y += 122.0;

                let msg_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 84.0), s);
                draw_messages_errors_card(list, ts, msg_card, summary, s);
                cur_y += 94.0;

                let err_h = recent_errors_card_height(summary.recent_errors.len());
                let err_list_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, err_h), s);
                draw_recent_errors_card(list, ts, err_list_card, &summary.recent_errors, s);
            } else {
                let card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 64.0), s);
                draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
                draw_text(
                    list,
                    ts,
                    (snap_dp(card.x + 16.0, s), snap_dp(card.y + 22.0, s)),
                    (card.w - 32.0).max(80.0),
                    "Нет данных за выбранный период",
                    TextStyle::sans(13.5, palette::TEXT_MUTED).ellipsis(),
                    s,
                );
            }
        }

        list.pop_clip();
        self.metrics_scroll.draw_scrollbar(list, vp, s);
        if self.metrics_scroll.is_hovered() || self.metrics_scroll.is_dragging() {
            *cursor = UiCursor::Pointer;
        }
    }
}

fn render_live_client_telemetry(
    list: &mut DrawList,
    ts: &mut TextSystem,
    snapshot: &AppStateSnapshot,
    x: f32,
    y: f32,
    w: f32,
    s: f32,
) {
    let t: &CallPipelineTelemetry = &snapshot.call_pipeline_telemetry;
    let rtt = t.network_rtt_ms.or(snapshot.connection_quality.rtt_ms);

    // Sub-block 1a: Audio pipeline (ms)
    let audio_card = snap_rect(Rect::new(x, y, w, AUDIO_CARD_H), s);
    draw_card_with_fill(list, audio_card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (
            snap_dp(audio_card.x + 16.0, s),
            snap_dp(audio_card.y + 10.0, s),
        ),
        (audio_card.w - 140.0).max(120.0),
        "ТЕЛЕМЕТРИЯ КЛИЕНТА (LIVE)",
        TextStyle::sans_bold(11.0, palette::TEXT_MUTED).ellipsis(),
        s,
    );
    let (status_lbl, status_col) = if snapshot.active_call.is_some() {
        ("Активный звонок", palette::SUCCESS)
    } else {
        ("Вне звонка", palette::TEXT_MUTED)
    };
    draw_text(
        list,
        ts,
        (
            snap_dp(audio_card.right() - 122.0, s),
            snap_dp(audio_card.y + 10.0, s),
        ),
        106.0,
        status_lbl,
        TextStyle::sans(11.0, status_col).ellipsis(),
        s,
    );
    draw_text(
        list,
        ts,
        (
            snap_dp(audio_card.x + 16.0, s),
            snap_dp(audio_card.y + 27.0, s),
        ),
        audio_card.w - 32.0,
        "Аудио-тракт (мс)",
        TextStyle::sans(11.5, palette::TEXT_SECONDARY),
        s,
    );
    let audio_tiles = [
        ("Захват", fmt_opt_f32_ms(t.audio_capture_ms), palette::TEXT),
        (
            "Очередь",
            fmt_opt_f32_ms(t.audio_capture_queue_ms),
            palette::TEXT,
        ),
        (
            "Кодирование",
            fmt_opt_f32_ms(t.audio_encode_ms),
            palette::TEXT,
        ),
        ("RTT", fmt_opt_u32_ms(rtt), palette::TEXT),
        (
            "JitterBuf",
            fmt_opt_f32_ms(t.audio_jitter_buffer_ms),
            palette::TEXT,
        ),
        (
            "Playout",
            fmt_opt_f32_ms(t.audio_playout_delay_ms),
            palette::TEXT,
        ),
        ("Декодер", fmt_opt_f32_ms(t.audio_decode_ms), palette::TEXT),
        (
            "Потери",
            fmt_opt_f32_pct(t.audio_loss_pct),
            if t.audio_loss_pct.is_some_and(|v| v > 3.0) {
                palette::WARNING
            } else {
                palette::TEXT
            },
        ),
    ];
    draw_live_tile_grid(
        list,
        ts,
        Rect::new(
            audio_card.x + 16.0,
            audio_card.y + 44.0,
            (audio_card.w - 32.0).max(160.0),
            TILE_H * 2.0 + TILE_ROW_GAP,
        ),
        4,
        &audio_tiles,
        s,
    );

    // Sub-block 1b: Video pipeline (ms)
    let video_y = y + AUDIO_CARD_H + LIVE_CARD_GAP;
    let video_card = snap_rect(Rect::new(x, video_y, w, VIDEO_CARD_H), s);
    draw_card_with_fill(list, video_card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (
            snap_dp(video_card.x + 16.0, s),
            snap_dp(video_card.y + 10.0, s),
        ),
        video_card.w - 32.0,
        "Видео-тракт (мс)",
        TextStyle::sans_bold(11.5, palette::TEXT_SECONDARY),
        s,
    );
    let video_tiles = [
        ("Захват", fmt_opt_f32_ms(t.video_capture_ms), palette::TEXT),
        (
            "Кодирование",
            fmt_opt_f32_ms(t.video_encode_ms),
            palette::TEXT,
        ),
        (
            "JitterBuf",
            fmt_opt_f32_ms(t.video_jitter_buffer_ms),
            palette::TEXT,
        ),
        ("Декодер", fmt_opt_f32_ms(t.video_decode_ms), palette::TEXT),
        ("Рендер", fmt_opt_f32_ms(t.video_render_ms), palette::TEXT),
        (
            "Дропы",
            t.video_dropped_frames.to_string(),
            if t.video_dropped_frames > 0 {
                palette::WARNING
            } else {
                palette::TEXT
            },
        ),
    ];
    draw_live_tile_grid(
        list,
        ts,
        Rect::new(
            video_card.x + 16.0,
            video_card.y + 28.0,
            (video_card.w - 32.0).max(160.0),
            TILE_H * 2.0 + TILE_ROW_GAP,
        ),
        3,
        &video_tiles,
        s,
    );

    // Sub-block 1c: Audio xruns / drops & local log path
    let xrun_y = video_y + VIDEO_CARD_H + LIVE_CARD_GAP;
    let xrun_card = snap_rect(Rect::new(x, xrun_y, w, XRUN_CARD_H), s);
    draw_card_with_fill(list, xrun_card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (
            snap_dp(xrun_card.x + 16.0, s),
            snap_dp(xrun_card.y + 10.0, s),
        ),
        xrun_card.w - 32.0,
        "Аудио xrun / сбросы и локальный лог",
        TextStyle::sans_bold(11.5, palette::TEXT_SECONDARY),
        s,
    );
    let warn_if = |v: u64| {
        if v > 0 {
            palette::WARNING
        } else {
            palette::TEXT
        }
    };
    let xrun_tiles = [
        (
            "Очередь захвата",
            fmt_xrun_pair(t.capture_overflow_events, t.capture_dropped_samples),
            warn_if(t.capture_overflow_events | t.capture_dropped_samples),
        ),
        (
            "Микшер",
            fmt_xrun_pair(t.mixer_overflow_events, t.mixer_dropped_samples),
            warn_if(t.mixer_overflow_events | t.mixer_dropped_samples),
        ),
        (
            "Playout дропы",
            fmt_xrun_pair(t.playout_overflow_events, t.playout_dropped_samples),
            warn_if(t.playout_overflow_events | t.playout_dropped_samples),
        ),
        (
            "Underrun",
            t.playout_underrun_events.to_string(),
            warn_if(t.playout_underrun_events),
        ),
        (
            "Ошибки",
            t.audio_backend_errors.to_string(),
            if t.audio_backend_errors > 0 {
                palette::ERROR
            } else {
                palette::TEXT
            },
        ),
        (
            "Callback мс",
            fmt_opt_f32_ms(t.actual_callback_ms),
            palette::TEXT,
        ),
    ];
    draw_live_tile_grid(
        list,
        ts,
        Rect::new(
            xrun_card.x + 16.0,
            xrun_card.y + 28.0,
            (xrun_card.w - 32.0).max(160.0),
            TILE_H * 2.0 + TILE_ROW_GAP,
        ),
        3,
        &xrun_tiles,
        s,
    );

    let log_y = snap_dp(xrun_card.y + 132.0, s);
    draw_text(
        list,
        ts,
        (snap_dp(xrun_card.x + 16.0, s), log_y),
        76.0,
        "Лог клиента:",
        TextStyle::sans(11.5, palette::TEXT_MUTED),
        s,
    );
    let log_display = snapshot
        .client_log_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|p| truncate_path_middle(p, 58))
        .unwrap_or_else(|| "—".to_string());
    draw_text(
        list,
        ts,
        (snap_dp(xrun_card.x + 96.0, s), log_y),
        (xrun_card.w - 112.0).max(80.0),
        &log_display,
        TextStyle::mono(11.5, palette::TEXT_SECONDARY).ellipsis(),
        s,
    );
}

fn draw_live_tile_grid(
    list: &mut DrawList,
    ts: &mut TextSystem,
    area: Rect,
    cols: usize,
    items: &[(&str, String, Color)],
    s: f32,
) {
    let cols = cols.max(1);
    let tile_w =
        ((area.w - TILE_COL_GAP * (cols.saturating_sub(1) as f32)) / cols as f32).max(64.0);
    for (idx, (label, value, val_col)) in items.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = area.x + col as f32 * (tile_w + TILE_COL_GAP);
        let ty = area.y + row as f32 * (TILE_H + TILE_ROW_GAP);
        let tile = snap_rect(Rect::new(tx, ty, tile_w, TILE_H), s);
        draw_card_with_fill(
            list,
            tile,
            6.0,
            palette::CODE_BG,
            palette::BORDER.with_alpha(0.65),
            s,
        );
        let inner_w = (tile.w - 16.0).max(36.0);
        draw_text(
            list,
            ts,
            (snap_dp(tile.x + 8.0, s), snap_dp(tile.y + 5.0, s)),
            inner_w,
            label,
            TextStyle::sans(10.5, palette::TEXT_MUTED).ellipsis(),
            s,
        );
        let display_col = if value == "—" {
            palette::TEXT_MUTED
        } else {
            *val_col
        };
        draw_text(
            list,
            ts,
            (snap_dp(tile.x + 8.0, s), snap_dp(tile.y + 21.0, s)),
            inner_w,
            value,
            TextStyle::sans_bold(12.5, display_col).ellipsis(),
            s,
        );
    }
}

pub(crate) fn fmt_opt_f32_ms(value: Option<f32>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.1} мс"),
        _ => "—".to_string(),
    }
}

pub(crate) fn fmt_opt_u32_ms(value: Option<u32>) -> String {
    match value {
        Some(v) => format!("{v} мс"),
        None => "—".to_string(),
    }
}

fn fmt_opt_f32_pct(value: Option<f32>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.1}%"),
        _ => "—".to_string(),
    }
}

fn fmt_xrun_pair(events: u64, dropped_samples: u64) -> String {
    if dropped_samples == 0 {
        events.to_string()
    } else {
        format!("{events} ({dropped_samples} с.)")
    }
}

fn draw_call_quality_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    summary: &AdminTelemetrySummaryDto,
    s: f32,
) {
    draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (snap_dp(card.x + 16.0, s), snap_dp(card.y + 12.0, s)),
        180.0,
        "КАЧЕСТВО ЗВОНКОВ",
        TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
        s,
    );
    let meta = format!(
        "Замеров: {}  ·  Клиентов: {}",
        summary.call_samples, summary.active_reporters
    );
    let meta_x = card.x + 204.0;
    let meta_w = (card.right() - 16.0 - meta_x).max(80.0);
    draw_text(
        list,
        ts,
        (snap_dp(meta_x, s), snap_dp(card.y + 12.0, s)),
        meta_w,
        &meta,
        TextStyle::sans(11.5, palette::TEXT_SECONDARY).ellipsis(),
        s,
    );

    let tile_gap = 10.0;
    let tile_w = ((card.w - 32.0 - tile_gap * 2.0) / 3.0).max(80.0);
    let tile_y = card.y + 36.0;
    let tile_h = 62.0;

    let tiles = [
        (
            "RTT",
            fmt_ms("avg", summary.avg_rtt_ms),
            fmt_ms("p95", summary.p95_rtt_ms),
        ),
        (
            "Jitter",
            fmt_ms("avg", summary.avg_jitter_ms),
            fmt_ms("p95", summary.p95_jitter_ms),
        ),
        (
            "Потери",
            fmt_pct("avg", summary.avg_packet_loss_pct),
            fmt_pct("p95", summary.p95_packet_loss_pct),
        ),
    ];

    for (idx, (label, avg_str, p95_str)) in tiles.into_iter().enumerate() {
        let tx = card.x + 16.0 + idx as f32 * (tile_w + tile_gap);
        let tile = snap_rect(Rect::new(tx, tile_y, tile_w, tile_h), s);
        draw_card_with_fill(
            list,
            tile,
            8.0,
            palette::CODE_BG,
            palette::BORDER.with_alpha(0.65),
            s,
        );
        let inner_w = (tile.w - 20.0).max(40.0);
        draw_text(
            list,
            ts,
            (snap_dp(tile.x + 10.0, s), snap_dp(tile.y + 6.0, s)),
            inner_w,
            label,
            TextStyle::sans(11.0, palette::TEXT_MUTED).ellipsis(),
            s,
        );
        draw_text(
            list,
            ts,
            (snap_dp(tile.x + 10.0, s), snap_dp(tile.y + 22.0, s)),
            inner_w,
            &avg_str,
            TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
            s,
        );
        draw_text(
            list,
            ts,
            (snap_dp(tile.x + 10.0, s), snap_dp(tile.y + 42.0, s)),
            inner_w,
            &p95_str,
            TextStyle::sans(11.5, palette::TEXT_SECONDARY).ellipsis(),
            s,
        );
    }
}

fn draw_messages_errors_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    summary: &AdminTelemetrySummaryDto,
    s: f32,
) {
    draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (snap_dp(card.x + 16.0, s), snap_dp(card.y + 12.0, s)),
        (card.w - 32.0).max(80.0),
        "СООБЩЕНИЯ И ОШИБКИ",
        TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
        s,
    );

    let gap = 16.0;
    let inner_w = (card.w - 32.0 - gap).max(160.0);
    let left_w = (inner_w * 0.56).floor();
    let right_w = (inner_w - left_w).max(80.0);
    let left_x = card.x + 16.0;
    let right_x = left_x + left_w + gap;

    let msg_cap = format!("Доставка сообщений ({})", summary.message_samples);
    let msg_val = match (summary.avg_message_e2e_ms, summary.p95_message_e2e_ms) {
        (Some(avg), Some(p95)) => format!(
            "avg {} мс  ·  p95 {} мс",
            avg.round() as i64,
            p95.round() as i64
        ),
        (Some(avg), None) => format!("avg {} мс  ·  p95 —", avg.round() as i64),
        (None, Some(p95)) => format!("avg —  ·  p95 {} мс", p95.round() as i64),
        (None, None) => "—".to_string(),
    };
    draw_text(
        list,
        ts,
        (snap_dp(left_x, s), snap_dp(card.y + 34.0, s)),
        left_w,
        &msg_cap,
        TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
        s,
    );
    draw_text(
        list,
        ts,
        (snap_dp(left_x, s), snap_dp(card.y + 53.0, s)),
        left_w,
        &msg_val,
        TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
        s,
    );

    let err_total = summary.ws_errors + summary.rtc_errors + summary.upload_errors;
    let err_val = format!(
        "{} / {} / {}",
        summary.ws_errors, summary.rtc_errors, summary.upload_errors
    );
    let err_col = if err_total > 0 {
        palette::ERROR
    } else {
        palette::TEXT_SECONDARY
    };
    draw_text(
        list,
        ts,
        (snap_dp(right_x, s), snap_dp(card.y + 34.0, s)),
        right_w,
        "Ошибки WS / RTC / Upload",
        TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
        s,
    );
    draw_text(
        list,
        ts,
        (snap_dp(right_x, s), snap_dp(card.y + 53.0, s)),
        right_w,
        &err_val,
        TextStyle::sans_bold(13.5, err_col).ellipsis(),
        s,
    );
}

fn draw_recent_errors_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    errors: &[AdminTelemetryErrorItemDto],
    s: f32,
) {
    draw_card_with_fill(list, card, 10.0, palette::BG, palette::BORDER, s);
    draw_text(
        list,
        ts,
        (snap_dp(card.x + 16.0, s), snap_dp(card.y + 12.0, s)),
        (card.w - 32.0).max(80.0),
        "ПОСЛЕДНИЕ ОШИБКИ",
        TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
        s,
    );

    if errors.is_empty() {
        draw_text(
            list,
            ts,
            (snap_dp(card.x + 16.0, s), snap_dp(card.y + 40.0, s)),
            (card.w - 32.0).max(80.0),
            "Ошибок за выбранный период нет",
            TextStyle::sans(13.0, palette::TEXT_MUTED).ellipsis(),
            s,
        );
        return;
    }

    let list_top = card.y + 34.0;
    let avail_h = (card.bottom() - 10.0 - list_top).max(ERROR_ROW_H);
    let max_rows = ((avail_h / ERROR_ROW_H).floor() as usize).clamp(1, MAX_RECENT_ERRORS);

    let x_time = card.x + 16.0;
    let w_time = 44.0;
    let x_kind = x_time + w_time + 8.0;
    let w_kind = 62.0;
    let x_code = x_kind + w_kind + 8.0;
    let w_code = ((card.w - 32.0) * 0.36).clamp(110.0, 196.0);
    let x_plat = x_code + w_code + 8.0;
    let w_plat = 82.0;
    let x_user = x_plat + w_plat + 8.0;
    let w_user = (card.right() - 16.0 - x_user).max(60.0);

    for (idx, item) in errors.iter().take(max_rows).enumerate() {
        let ry = list_top + idx as f32 * ERROR_ROW_H;
        if idx > 0 {
            list.rect(
                snap_rect(Rect::new(card.x + 16.0, ry, card.w - 32.0, 1.0), s),
                palette::BORDER.with_alpha(0.55),
            );
        }
        let text_y = snap_dp(ry + 5.0, s);
        let time_str = item.occurred_at.format("%H:%M").to_string();
        draw_text(
            list,
            ts,
            (snap_dp(x_time, s), text_y),
            w_time,
            &time_str,
            TextStyle::mono(11.5, palette::TEXT_MUTED).ellipsis(),
            s,
        );
        let (kind_lbl, kind_col) = error_kind_badge(item.kind);
        draw_text(
            list,
            ts,
            (snap_dp(x_kind, s), text_y),
            w_kind,
            kind_lbl,
            TextStyle::sans_bold(11.5, kind_col).ellipsis(),
            s,
        );
        let code_str = item.error_code.as_deref().unwrap_or("—");
        draw_text(
            list,
            ts,
            (snap_dp(x_code, s), text_y),
            w_code,
            code_str,
            TextStyle::mono(11.5, palette::TEXT).ellipsis(),
            s,
        );
        let plat_str = item.platform.as_deref().unwrap_or("—");
        draw_text(
            list,
            ts,
            (snap_dp(x_plat, s), text_y),
            w_plat,
            plat_str,
            TextStyle::sans(11.5, palette::TEXT_SECONDARY).ellipsis(),
            s,
        );
        draw_text(
            list,
            ts,
            (snap_dp(x_user, s), text_y),
            w_user,
            &item.username,
            TextStyle::sans(11.5, palette::TEXT_SECONDARY).ellipsis(),
            s,
        );
    }
}

fn fmt_ms(prefix: &str, value: Option<f64>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{prefix} {} мс", v.round() as i64),
        _ => format!("{prefix} —"),
    }
}

fn fmt_pct(prefix: &str, value: Option<f64>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{prefix} {v:.1}%"),
        _ => format!("{prefix} —"),
    }
}

fn error_kind_badge(kind: TelemetryEventKind) -> (&'static str, Color) {
    match kind {
        TelemetryEventKind::WsError => ("WS", palette::WARNING),
        TelemetryEventKind::RtcError => ("RTC", palette::ERROR),
        TelemetryEventKind::UploadError => ("Upload", palette::ACCENT_FOCUS),
        TelemetryEventKind::AuthError => ("Auth", palette::ERROR),
        TelemetryEventKind::UpdateError => ("Update", palette::WARNING),
        TelemetryEventKind::AudioGlitch => ("Audio", palette::WARNING),
        TelemetryEventKind::ScreenShareEvent => ("Screen", palette::ACCENT_FOCUS),
        TelemetryEventKind::AppLifecycle => ("App", palette::TEXT_SECONDARY),
        TelemetryEventKind::CallSample => ("Call", palette::TEXT_SECONDARY),
        TelemetryEventKind::CallEnded => ("End", palette::TEXT_SECONDARY),
        TelemetryEventKind::MessageE2e => ("Msg", palette::TEXT_SECONDARY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_telemetry_formatters_never_fake_zero_for_none() {
        assert_eq!(fmt_opt_f32_ms(None), "—");
        assert_eq!(fmt_opt_f32_ms(Some(f32::NAN)), "—");
        assert_eq!(fmt_opt_f32_ms(Some(12.36)), "12.4 мс");
        assert_eq!(fmt_opt_u32_ms(None), "—");
        assert_eq!(fmt_opt_u32_ms(Some(28)), "28 мс");
        assert_eq!(fmt_opt_f32_pct(None), "—");
        assert_eq!(fmt_opt_f32_pct(Some(1.26)), "1.3%");
    }
}
