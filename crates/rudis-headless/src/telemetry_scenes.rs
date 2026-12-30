//! Offscreen scene factories for telemetry settings & admin metrics views.

use chrono::{TimeZone, Utc};
use rudis_proto::{AdminTelemetryErrorItemDto, AdminTelemetrySummaryDto, TelemetryEventKind};
use rudis_ui::{SettingsTab, UiApp};

use crate::{scene_chat_filled, scene_settings_admin};

/// Builds the Settings -> Notifications & Tray modal scene showing the telemetry toggle.
pub fn scene_settings_notifications_telemetry() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.settings.telemetry_enabled = true;
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    app
}

/// Builds the Admin Settings -> Metrics modal scene populated with call/message stats and errors.
pub fn scene_settings_metrics_filled() -> UiApp {
    let mut app = scene_settings_admin();
    let mut snap = app.snapshot().clone();
    let t = |h: u32, m: u32| {
        Utc.with_ymd_and_hms(2026, 12, 30, h, m, 0)
            .single()
            .unwrap_or_else(Utc::now)
    };
    snap.admin_telemetry_hours = 24;
    snap.admin_telemetry_loading = false;
    snap.admin_telemetry_error = None;
    snap.admin_telemetry = Some(AdminTelemetrySummaryDto {
        window_hours: 24,
        total_events: 1_248,
        active_reporters: 7,
        call_samples: 864,
        avg_rtt_ms: Some(28.4),
        p95_rtt_ms: Some(64.2),
        avg_jitter_ms: Some(4.6),
        p95_jitter_ms: Some(11.8),
        avg_packet_loss_pct: Some(0.3),
        p95_packet_loss_pct: Some(1.4),
        message_samples: 378,
        avg_message_e2e_ms: Some(42.0),
        p95_message_e2e_ms: Some(118.0),
        ws_errors: 3,
        rtc_errors: 2,
        upload_errors: 1,
        recent_errors: vec![
            AdminTelemetryErrorItemDto {
                occurred_at: t(23, 52),
                kind: TelemetryEventKind::RtcError,
                error_code: Some("ice_disconnected_timeout".to_string()),
                platform: Some("linux".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "oleg".to_string(),
            },
            AdminTelemetryErrorItemDto {
                occurred_at: t(23, 41),
                kind: TelemetryEventKind::WsError,
                error_code: Some("ws_reconnect_backoff_exceeded".to_string()),
                platform: Some("windows".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "alex_very_long_username_sample".to_string(),
            },
            AdminTelemetryErrorItemDto {
                occurred_at: t(23, 18),
                kind: TelemetryEventKind::UploadError,
                error_code: Some("http_502_bad_gateway_chunk_upload".to_string()),
                platform: Some("macos".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "maria".to_string(),
            },
            AdminTelemetryErrorItemDto {
                occurred_at: t(22, 47),
                kind: TelemetryEventKind::WsError,
                error_code: Some("ws_ping_timeout".to_string()),
                platform: Some("linux".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "dmitry".to_string(),
            },
            AdminTelemetryErrorItemDto {
                occurred_at: t(21, 55),
                kind: TelemetryEventKind::RtcError,
                error_code: Some("livekit_token_expired".to_string()),
                platform: Some("windows".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "maks".to_string(),
            },
            AdminTelemetryErrorItemDto {
                occurred_at: t(20, 30),
                kind: TelemetryEventKind::WsError,
                error_code: Some("ws_tls_handshake_reset".to_string()),
                platform: Some("macos".to_string()),
                client_version: Some("0.4.0".to_string()),
                username: "sergey".to_string(),
            },
        ],
    });
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    app
}

/// Builds the Admin Settings -> Metrics modal scene with an empty summary (no samples, no errors).
pub fn scene_settings_metrics_empty() -> UiApp {
    let mut app = scene_settings_admin();
    let mut snap = app.snapshot().clone();
    snap.admin_telemetry_hours = 1;
    snap.admin_telemetry_loading = false;
    snap.admin_telemetry_error = None;
    snap.admin_telemetry = Some(AdminTelemetrySummaryDto {
        window_hours: 1,
        total_events: 0,
        active_reporters: 0,
        call_samples: 0,
        avg_rtt_ms: None,
        p95_rtt_ms: None,
        avg_jitter_ms: None,
        p95_jitter_ms: None,
        avg_packet_loss_pct: None,
        p95_packet_loss_pct: None,
        message_samples: 0,
        avg_message_e2e_ms: None,
        p95_message_e2e_ms: None,
        ws_errors: 0,
        rtc_errors: 0,
        upload_errors: 0,
        recent_errors: Vec::new(),
    });
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    app
}
