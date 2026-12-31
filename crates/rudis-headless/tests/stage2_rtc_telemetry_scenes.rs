//! Headless interaction, geometry, and QHD (`2560x1440 @ 1.333`) PNG rendering tests
//! for Stage 2 Track 2 (RTC telemetry, audio gain controls, participant context menu,
//! Left/Declined filtering, and client/admin Metrics tab).

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};

use rudis_core::ui_contract::CoreCommand;
use rudis_draw::{DrawList, Rect, TextureIds};
use rudis_headless::layout_audit::audit_draw_list;
use rudis_headless::{
    render_ui_scene_png, scene_call_context_menu_admin, scene_call_context_menu_dm_user,
    scene_call_left_filtered_self_mic, scene_settings_audio_controls,
    scene_settings_metrics_admin_combined, scene_settings_metrics_admin_scrolled,
    scene_settings_metrics_client_live,
};
use rudis_proto::CallKind;
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ElementState, KeyCode, Modifiers, MouseButtonKind, SettingsTab, UiAction, UiApp, UiInputEvent,
    Viewport, format_route_breakdown_line, format_route_ping_line, route_ping_ms,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;
const OUT_DIR: &str = "/tmp/rudis-stage2-s2-ui";

fn out_dir() -> PathBuf {
    let dir = PathBuf::from(OUT_DIR);
    std::fs::create_dir_all(&dir).expect("create /tmp/rudis-stage2-s2-ui");
    dir
}

fn click_at(app: &mut UiApp, x: f32, y: f32) -> Vec<UiAction> {
    let mut actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    });
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    }));
    actions
}

fn render_and_audit(screen: &str, app: &mut UiApp) {
    let vp = Viewport::new(WIDTH, HEIGHT, SCALE);
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);

    let mut violations = Vec::new();
    audit_draw_list(screen, vp, &list, &mut violations);
    assert!(
        violations.is_empty(),
        "{screen} layout audit failed:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn assert_rect_inside(inner: Rect, outer: Rect, label: &str) {
    assert!(
        inner.x >= outer.x - 1.5
            && inner.y >= outer.y - 1.5
            && inner.right() <= outer.right() + 1.5
            && inner.bottom() <= outer.bottom() + 1.5,
        "{label}: inner {inner:?} exceeds outer {outer:?}"
    );
}

fn assert_no_overlap(a: Rect, b: Rect, label: &str) {
    let ox = a.right().min(b.right()) - a.x.max(b.x);
    let oy = a.bottom().min(b.bottom()) - a.y.max(b.y);
    assert!(
        !(ox > 0.5 && oy > 0.5),
        "{label}: rects overlap by {ox:.1}x{oy:.1} dp ({a:?} vs {b:?})"
    );
}

fn render_and_verify_png(filename: &str, app: &mut UiApp) -> Vec<u8> {
    let path = out_dir().join(filename);
    let rgba = render_ui_scene_png(&path, WIDTH, HEIGHT, SCALE, app)
        .unwrap_or_else(|err| panic!("render {filename}: {err}"));
    verify_png(&path, &rgba);
    rgba
}

fn verify_png(path: &Path, rgba: &[u8]) {
    assert_eq!(rgba.len(), (WIDTH * HEIGHT * 4) as usize);
    let meta = std::fs::metadata(path).expect("PNG file metadata");
    assert!(
        meta.len() > 10_000,
        "{} unexpectedly small: {} bytes",
        path.display(),
        meta.len()
    );
    let file = std::fs::File::open(path).expect("open rendered PNG");
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let reader = decoder.read_info().expect("decode PNG header");
    let info = reader.info();
    assert_eq!(info.width, WIDTH, "{} width", path.display());
    assert_eq!(info.height, HEIGHT, "{} height", path.display());
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
}

