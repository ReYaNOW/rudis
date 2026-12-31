//! Offscreen scene factories for telemetry settings, RTC audio controls,
//! participant context menus, and admin/client metrics views.

use chrono::{TimeZone, Utc};
use rudis_core::traits::{CallPipelineTelemetry, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, ConnectionQuality,
    RemoteAudioOverrideView,
};
use rudis_draw::{DrawList, TextureIds};
use rudis_proto::{
    AdminTelemetryErrorItemDto, AdminTelemetrySummaryDto, CallKind, CallParticipantState,
    CallStatus, TelemetryEventKind,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ElementState, Modifiers, MouseButtonKind, SettingsTab, UiApp, UiInputEvent, Viewport,
};
use uuid::Uuid;

use crate::{scene_chat_filled, scene_settings_admin, scene_settings_audio_video};

const QHD_WIDTH: u32 = 2560;
const QHD_HEIGHT: u32 = 1440;
const QHD_SCALE: f32 = 1.333;

fn layout_scene_qhd(app: &mut UiApp) {
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(QHD_SCALE);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut ts,
        &mut icons,
        Viewport::new(QHD_WIDTH, QHD_HEIGHT, QHD_SCALE),
    );
}

/// Returns populated real-time audio/video pipeline telemetry for offscreen scenes and tests.
pub fn sample_call_pipeline_telemetry() -> CallPipelineTelemetry {
    CallPipelineTelemetry {
        audio_capture_ms: Some(9.8),
        audio_capture_queue_ms: Some(2.4),
        audio_encode_ms: Some(3.1),
        network_rtt_ms: Some(24),
        audio_jitter_ms: Some(4),
        audio_jitter_buffer_ms: Some(18.5),
        audio_playout_delay_ms: Some(14.2),
        audio_playout_queue_ms: Some(3.6),
        audio_decode_ms: Some(1.9),
        audio_loss_pct: Some(0.4),
        capture_overflow_events: 1,
        capture_dropped_samples: 480,
        mixer_overflow_events: 0,
        mixer_dropped_samples: 0,
        playout_overflow_events: 1,
        playout_dropped_samples: 960,
        playout_underrun_events: 2,
        audio_backend_errors: 0,
        actual_callback_ms: Some(10.0),
        video_capture_ms: Some(6.4),
        video_encode_ms: Some(8.2),
        video_jitter_buffer_ms: Some(16.0),
        video_decode_ms: Some(5.3),
        video_render_ms: Some(2.1),
        video_dropped_frames: 3,
    }
}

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

/// Settings -> Audio & Video with mic gain (135%), master output (85%), active loopback mic test,
/// and live microphone level bar.
pub fn scene_settings_audio_controls() -> UiApp {
    let mut app = scene_settings_audio_video();
    let mut snap = app.snapshot().clone();
    snap.settings.mic_gain = 1.35;
    snap.settings.master_output_volume = 0.85;
    snap.settings.vad_threshold = -38.0;
    snap.settings.voice_mode = VoiceMode::Vad {
        threshold_db: -38.0,
    };
    snap.mic_test_active = true;
    snap.local_mic_level = 0.68;
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    app
}

/// Active group call with 2 `Joined`, 1 `Left`, and 1 `Declined` participant, an active admin
/// remote audio override banner, and the self-card microphone gain popover open.
pub fn scene_call_left_filtered_self_mic() -> UiApp {
    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 55, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let maks_id = Uuid::from_u128(0x04);
    let group_id = Uuid::from_u128(0x10);
    let call_id = Uuid::from_u128(0x910);

    snap.settings.mic_gain = 1.4;
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(22),
        jitter_ms: Some(3),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.remote_audio_override = Some(RemoteAudioOverrideView {
        call_id,
        actor_user_id: Uuid::from_u128(0x09),
        actor_display_name: "Админ".to_string(),
        vad_threshold_db: Some(-36.0),
        mic_gain: Some(1.4),
    });
    snap.active_call = Some(ActiveCallState {
        call_id,
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: true,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(22),
                vad_threshold_db: Some(-36.0),
                mic_gain: Some(1.4),
            },
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.15,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(38),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: alex_id,
                display_name: "Алексей".to_string(),
                state: CallParticipantState::Left,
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: maks_id,
                display_name: "Макс".to_string(),
                state: CallParticipantState::Declined,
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });
    app.apply_snapshot(snap);
    layout_scene_qhd(&mut app);

    if let Some((_, vol_rect)) = app
        .call_panel()
        .call_layout()
        .volume_btn_rects
        .iter()
        .find(|(uid, _)| *uid == me_id)
        .copied()
    {
        let cx = vol_rect.x + vol_rect.w * 0.5;
        let cy = vol_rect.y + vol_rect.h * 0.5;
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
    }
    app
}

