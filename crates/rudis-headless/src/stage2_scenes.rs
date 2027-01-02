//! Deterministic QHD (`2560x1440`, scale `1.333`) headless scene builders and
//! layout-inspection helpers for Stage 2 (Screen Share & Global Hotkeys).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rudis_core::traits::{
    AudioAppSourceInfo, GlobalHotkeyAction, GlobalHotkeyBackendStatus, GlobalHotkeysConfig,
    HotkeyBinding, HotkeyKey, LocalScreenShareState, ModifierSet, ScreenAudioMode,
    ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig, ScreenSourceInfo,
    ScreenSourceKind, UiVideoFrame, VideoSlot,
};
use rudis_core::ui_contract::{ActiveCallState, CallParticipantView, ConnectionQuality};
use rudis_draw::{DrawList, Rect};
use rudis_proto::{CallKind, CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    CallTile, CallViewMode, ElementState, Modifiers, MouseButtonKind, SettingsTab, UiApp,
    UiInputEvent, Viewport, VolumeTarget,
};
use uuid::Uuid;

use crate::{render_ui_scene_png, scene_chat_filled};

/// Standard QHD physical render width for Stage 2 visual verification.
pub const STAGE2_WIDTH: u32 = 2560;
/// Standard QHD physical render height for Stage 2 visual verification.
pub const STAGE2_HEIGHT: u32 = 1440;
/// Standard HiDPI scale factor (`2560 / 1.333 ≈ 1920.48 dp`).
pub const STAGE2_SCALE: f32 = 1.333;

/// Fixed deterministic IDs matching [`scene_chat_filled`].
pub const ME_ID: Uuid = Uuid::from_u128(0x01);
pub const OLEG_ID: Uuid = Uuid::from_u128(0x02);
pub const ALEX_ID: Uuid = Uuid::from_u128(0x03);
pub const GROUP_ID: Uuid = Uuid::from_u128(0x10);
pub const CALL_ID: Uuid = Uuid::from_u128(0x900);

/// Returns the Stage 2 logical viewport (`2560x1440` @ `1.333`).
#[must_use]
pub fn stage2_viewport() -> Viewport {
    Viewport::new(STAGE2_WIDTH, STAGE2_HEIGHT, STAGE2_SCALE)
}

/// Performs a single headless layout/render pass on `app` so all cached layout
/// rectangles are populated for inspection or pointer interactions.
pub fn layout_stage2_scene(app: &mut UiApp) {
    let mut text = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(STAGE2_SCALE);
    let mut list = DrawList::new();
    app.render(&mut list, &mut text, &mut icons, stage2_viewport());
}

/// Renders a Stage 2 [`UiApp`] scene to PNG at `2560x1440` scale `1.333`.
pub fn render_stage2_scene_png(path: &Path, app: &mut UiApp) -> Result<Vec<u8>, String> {
    render_ui_scene_png(path, STAGE2_WIDTH, STAGE2_HEIGHT, STAGE2_SCALE, app)
}

/// Returns `true` when `a` and `b` have positive area and intersect beyond `eps_dp`.
#[must_use]
pub fn rects_overlap(a: Rect, b: Rect, eps_dp: f32) -> bool {
    if a.w <= eps_dp || a.h <= eps_dp || b.w <= eps_dp || b.h <= eps_dp {
        return false;
    }
    let ax1 = a.x + a.w;
    let ay1 = a.y + a.h;
    let bx1 = b.x + b.w;
    let by1 = b.y + b.h;
    a.x + eps_dp < bx1 && ax1 > b.x + eps_dp && a.y + eps_dp < by1 && ay1 > b.y + eps_dp
}

/// Returns `true` when `r` has positive area and lies inside the Stage 2 viewport
/// (allowing up to `tol_dp` rounding tolerance).
#[must_use]
pub fn rect_within_viewport(r: Rect, vp: Viewport, tol_dp: f32) -> bool {
    r.w > 0.0
        && r.h > 0.0
        && r.x >= -tol_dp
        && r.y >= -tol_dp
        && r.x + r.w <= vp.width_dp() + tol_dp
        && r.y + r.h <= vp.height_dp() + tol_dp
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn click_rect(app: &mut UiApp, rect: Rect) {
    let (x, y) = rect_center(rect);
    let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: x, y_dp: y });
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    });
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    });
}