#[test]
fn stage2_01_settings_audio_controls() {
    let mut app = scene_settings_audio_controls();
    assert!((app.snapshot().settings.mic_gain - 1.35).abs() < 1e-4);
    assert!((app.snapshot().settings.master_output_volume - 0.85).abs() < 1e-4);
    assert!(app.snapshot().mic_test_active);
    assert!(app.snapshot().local_mic_level > 0.5);

    render_and_audit("01-settings-audio-controls", &mut app);

    let layout = app.settings_modal().layout().clone();
    let vp = layout.audio_viewport_rect.expect("audio_viewport_rect");
    let mic_slider = layout.mic_gain_slider_rect.expect("mic_gain_slider_rect");
    let out_slider = layout
        .master_output_slider_rect
        .expect("master_output_slider_rect");
    let vad_slider = layout.vad_slider_rect.expect("vad_slider_rect");
    let mic_test = layout.mic_test_rect.expect("mic_test_rect");

    assert_rect_inside(mic_slider, vp, "mic_gain_slider in audio viewport");
    assert_rect_inside(out_slider, vp, "master_output_slider in audio viewport");
    assert_rect_inside(vad_slider, vp, "vad_slider in audio viewport");
    assert_rect_inside(mic_test, vp, "mic_test_rect in audio viewport");
    assert_no_overlap(mic_slider, out_slider, "mic_gain vs master_output sliders");

    let _ = render_and_verify_png("01-settings-audio-controls.png", &mut app);

    // Drag mic gain slider -> emits SetMicGain.
    let mic_actions = click_at(
        &mut app,
        mic_slider.x + mic_slider.w * 0.75,
        mic_slider.y + mic_slider.h * 0.5,
    );
    let mic_gain = mic_actions
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMicGain(g)) => Some(*g),
            _ => None,
        })
        .expect("clicking mic gain slider must emit SetMicGain");
    assert!(
        (mic_gain - 1.5).abs() <= 0.03,
        "expected ~1.5 mic gain, got {mic_gain}"
    );

    // Drag master output slider -> emits SetMasterOutputVolume.
    let out_actions = click_at(
        &mut app,
        out_slider.x + out_slider.w * 0.25,
        out_slider.y + out_slider.h * 0.5,
    );
    let out_vol = out_actions
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMasterOutputVolume(v)) => Some(*v),
            _ => None,
        })
        .expect("clicking master output slider must emit SetMasterOutputVolume");
    assert!(
        (out_vol - 0.5).abs() <= 0.03,
        "expected ~0.5 master output volume, got {out_vol}"
    );
}

#[test]
fn stage2_settings_audio_ai_noise_suppression_toggle_and_png() {
    let mut app = scene_settings_audio_controls();
    assert!(app.snapshot().settings.ai_noise_suppression);

    render_and_audit("settings-audio-ai-ns-on", &mut app);

    let layout = app.settings_modal().layout().clone();
    let vp = layout.audio_viewport_rect.expect("audio_viewport_rect");
    let vad_slider = layout.vad_slider_rect.expect("vad_slider_rect");
    let sw = layout
        .toggle_ai_noise_suppression_rect
        .expect("toggle_ai_noise_suppression_rect");
    let row = layout
        .toggle_ai_noise_suppression_row_rect
        .expect("toggle_ai_noise_suppression_row_rect");
    let mic_test = layout.mic_test_rect.expect("mic_test_rect");

    assert_rect_inside(sw, vp, "ai_noise_suppression toggle in audio viewport");
    assert_rect_inside(row, vp, "ai_noise_suppression row in audio viewport");
    assert_no_overlap(vad_slider, row, "vad_slider vs ai_noise_suppression row");
    assert_no_overlap(row, mic_test, "ai_noise_suppression row vs mic_test");

    let stage2_1_dir = PathBuf::from("/tmp/rudis-stage2-1-ui");
    std::fs::create_dir_all(&stage2_1_dir).expect("create /tmp/rudis-stage2-1-ui");
    let on_png = stage2_1_dir.join("settings-audio.png");
    let on_rgba = render_ui_scene_png(&on_png, WIDTH, HEIGHT, SCALE, &mut app)
        .expect("render settings-audio.png");
    verify_png(&on_png, &on_rgba);

    // Click toggle -> emits UpdateClientSettings(ai_noise_suppression = false).
    let off_acts = click_at(&mut app, sw.x + sw.w * 0.5, sw.y + sw.h * 0.5);
    let updated_off = off_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
            _ => None,
        })
        .expect("clicking ai_noise_suppression toggle must emit UpdateClientSettings");
    assert!(!updated_off.ai_noise_suppression);

    // Apply off state, audit, and render settings-audio-off.png.
    let mut snap = app.snapshot().clone();
    snap.settings = *updated_off;
    app.apply_snapshot(snap);
    render_and_audit("settings-audio-ai-ns-off", &mut app);
    let off_png = stage2_1_dir.join("settings-audio-off.png");
    let off_rgba = render_ui_scene_png(&off_png, WIDTH, HEIGHT, SCALE, &mut app)
        .expect("render settings-audio-off.png");
    verify_png(&off_png, &off_rgba);

    // Click toggle again -> emits UpdateClientSettings(ai_noise_suppression = true).
    let on_acts = click_at(&mut app, sw.x + sw.w * 0.5, sw.y + sw.h * 0.5);
    let updated_on = on_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
            _ => None,
        })
        .expect("re-enabling ai_noise_suppression must emit UpdateClientSettings");
    assert!(updated_on.ai_noise_suppression);
}