/// Active group call with an admin right-click participant context menu open on a `Joined` peer
/// showing route ping (`24 + 44 = 68 ms`), local volume, and admin remote VAD/Gain controls.
pub fn scene_call_context_menu_admin() -> UiApp {
    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 56, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let group_id = Uuid::from_u128(0x10);
    let call_id = Uuid::from_u128(0x911);

    if let Some(me) = snap.me.as_mut() {
        me.is_admin = true;
    }
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(24),
        jitter_ms: Some(3),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.active_call = Some(ActiveCallState {
        call_id,
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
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
                rtt_ms: Some(24),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: true,
                local_volume: 1.2,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(44),
                vad_threshold_db: Some(-38.0),
                mic_gain: Some(1.25),
            },
            CallParticipantView {
                user_id: alex_id,
                display_name: "Алексей".to_string(),
                state: CallParticipantState::Joined,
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
                rtt_ms: Some(51),
                vad_threshold_db: Some(-45.0),
                mic_gain: Some(0.95),
            },
        ],
    });
    app.apply_snapshot(snap);
    layout_scene_qhd(&mut app);

    if let Some((_, tile)) = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == oleg_id)
        .copied()
    {
        let rx = tile.x + tile.w * 0.45;
        let ry = tile.y + tile.h * 0.35;
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Pressed,
            x_dp: rx,
            y_dp: ry,
            modifiers: Modifiers::default(),
        });
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Released,
            x_dp: rx,
            y_dp: ry,
            modifiers: Modifiers::default(),
        });
    }
    app
}

/// Active DM call with a non-admin user opening the right-click context menu on the peer
/// showing route ping (`19 + 31 = 50 ms`) and local volume, with admin controls hidden.
pub fn scene_call_context_menu_dm_user() -> UiApp {
    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 57, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let dm_oleg_id = Uuid::from_u128(0x20);
    let call_id = Uuid::from_u128(0x912);

    if let Some(me) = snap.me.as_mut() {
        me.is_admin = false;
    }
    snap.selected_chat_id = Some(dm_oleg_id);
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(19),
        jitter_ms: Some(2),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.active_call = Some(ActiveCallState {
        call_id,
        chat_id: dm_oleg_id,
        kind: CallKind::Dm,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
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
                rtt_ms: Some(19),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: true,
                local_volume: 1.15,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(31),
                vad_threshold_db: Some(-40.0),
                mic_gain: Some(1.1),
            },
        ],
    });
    app.apply_snapshot(snap);
    layout_scene_qhd(&mut app);

    if let Some((_, tile)) = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == oleg_id)
        .copied()
    {
        let rx = tile.x + tile.w * 0.45;
        let ry = tile.y + tile.h * 0.35;
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Pressed,
            x_dp: rx,
            y_dp: ry,
            modifiers: Modifiers::default(),
        });
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Released,
            x_dp: rx,
            y_dp: ry,
            modifiers: Modifiers::default(),
        });
    }
    app
}

fn attach_live_client_telemetry(snap: &mut AppStateSnapshot) {
    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 55, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let group_id = Uuid::from_u128(0x10);

    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(24),
        jitter_ms: Some(4),
        loss_pct: 0.4,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.call_pipeline_telemetry = sample_call_pipeline_telemetry();
    snap.client_log_path = Some("/home/user/.local/state/rudis/logs/rudis-desktop.log".to_string());
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(0x913),
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: true,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: true,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(24),
                vad_threshold_db: Some(-38.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(44),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
        ],
    });
}

/// Non-admin Settings -> Metrics modal showing live client audio/video pipeline telemetry,
/// xrun counters, and the local client log path (with admin server section hidden).
pub fn scene_settings_metrics_client_live() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    if let Some(me) = snap.me.as_mut() {
        me.is_admin = false;
    }
    snap.admin_telemetry = None;
    snap.admin_telemetry_loading = false;
    snap.admin_telemetry_error = None;
    attach_live_client_telemetry(&mut snap);
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    app
}

/// Admin Settings -> Metrics modal combining live client pipeline telemetry at the top
/// with historical server telemetry below.
pub fn scene_settings_metrics_admin_combined() -> UiApp {
    let mut app = scene_settings_metrics_filled();
    let mut snap = app.snapshot().clone();
    attach_live_client_telemetry(&mut snap);
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    app
}

/// Admin Settings -> Metrics modal scrolled down to expose the server telemetry toolbar,
/// call/message summary cards, and recent errors table.
pub fn scene_settings_metrics_admin_scrolled() -> UiApp {
    let mut app = scene_settings_metrics_admin_combined();
    layout_scene_qhd(&mut app);
    if let Some(vp) = app.settings_modal().layout().metrics_viewport_rect {
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 520.0,
            x_dp: vp.x + vp.w * 0.5,
            y_dp: vp.y + vp.h * 0.5,
        });
        app.settle_animations();
    }
    app
}