fn fixed_call_started_at() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 23, 55, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

/// Generates a crisp 16:9 premultiplied RGBA synthetic screen-share frame
/// resembling an IDE / game window with clear edges for `contain` verification.
#[must_use]
pub fn synthetic_screen_frame_rgba(w: u32, h: u32, variant: u8) -> Arc<[u8]> {
    let pixel_count = (w as usize).saturating_mul(h as usize);
    let mut buf = vec![0u8; pixel_count.saturating_mul(4)];
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;

    for y in 0..h {
        let ny = y as f32 / hf;
        for x in 0..w {
            let nx = x as f32 / wf;
            let border = x < 3 || y < 3 || x + 3 >= w || y + 3 >= h;
            let (r, g, b) = if border {
                if variant == 0 {
                    (88u8, 166u8, 255u8)
                } else {
                    (63u8, 185u8, 80u8)
                }
            } else if ny < 0.08 {
                // Top window title bar with traffic-light accents.
                if nx > 0.02 && nx < 0.04 && ny > 0.025 && ny < 0.055 {
                    (248, 81, 73)
                } else if nx > 0.05 && nx < 0.07 && ny > 0.025 && ny < 0.055 {
                    (210, 153, 34)
                } else if nx > 0.08 && nx < 0.10 && ny > 0.025 && ny < 0.055 {
                    (63, 185, 80)
                } else {
                    (28, 33, 44)
                }
            } else if nx < 0.22 {
                // Left file tree / HUD sidebar.
                let stripe = ((y / 14) % 2 == 0) && nx > 0.03 && nx < 0.17;
                if stripe { (48, 56, 74) } else { (22, 27, 36) }
            } else if ny > 0.78 {
                // Bottom terminal / minimap strip.
                let bar = nx > 0.25 && nx < 0.62 && ((y / 10) % 2 == 0);
                if bar { (52, 130, 118) } else { (19, 24, 33) }
            } else {
                // Main colourful viewport area with syntax/scene bands.
                let band = ((x / 32) + (y / 24)) % 5;
                let base_r = (26.0 + nx * 54.0 + if variant == 1 { 24.0 } else { 0.0 }) as u8;
                let base_g = (34.0 + (1.0 - ny) * 68.0) as u8;
                let base_b = (58.0 + ny * 96.0) as u8;
                if nx > 0.27 && nx < 0.88 && (y % 22) < 9 {
                    match band {
                        0 => (121, 192, 255),
                        1 => (165, 214, 255),
                        2 => (255, 166, 87),
                        3 => (126, 231, 135),
                        _ => (210, 168, 255),
                    }
                } else {
                    (base_r, base_g, base_b)
                }
            };
            let idx = ((y as usize)
                .saturating_mul(w as usize)
                .saturating_add(x as usize))
            .saturating_mul(4);
            if let Some(px) = buf.get_mut(idx..idx + 4) {
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = 255;
            }
        }
    }
    Arc::from(buf)
}

/// Generates a synthetic premultiplied RGBA webcam frame for a call participant.
#[must_use]
pub fn synthetic_camera_frame_rgba(w: u32, h: u32) -> Arc<[u8]> {
    let pixel_count = (w as usize).saturating_mul(h as usize);
    let mut buf = vec![0u8; pixel_count.saturating_mul(4)];
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    for y in 0..h {
        let ny = y as f32 / hf;
        for x in 0..w {
            let nx = x as f32 / wf;
            let dx = nx - 0.5;
            let dy = ny - 0.42;
            let dist = (dx * dx + dy * dy).sqrt();
            let (r, g, b) = if dist < 0.22 {
                (218u8, 178u8, 146u8)
            } else if ny > 0.65 && dx.abs() < 0.34 {
                (64u8, 108u8, 164u8)
            } else {
                (
                    (36.0 + nx * 70.0) as u8,
                    (46.0 + (1.0 - ny) * 60.0) as u8,
                    (74.0 + ny * 88.0) as u8,
                )
            };
            let idx = ((y as usize)
                .saturating_mul(w as usize)
                .saturating_add(x as usize))
            .saturating_mul(4);
            if let Some(px) = buf.get_mut(idx..idx + 4) {
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = 255;
            }
        }
    }
    Arc::from(buf)
}