#[test]
fn stage2_02_call_left_filtered_self_mic() {
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let maks_id = Uuid::from_u128(0x04);

    let mut app = scene_call_left_filtered_self_mic();
    render_and_audit("02-call-left-filtered-self-mic", &mut app);

    let layout = app.call_panel().call_layout().clone();
    assert_eq!(
        layout.tile_rects.len(),
        2,
        "Left and Declined participants must be filtered out of tile_rects"
    );
    assert_eq!(layout.volume_btn_rects.len(), 2);
    let rendered_ids: Vec<Uuid> = layout.tile_rects.iter().map(|(uid, _)| *uid).collect();
    assert!(rendered_ids.contains(&me_id));
    assert!(rendered_ids.contains(&oleg_id));
    assert!(!rendered_ids.contains(&alex_id));
    assert!(!rendered_ids.contains(&maks_id));

    assert_no_overlap(
        layout.tile_rects[0].1,
        layout.tile_rects[1].1,
        "participant tiles",
    );

    let pop_rect = layout.popover_rect.expect("self volume popover_rect");
    let pop_slider = layout
        .popover_slider_rect
        .expect("self volume popover_slider_rect");
    assert_rect_inside(pop_slider, pop_rect, "popover slider inside popover");

    let _ = render_and_verify_png("02-call-left-filtered-self-mic.png", &mut app);

    // Drag self volume popover -> emits SetMicGain (never SetPeerVolume).
    let press_x = pop_slider.x + pop_slider.w * 0.6;
    let drag_x = pop_slider.x + pop_slider.w * 0.8;
    let slider_y = pop_slider.y + pop_slider.h * 0.5;
    let mut actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: press_x,
        y_dp: slider_y,
        modifiers: Modifiers::default(),
    });
    actions.extend(app.handle_event(UiInputEvent::MouseMove {
        x_dp: drag_x,
        y_dp: slider_y,
    }));
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: drag_x,
        y_dp: slider_y,
        modifiers: Modifiers::default(),
    }));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::SetPeerVolume { .. }))),
        "self volume popover must never emit SetPeerVolume"
    );
    let last_gain = actions
        .iter()
        .rev()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMicGain(g)) => Some(*g),
            _ => None,
        })
        .expect("dragging self volume popover must emit SetMicGain");
    assert!(
        (last_gain - 1.6).abs() <= 0.03,
        "expected ~1.6 mic gain at 80% track, got {last_gain}"
    );

    // Dismiss popover via Esc.
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        physical_key: None,
        modifiers: Modifiers::default(),
    });
    assert!(app.call_panel().volume_popover.is_none());
}

