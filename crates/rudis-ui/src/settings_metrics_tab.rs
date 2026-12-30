//! Admin "Метрики" tab layout, input handling, and rendering for [`SettingsModalState`].

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{AdminTelemetryErrorItemDto, AdminTelemetrySummaryDto, TelemetryEventKind};
use rudis_text::{Icon, TextStyle, TextSystem};

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::settings_modal::{SettingsModalLayout, SettingsModalState, is_admin_user};
use crate::settings_tabs::flat_btn;
use crate::widgets::{
    ButtonStyle, apply_button_cursor, draw_button, draw_card_with_fill, measure_button_width,
    rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{UiAction, UiCursor};

const MAX_RECENT_ERRORS: usize = 9;
const ERROR_ROW_H: f32 = 26.0;

pub(crate) fn compute_metrics_layout(
    layout: &mut SettingsModalLayout,
    cx: f32,
    cy: f32,
    cw: f32,
    ts: &mut TextSystem,
    scale: f32,
) {
    let s = safe_scale(scale);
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

    layout.metrics_period_1h_rect = Some(snap_rect(Rect::new(x_1h, cy, w_1h, 30.0), s));
    layout.metrics_period_24h_rect = Some(snap_rect(Rect::new(x_24h, cy, w_24h, 30.0), s));
    layout.metrics_period_7d_rect = Some(snap_rect(Rect::new(x_7d, cy, w_7d, 30.0), s));
    layout.metrics_refresh_rect = Some(snap_rect(Rect::new(x_refresh, cy, w_refresh, 30.0), s));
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
        if !is_admin_user(snapshot) {
            return;
        }
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);

        let selected_hours = snapshot.admin_telemetry_hours;
        for (hours, label, btn_rect) in [
            (1u32, "1ч", self.layout.metrics_period_1h_rect),
            (24u32, "24ч", self.layout.metrics_period_24h_rect),
            (168u32, "7д", self.layout.metrics_period_7d_rect),
        ] {
            if let Some(r) = btn_rect {
                let st = self.button_state(r, false);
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
            let st = self.button_state(r, snapshot.admin_telemetry_loading);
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

        let mut cur_y = rect.y + 40.0;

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
            let clip = snap_rect(
                Rect::new(
                    err_card.x + 10.0,
                    err_card.y + 2.0,
                    (err_card.w - 20.0).max(40.0),
                    err_card.h - 4.0,
                ),
                s,
            );
            list.push_clip(clip);
            draw_text(
                list,
                ts,
                (snap_dp(err_card.x + 12.0, s), snap_dp(err_card.y + 9.0, s)),
                (err_card.w - 24.0).max(40.0),
                err,
                TextStyle::sans(12.0, palette::ERROR).ellipsis(),
                s,
            );
            list.pop_clip();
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
            return;
        }

        let Some(summary) = snapshot.admin_telemetry.as_ref() else {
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
            return;
        };

        // Block 1: Call quality
        let call_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 112.0), s);
        draw_call_quality_card(list, ts, call_card, summary, s);
        cur_y += 122.0;

        // Block 2: Messages & error counters
        let msg_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, 84.0), s);
        draw_messages_errors_card(list, ts, msg_card, summary, s);
        cur_y += 94.0;

        // Block 3: Recent errors
        let rem_h = (rect.bottom() - cur_y).max(110.0);
        let err_list_card = snap_rect(Rect::new(rect.x, cur_y, rect.w, rem_h), s);
        draw_recent_errors_card(list, ts, err_list_card, &summary.recent_errors, s);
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
        TelemetryEventKind::CallSample => ("Call", palette::TEXT_SECONDARY),
        TelemetryEventKind::CallEnded => ("End", palette::TEXT_SECONDARY),
        TelemetryEventKind::MessageE2e => ("Msg", palette::TEXT_SECONDARY),
    }
}