fn sample_screen_sources() -> Vec<ScreenSourceInfo> {
    vec![
        ScreenSourceInfo {
            id: "win:cs2:4201".to_string(),
            kind: ScreenSourceKind::Window,
            title: "Counter-Strike 2".to_string(),
            app_name: Some("cs2.exe".to_string()),
            pid: Some(4201),
            width: 1920,
            height: 1080,
            is_primary: false,
        },
        ScreenSourceInfo {
            id: "win:vscode:5180".to_string(),
            kind: ScreenSourceKind::Window,
            title: "Visual Studio Code — rudis".to_string(),
            app_name: Some("code".to_string()),
            pid: Some(5180),
            width: 2560,
            height: 1440,
            is_primary: false,
        },
        ScreenSourceInfo {
            id: "win:firefox:6022".to_string(),
            kind: ScreenSourceKind::Window,
            title: "Firefox — Документация LiveKit".to_string(),
            app_name: Some("firefox".to_string()),
            pid: Some(6022),
            width: 1920,
            height: 1080,
            is_primary: false,
        },
        ScreenSourceInfo {
            id: "win:obs:7110".to_string(),
            kind: ScreenSourceKind::Window,
            title: "OBS Studio 30.2 — Сцена 1".to_string(),
            app_name: Some("obs".to_string()),
            pid: Some(7110),
            width: 1920,
            height: 1080,
            is_primary: false,
        },
        ScreenSourceInfo {
            id: "mon:dp1".to_string(),
            kind: ScreenSourceKind::Monitor,
            title: "Основной монитор (DP-1)".to_string(),
            app_name: None,
            pid: None,
            width: 2560,
            height: 1440,
            is_primary: true,
        },
        ScreenSourceInfo {
            id: "mon:hdmi1".to_string(),
            kind: ScreenSourceKind::Monitor,
            title: "Второй монитор (HDMI-1)".to_string(),
            app_name: None,
            pid: None,
            width: 1920,
            height: 1080,
            is_primary: false,
        },
    ]
}

fn sample_audio_sources() -> Vec<AudioAppSourceInfo> {
    vec![
        AudioAppSourceInfo {
            id: "audio:cs2".to_string(),
            pid: Some(4201),
            stream_id: Some("pw-node-4201".to_string()),
            label: "Counter-Strike 2".to_string(),
        },
        AudioAppSourceInfo {
            id: "audio:firefox".to_string(),
            pid: Some(6022),
            stream_id: Some("pw-node-6022".to_string()),
            label: "Firefox".to_string(),
        },
        AudioAppSourceInfo {
            id: "audio:spotify".to_string(),
            pid: Some(8090),
            stream_id: Some("pw-node-8090".to_string()),
            label: "Spotify".to_string(),
        },
    ]
}

fn sample_local_screen_share(audio_warning: Option<String>) -> LocalScreenShareState {
    LocalScreenShareState {
        config: ScreenShareConfig {
            source_id: "win:cs2:4201".to_string(),
            source_kind: ScreenSourceKind::Window,
            resolution: ScreenResolution::P1080,
            fps: ScreenFrameRate::Fps60,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::Application {
                pid: Some(4201),
                stream_id: Some("pw-node-4201".to_string()),
                label: Some("Counter-Strike 2".to_string()),
            },
        },
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: audio_warning.is_none(),
        audio_warning,
        starting: false,
    }
}