#[test]
fn stage2_03_call_context_menu_admin() {
    let call_id = Uuid::from_u128(0x911);
    let oleg_id = Uuid::from_u128(0x02);

    assert_eq!(route_ping_ms(Some(24), Some(44)), Some(68));
    assert_eq!(
        format_route_ping_line(Some(24), Some(44)).0,
        "Пинг маршрута: 68 мс"
    );
    assert_eq!(
        format_route_breakdown_line(Some(24), Some(44)),
        "Вы → сервер: 24 мс  ·  Участник → сервер: 44 мс"
    );

    let mut app = scene_call_context_menu_admin();
    assert!(app.snapshot().me.as_ref().is_some_and(|u| u.is_admin));
    render_and_audit("03-call-context-menu-admin", &mut app);

    let menu = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("admin context_menu_layout");
    let vol_slider = menu.volume_slider_rect.expect("volume_slider_rect");
    let vad_slider = menu.admin_vad_slider_rect.expect("admin_vad_slider_rect");
    let gain_slider = menu
        .admin_mic_gain_slider_rect
        .expect("admin_mic_gain_slider_rect");

    assert_rect_inside(vol_slider, menu.menu_rect, "volume slider in admin menu");
    assert_rect_inside(vad_slider, menu.menu_rect, "admin VAD slider in admin menu");
    assert_rect_inside(
        gain_slider,
        menu.menu_rect,
        "admin gain slider in admin menu",
    );
    assert_no_overlap(vol_slider, vad_slider, "volume vs admin VAD slider");
    assert_no_overlap(vad_slider, gain_slider, "admin VAD vs admin gain slider");

    let _ = render_and_verify_png("03-call-context-menu-admin.png", &mut app);

    // Click admin VAD slider -> emits AdminSetRemoteMic with vad_threshold_db.
    let vad_actions = click_at(
        &mut app,
        vad_slider.x + vad_slider.w * 0.5,
        vad_slider.y + vad_slider.h * 0.5,
    );
    assert!(
        vad_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::AdminSetRemoteMic {
                call_id: cid,
                target_user_id,
                vad_threshold_db: Some(db),
                mic_gain: None,
            }) if *cid == call_id && *target_user_id == oleg_id && (-36.5..=-33.5).contains(db)
        )),
        "clicking admin VAD slider must emit AdminSetRemoteMic(vad_threshold_db), got {vad_actions:?}"
    );

    // Click admin mic gain slider -> emits AdminSetRemoteMic with mic_gain.
    let gain_actions = click_at(
        &mut app,
        gain_slider.x + gain_slider.w * 0.75,
        gain_slider.y + gain_slider.h * 0.5,
    );
    assert!(
        gain_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::AdminSetRemoteMic {
                call_id: cid,
                target_user_id,
                vad_threshold_db: None,
                mic_gain: Some(g),
            }) if *cid == call_id && *target_user_id == oleg_id && (*g - 1.5).abs() <= 0.03
        )),
        "clicking admin mic gain slider must emit AdminSetRemoteMic(mic_gain), got {gain_actions:?}"
    );
}

#[test]
fn stage2_04_call_context_menu_dm_user() {
    let oleg_id = Uuid::from_u128(0x02);

    assert_eq!(route_ping_ms(Some(19), Some(31)), Some(50));
    assert_eq!(
        format_route_ping_line(Some(19), Some(31)).0,
        "Пинг маршрута: 50 мс"
    );

    let mut app = scene_call_context_menu_dm_user();
    assert!(app.snapshot().me.as_ref().is_some_and(|u| !u.is_admin));
    assert_eq!(
        app.snapshot().active_call.as_ref().map(|c| c.kind),
        Some(CallKind::Dm)
    );
    render_and_audit("04-call-context-menu-dm-user", &mut app);

    let layout = app.call_panel().call_layout().clone();
    assert_eq!(layout.tile_rects.len(), 2);
    let menu = layout
        .context_menu_layout
        .expect("non-admin DM context_menu_layout");
    let vol_slider = menu.volume_slider_rect.expect("local volume slider");
    assert!(
        menu.admin_vad_slider_rect.is_none(),
        "non-admin user must NOT see admin VAD slider"
    );
    assert!(
        menu.admin_mic_gain_slider_rect.is_none(),
        "non-admin user must NOT see admin mic gain slider"
    );
    assert_rect_inside(vol_slider, menu.menu_rect, "volume slider in DM user menu");

    let _ = render_and_verify_png("04-call-context-menu-dm-user.png", &mut app);

    // Local volume slider still works and emits SetPeerVolume (never AdminSetRemoteMic).
    let actions = click_at(
        &mut app,
        vol_slider.x + vol_slider.w * 0.75,
        vol_slider.y + vol_slider.h * 0.5,
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::SetPeerVolume { user_id, gain })
                if *user_id == oleg_id && (*gain - 1.5).abs() <= 0.03
        )),
        "expected SetPeerVolume for peer, got {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminSetRemoteMic { .. }))),
        "non-admin context menu must never emit AdminSetRemoteMic"
    );
}