fn base_stage2_call_app(
    call_panel_height_dp: Option<f32>,
    local_screen_share: Option<LocalScreenShareState>,
) -> UiApp {
    let t = fixed_call_started_at();
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();

    if let Some(group_chat) = snap.chats.iter_mut().find(|c| c.id == GROUP_ID) {
        group_chat.active_call_id = Some(CALL_ID);
    }

    let mut active_calls_by_chat = HashMap::new();
    active_calls_by_chat.insert(
        GROUP_ID,
        CallSummaryDto {
            id: CALL_ID,
            chat_id: GROUP_ID,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: OLEG_ID,
            started_at: t,
            participants: vec![
                CallParticipantDto {
                    user_id: OLEG_ID,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    joined_at: Some(t),
                },
                CallParticipantDto {
                    user_id: ALEX_ID,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(t),
                },
                CallParticipantDto {
                    user_id: ME_ID,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(t),
                },
            ],
        },
    );
    snap.active_calls_by_chat = active_calls_by_chat;

    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(16),
        jitter_ms: Some(3),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        screen_codec: Some("H264".to_string()),
        screen_hw_encoder: Some(true),
        screen_bitrate_kbps: Some(4200),
    };

    snap.settings.call_panel_height_dp = call_panel_height_dp;
    snap.settings.screen_volumes.insert(OLEG_ID, 0.85);
    snap.screen_sources = sample_screen_sources();
    snap.screen_audio_sources = sample_audio_sources();

    let has_local_screen = local_screen_share.is_some();
    snap.active_call = Some(ActiveCallState {
        call_id: CALL_ID,
        chat_id: GROUP_ID,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share,
        participants: vec![
            CallParticipantView {
                user_id: OLEG_ID,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: true,
                local_volume: 1.15,
                screen_sharing: true,
                screen_width: 1280,
                screen_height: 720,
                screen_fps: 60,
                screen_audio_active: true,
                screen_local_volume: 0.85,
                rtt_ms: Some(34),
                vad_threshold_db: Some(-40.0),
                mic_gain: Some(1.15),
            },
            CallParticipantView {
                user_id: ALEX_ID,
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
                rtt_ms: Some(42),
                vad_threshold_db: Some(-44.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: ME_ID,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: has_local_screen,
                screen_width: if has_local_screen { 1920 } else { 0 },
                screen_height: if has_local_screen { 1080 } else { 0 },
                screen_fps: if has_local_screen { 60 } else { 0 },
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(16),
                vad_threshold_db: Some(-38.0),
                mic_gain: Some(1.0),
            },
        ],
    });

    app.apply_snapshot(snap);
    upload_stage2_video_frames(&mut app, 1, has_local_screen);
    app
}

fn upload_stage2_video_frames(app: &mut UiApp, version: u64, include_local_screen: bool) {
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(OLEG_ID),
        version,
        width: 160,
        height: 90,
        premul_rgba: synthetic_camera_frame_rgba(160, 90),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::RemoteScreen(OLEG_ID),
        version,
        width: 640,
        height: 360,
        premul_rgba: synthetic_screen_frame_rgba(640, 360, 0),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    if include_local_screen {
        app.update_video_frame(UiVideoFrame {
            slot: VideoSlot::LocalScreen,
            version,
            width: 640,
            height: 360,
            premul_rgba: synthetic_screen_frame_rgba(640, 360, 1),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: false,
        });
    }
}

/// Scene 1a: Active call grid with a `720p 60 FPS` + `В ЭФИРЕ` `contain` screen-share
/// tile, sidebar `LIVE` badge, and default splitter height.
#[must_use]
pub fn scene_stage2_grid_splitter_default() -> UiApp {
    base_stage2_call_app(None, None)
}

/// Scene 1b: Same call grid with the horizontal call-panel splitter dragged down to
/// an expanded height (`560 dp`).
#[must_use]
pub fn scene_stage2_grid_splitter_dragged() -> UiApp {
    base_stage2_call_app(Some(560.0), None)
}

/// Scene 2: Focus mode on Олег's screen share with thumbnail strip, codec/HW/bitrate
/// HUD, amber audio-warning banner, and open screen-audio volume popover.
#[must_use]
pub fn scene_stage2_focus_banner_volume() -> UiApp {
    let warning =
        "Звук приложения недоступен — трансляция идёт без звука. Включите системный звук."
            .to_string();
    let mut app = base_stage2_call_app(Some(560.0), Some(sample_local_screen_share(Some(warning))));
    app.call_panel_mut()
        .set_view_mode(CallViewMode::Focus(CallTile::ScreenShare {
            user_id: OLEG_ID,
            is_local: false,
        }));
    layout_stage2_scene(&mut app);

    let anchor = app
        .call_panel()
        .call_layout()
        .target_volume_btn_rects
        .iter()
        .find_map(|(target, rect)| (*target == VolumeTarget::Screen(OLEG_ID)).then_some(*rect))
        .unwrap_or_else(|| {
            let panel = app.call_panel().call_layout().panel_rect;
            Rect::new(panel.x + panel.w - 110.0, panel.y + 84.0, 28.0, 24.0)
        });
    app.call_panel_mut().open_volume_popover_for(
        VolumeTarget::Screen(OLEG_ID),
        "Олег (экран)".to_string(),
        anchor,
    );
    upload_stage2_video_frames(&mut app, 2, true);
    app
}

/// Scene 3: Fullscreen focus mode covering the entire viewport without sidebar or chat.
#[must_use]
pub fn scene_stage2_fullscreen() -> UiApp {
    let mut app = base_stage2_call_app(None, None);
    app.call_panel_mut()
        .set_view_mode(CallViewMode::Focus(CallTile::ScreenShare {
            user_id: OLEG_ID,
            is_local: false,
        }));
    layout_stage2_scene(&mut app);
    if let Some(fs_btn) = app.call_panel().call_layout().focus_fullscreen_btn_rect {
        click_rect(&mut app, fs_btn);
    }
    upload_stage2_video_frames(&mut app, 2, false);
    app
}

/// Scene 4a: Vesktop-style screen-share picker modal in `Start` mode with realistic
/// windows/monitors, quality/FPS/content presets, and audio-source selection.
#[must_use]
pub fn scene_stage2_picker_start() -> UiApp {
    let mut app = base_stage2_call_app(None, None);
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut()
        .set_system_audio_excludes_self(true);
    app.screen_share_picker_mut().open_start(&snap);
    layout_stage2_scene(&mut app);

    // Select the first window ("Counter-Strike 2") and switch to 1080p / 60 FPS.
    let first_row_rect = app
        .screen_share_picker()
        .layout()
        .source_rows
        .first()
        .map(|(_, rect)| *rect);
    if let Some(row_rect) = first_row_rect {
        click_rect(&mut app, row_rect);
    }
    layout_stage2_scene(&mut app);
    let res_1080 = app.screen_share_picker().layout().res_1080_rect;
    if res_1080.w > 0.0 {
        click_rect(&mut app, res_1080);
    }
    let fps_60 = app.screen_share_picker().layout().fps_60_rect;
    if fps_60.w > 0.0 {
        click_rect(&mut app, fps_60);
    }
    let audio_dd = app.screen_share_picker().layout().audio_dropdown_rect;
    if audio_dd.w > 0.0 {
        click_rect(&mut app, audio_dd);
    }
    upload_stage2_video_frames(&mut app, 2, false);
    app
}

/// Scene 4b: Vesktop-style screen-share picker modal in live `Update` mode.
#[must_use]
pub fn scene_stage2_picker_update() -> UiApp {
    let mut app = base_stage2_call_app(None, Some(sample_local_screen_share(None)));
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut()
        .set_system_audio_excludes_self(false);
    app.screen_share_picker_mut().open_update(&snap);
    app
}

fn base_stage2_hotkeys_app(backend_status: GlobalHotkeyBackendStatus) -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.global_hotkey_status = backend_status;
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::Mouse4,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                alt: false,
                shift: true,
                super_key: false,
            },
        }),
        toggle_deafen: Some(HotkeyBinding {
            key: HotkeyKey::KeyD,
            modifiers: ModifierSet {
                ctrl: true,
                alt: false,
                shift: true,
                super_key: false,
            },
        }),
    });
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    app
}

/// Scene 5a: Settings -> "Горячие клавиши" tab with modifier chords + `Mouse4`
/// and active global hotkey backend status card.
#[must_use]
pub fn scene_stage2_settings_hotkeys() -> UiApp {
    base_stage2_hotkeys_app(GlobalHotkeyBackendStatus::Active {
        backend: "X11 / XRecord".to_string(),
        bound_actions: vec![
            GlobalHotkeyAction::PushToTalk,
            GlobalHotkeyAction::ToggleMute,
            GlobalHotkeyAction::ToggleDeafen,
        ],
    })
}

/// Scene 5b: Settings -> "Горячие клавиши" tab with Wayland portal status card and
/// active hotkey capture mode on `ToggleMute`.
#[must_use]
pub fn scene_stage2_settings_hotkeys_capture() -> UiApp {
    let mut app = base_stage2_hotkeys_app(GlobalHotkeyBackendStatus::WaylandPortal {
        bound_actions: vec![GlobalHotkeyAction::PushToTalk],
        needs_configuration: true,
    });
    layout_stage2_scene(&mut app);
    let bind_rect = app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleMute)
        .map(|row| row.bind_rect);
    if let Some(rect) = bind_rect {
        click_rect(&mut app, rect);
    }
    app
}