#[test]
fn stage2_05_settings_metrics_client_live() {
    let mut app = scene_settings_metrics_client_live();
    let snap = app.snapshot().clone();
    assert!(snap.me.as_ref().is_some_and(|u| !u.is_admin));
    assert_eq!(
        snap.client_log_path.as_deref(),
        Some("/home/user/.local/state/rudis/logs/rudis-desktop.log")
    );

    // Re-opening Metrics tab for a non-admin must succeed without AdminLoadTelemetry RPC.
    let open_actions = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Metrics);
    assert!(
        !open_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminLoadTelemetry { .. }))),
        "non-admin opening Metrics must not emit AdminLoadTelemetry"
    );

    render_and_audit("05-settings-metrics-client-live", &mut app);

    let layout = app.settings_modal().layout().clone();
    assert!(layout.metrics_viewport_rect.is_some());
    assert!(
        layout
            .nav_tabs
            .iter()
            .any(|(tab, _)| *tab == SettingsTab::Metrics),
        "Metrics nav tab must be visible to regular users"
    );
    assert!(
        !layout
            .nav_tabs
            .iter()
            .any(|(tab, _)| *tab == SettingsTab::Admin),
        "Admin nav tab must stay hidden for regular users"
    );
    assert!(layout.metrics_period_1h_rect.is_none());
    assert!(layout.metrics_period_24h_rect.is_none());
    assert!(layout.metrics_period_7d_rect.is_none());
    assert!(layout.metrics_refresh_rect.is_none());

    let _ = render_and_verify_png("05-settings-metrics-client-live.png", &mut app);
}

#[test]
fn stage2_06_07_settings_metrics_admin_combined_and_scrolled() {
    let mut app_top = scene_settings_metrics_admin_combined();
    let snap = app_top.snapshot().clone();
    assert!(snap.me.as_ref().is_some_and(|u| u.is_admin));
    assert!(snap.admin_telemetry.is_some());

    let open_actions = app_top
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    assert!(
        open_actions.contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 24,
        })),
        "admin opening Metrics must emit AdminLoadTelemetry(24), got {open_actions:?}"
    );

    render_and_audit("06-settings-metrics-admin-combined", &mut app_top);

    let top_layout = app_top.settings_modal().layout().clone();
    let vp = top_layout
        .metrics_viewport_rect
        .expect("metrics_viewport_rect");
    let p1h = top_layout
        .metrics_period_1h_rect
        .expect("metrics_period_1h_rect");
    let p24h = top_layout
        .metrics_period_24h_rect
        .expect("metrics_period_24h_rect");
    let p7d = top_layout
        .metrics_period_7d_rect
        .expect("metrics_period_7d_rect");
    let refresh = top_layout
        .metrics_refresh_rect
        .expect("metrics_refresh_rect");
    assert_no_overlap(p1h, p24h, "1h vs 24h period buttons");
    assert_no_overlap(p24h, p7d, "24h vs 7d period buttons");
    assert_no_overlap(p7d, refresh, "7d vs refresh buttons");

    let rgba_top = render_and_verify_png("06-settings-metrics-admin-combined.png", &mut app_top);

    // Scrolled view exposes the server telemetry toolbar, cards, and recent errors list.
    let mut app_scrolled = scene_settings_metrics_admin_scrolled();
    render_and_audit("07-settings-metrics-admin-scrolled", &mut app_scrolled);

    let scrolled_layout = app_scrolled.settings_modal().layout().clone();
    let scrolled_24h = scrolled_layout
        .metrics_period_24h_rect
        .expect("scrolled metrics_period_24h_rect");
    assert!(
        scrolled_24h.y < p24h.y - 100.0,
        "scrolling admin Metrics down must shift server toolbar upward (before={}, after={})",
        p24h.y,
        scrolled_24h.y
    );
    assert_rect_inside(scrolled_24h, vp, "scrolled 24h button inside viewport");

    let rgba_scrolled =
        render_and_verify_png("07-settings-metrics-admin-scrolled.png", &mut app_scrolled);
    assert_ne!(
        rgba_top, rgba_scrolled,
        "scrolled admin Metrics PNG must differ from top-of-page admin Metrics PNG"
    );
}
