//! Headless QHD (`2560x1440 @ 1.333`) rendering, layout audit, pixel invariant,
//! and interaction tests for Stage 2.1 UI scenes:
//! - All 5 auto-update modal states (`UPDATE_SCENES`)
//! - Auth Login / Register / Error screens and interactive tab switching
//! - Settings -> Admin panel
//! - Incoming DM call overlay (Accept audio/video, Decline) and Group call banner (Join)
//! - Member Kick & Group Leave confirmation modals (Cancel, Escape, Confirm)

#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rudis_core::ui_contract::CoreCommand;
use rudis_draw::{DrawList, Rect, TextureIds, palette};
use rudis_headless::layout_audit::audit_draw_list;
use rudis_headless::{
    HeadlessRenderer, UPDATE_SCENES, render_ui_scene_png, scene_auth_error, scene_auth_login,
    scene_auth_register, scene_call_group_banner, scene_call_incoming_dm, scene_chat_filled,
    scene_settings_admin,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    AuthTab, ElementState, KeyCode, MemberRowAction, Modifiers, MouseButtonKind, SettingsTab,
    UiAction, UiApp, UiInputEvent, UpdateModalButtonKind, Viewport,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;
const MIN_PNG_BYTES: u64 = 15_000;

fn out_dir() -> PathBuf {
    let dir = std::env::var_os("RUDIS_DUMP_STAGE2_1_PNG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("rudis-stage2-1-tests-png"));
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|err| panic!("create output dir {}: {err}", dir.display()));
    dir
}

fn viewport() -> Viewport {
    Viewport::new(WIDTH, HEIGHT, SCALE)
}

fn viewport_rect() -> Rect {
    let vp = viewport();
    Rect::new(0.0, 0.0, vp.width_dp(), vp.height_dp())
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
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
    let vp = viewport();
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

fn render_ui_rgba(app: &mut UiApp) -> Vec<u8> {
    let vp = viewport();
    let mut renderer = HeadlessRenderer::new(WIDTH, HEIGHT).expect("create HeadlessRenderer");
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);
    renderer.render(&list).expect("render offscreen RGBA")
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
        meta.len() > MIN_PNG_BYTES,
        "{} unexpectedly small: {} bytes (expected > {MIN_PNG_BYTES})",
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

fn assert_rect_inside(inner: Rect, outer: Rect, label: &str) {
    assert!(
        inner.w > 0.0 && inner.h > 0.0,
        "{label}: expected non-empty rect, got {inner:?}"
    );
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

fn pixel_at(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * WIDTH + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

fn color_l1_dist(a: [u8; 4], b: [u8; 4]) -> u32 {
    u32::from(a[0].abs_diff(b[0])) + u32::from(a[1].abs_diff(b[1])) + u32::from(a[2].abs_diff(b[2]))
}

fn dp_rect_to_px_bounds(rect: Rect) -> (u32, u32, u32, u32) {
    let x0 = (rect.x * SCALE).floor().clamp(0.0, WIDTH as f32) as u32;
    let y0 = (rect.y * SCALE).floor().clamp(0.0, HEIGHT as f32) as u32;
    let x1 = (rect.right() * SCALE).ceil().clamp(0.0, WIDTH as f32) as u32;
    let y1 = (rect.bottom() * SCALE).ceil().clamp(0.0, HEIGHT as f32) as u32;
    (x0, y0, x1, y1)
}

fn assert_region_non_uniform_and_distinct_from_bg(rgba: &[u8], rect: Rect, label: &str) {
    let (x0, y0, x1, y1) = dp_rect_to_px_bounds(rect);
    assert!(
        x1 > x0 && y1 > y0,
        "{label}: empty pixel bounds for {rect:?}"
    );
    let bg = palette::BG.to_rgba8();
    let mut distinct = HashSet::new();
    let mut non_bg_count = 0usize;

    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let px = pixel_at(rgba, x, y);
            if distinct.len() < 16 {
                distinct.insert([px[0], px[1], px[2]]);
            }
            if color_l1_dist(px, bg) > 15 {
                non_bg_count += 1;
            }
            x += 2;
        }
        y += 2;
    }

    assert!(
        distinct.len() >= 3,
        "{label}: expected non-uniform rendered content, found only {} distinct colors",
        distinct.len()
    );
    assert!(
        non_bg_count > 50,
        "{label}: expected pixels distinguishable from BG, found only {non_bg_count}"
    );
}

fn count_differing_pixels(a: &[u8], b: &[u8], rect: Rect) -> usize {
    let (x0, y0, x1, y1) = dp_rect_to_px_bounds(rect);
    let mut diff = 0usize;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            if color_l1_dist(pixel_at(a, x, y), pixel_at(b, x, y)) > 12 {
                diff += 1;
            }
            x += 2;
        }
        y += 2;
    }
    diff
}

fn count_reddish_pixels(rgba: &[u8], rect: Rect) -> usize {
    let (x0, y0, x1, y1) = dp_rect_to_px_bounds(rect);
    let mut count = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let px = pixel_at(rgba, x, y);
            if px[0] > px[1].saturating_add(20) && px[0] > px[2].saturating_add(15) {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn update_scenes_all_five_render_qhd_and_pass_audit() {
    assert_eq!(UPDATE_SCENES.len(), 5, "expected 5 auto-update scenes");
    let vp_rect = viewport_rect();

    let mut base_chat_app = scene_chat_filled();
    let base_chat_rgba = render_ui_rgba(&mut base_chat_app);
    let mut base_login_app = scene_auth_login();
    let base_login_rgba = render_ui_rgba(&mut base_login_app);

    for &(name, build_scene) in UPDATE_SCENES {
        let mut app = build_scene();
        render_and_audit(name, &mut app);

        let layout = app.update_modal().layout().clone();
        assert_rect_inside(layout.card_rect, vp_rect, &format!("{name} card"));
        assert!(
            layout.card_rect.w >= 300.0 && layout.card_rect.h >= 140.0,
            "{name}: unexpectedly small update modal card {:?}",
            layout.card_rect
        );
        assert!(
            !layout.buttons.is_empty(),
            "{name}: update modal must render at least one action button"
        );
        for (idx, btn) in layout.buttons.iter().enumerate() {
            assert_rect_inside(btn.rect, layout.card_rect, &format!("{name} btn[{idx}]"));
            for other in &layout.buttons[idx + 1..] {
                assert_no_overlap(btn.rect, other.rect, &format!("{name} buttons"));
            }
        }

        let filename = format!("{name}.png");
        let rgba = render_and_verify_png(&filename, &mut app);
        assert_region_non_uniform_and_distinct_from_bg(&rgba, layout.card_rect, name);

        let base_rgba = match name {
            "update-mandatory" | "update-error" => &base_login_rgba,
            _ => &base_chat_rgba,
        };
        let diff_px = count_differing_pixels(&rgba, base_rgba, layout.card_rect);
        assert!(
            diff_px > 500,
            "{name}: modal area must visually differ from underlying screen (diff={diff_px})"
        );

        match name {
            "update-optional" => {
                let notes = layout
                    .notes_viewport_rect
                    .expect("update-optional notes_viewport_rect");
                assert_rect_inside(notes, layout.card_rect, "update-optional notes");
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Update).is_some(),
                    "update-optional must show Update button"
                );
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Later).is_some(),
                    "update-optional must show Later button"
                );
            }
            "update-mandatory" => {
                let notes = layout
                    .notes_viewport_rect
                    .expect("update-mandatory notes_viewport_rect");
                assert_rect_inside(notes, layout.card_rect, "update-mandatory notes");
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Update).is_some(),
                    "update-mandatory must show Update button"
                );
                assert!(
                    layout
                        .button_rect(UpdateModalButtonKind::SwitchServer)
                        .is_some(),
                    "update-mandatory must show SwitchServer button"
                );
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Later).is_none(),
                    "update-mandatory must not show Later button"
                );
            }
            "update-downloading" => {
                let bar = layout
                    .progress_bar_rect
                    .expect("update-downloading progress_bar_rect");
                assert_rect_inside(bar, layout.card_rect, "update-downloading progress bar");
                assert!(
                    layout
                        .button_rect(UpdateModalButtonKind::CancelDownload)
                        .is_some(),
                    "update-downloading must show CancelDownload button"
                );

                // 45% progress bar: filled left side uses palette::ACCENT, right side uses CODE_BG.
                let y_mid = ((bar.y + bar.h * 0.5) * SCALE).round() as u32;
                let x_filled = ((bar.x + bar.w * 0.20) * SCALE).round() as u32;
                let x_empty = ((bar.x + bar.w * 0.75) * SCALE).round() as u32;
                let filled_px = pixel_at(&rgba, x_filled, y_mid);
                let empty_px = pixel_at(&rgba, x_empty, y_mid);
                assert!(
                    color_l1_dist(filled_px, palette::ACCENT.to_rgba8()) <= 16,
                    "progress bar filled portion expected ACCENT {:?}, got {filled_px:?}",
                    palette::ACCENT.to_rgba8()
                );
                assert!(
                    color_l1_dist(empty_px, palette::CODE_BG.to_rgba8()) <= 16,
                    "progress bar unfilled portion expected CODE_BG {:?}, got {empty_px:?}",
                    palette::CODE_BG.to_rgba8()
                );
                assert!(
                    color_l1_dist(filled_px, empty_px) > 100,
                    "progress bar filled vs unfilled portions must clearly contrast"
                );
            }
            "update-error" => {
                let err_rect = layout
                    .error_banner_rect
                    .expect("update-error error_banner_rect");
                assert_rect_inside(err_rect, layout.card_rect, "update-error banner");
                let red_pixels = count_reddish_pixels(&rgba, err_rect);
                assert!(
                    red_pixels > 50,
                    "update-error banner must contain red error accent pixels, got {red_pixels}"
                );
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Retry).is_some(),
                    "update-error must show Retry button"
                );
                assert!(
                    layout.button_rect(UpdateModalButtonKind::Quit).is_some(),
                    "update-error must show Quit button"
                );
            }
            "update-manual-action" => {
                let path_rect = layout
                    .path_box_rect
                    .expect("update-manual-action path_box_rect");
                assert_rect_inside(path_rect, layout.card_rect, "update-manual-action path box");
                assert!(
                    layout
                        .button_rect(UpdateModalButtonKind::RevealPath)
                        .is_some(),
                    "update-manual-action must show RevealPath button"
                );
            }
            other => panic!("unexpected scene in UPDATE_SCENES: {other}"),
        }
    }
}

#[test]
fn auth_screens_login_register_error_render_and_switch_tabs() {
    let vp_rect = viewport_rect();

    let mut login_app = scene_auth_login();
    render_and_audit("auth-login", &mut login_app);
    let login_layout = login_app.auth_screen().layout().clone();
    assert_rect_inside(login_layout.card_rect, vp_rect, "auth-login card");
    assert!(login_layout.username_rect.is_some());
    assert!(login_layout.password_rect.is_some());
    assert!(login_layout.display_name_rect.is_none());
    assert!(login_layout.error_banner_rect.is_none());
    let login_rgba = render_and_verify_png("auth-login.png", &mut login_app);
    assert_region_non_uniform_and_distinct_from_bg(
        &login_rgba,
        login_layout.card_rect,
        "auth-login",
    );

    let mut register_app = scene_auth_register();
    render_and_audit("auth-register", &mut register_app);
    let register_layout = register_app.auth_screen().layout().clone();
    assert_rect_inside(register_layout.card_rect, vp_rect, "auth-register card");
    assert!(register_layout.invite_code_rect.is_some());
    assert!(register_layout.username_rect.is_some());
    assert!(register_layout.display_name_rect.is_some());
    assert!(register_layout.password_rect.is_some());
    let register_rgba = render_and_verify_png("auth-register.png", &mut register_app);
    assert_region_non_uniform_and_distinct_from_bg(
        &register_rgba,
        register_layout.card_rect,
        "auth-register",
    );

    let mut error_app = scene_auth_error();
    render_and_audit("auth-error", &mut error_app);
    let error_layout = error_app.auth_screen().layout().clone();
    assert_rect_inside(error_layout.card_rect, vp_rect, "auth-error card");
    let err_banner = error_layout
        .error_banner_rect
        .expect("auth-error must lay out error_banner_rect");
    assert_rect_inside(err_banner, error_layout.card_rect, "auth-error banner");
    assert!(
        error_layout.keyring_banner_rect.is_some(),
        "auth-error scene should lay out keyring_banner_rect"
    );
    let error_rgba = render_and_verify_png("auth-error.png", &mut error_app);
    assert_region_non_uniform_and_distinct_from_bg(
        &error_rgba,
        error_layout.card_rect,
        "auth-error",
    );

    let red_pixels = count_reddish_pixels(&error_rgba, err_banner);
    assert!(
        red_pixels > 50,
        "auth-error banner must display red error styling, got {red_pixels} reddish pixels"
    );

    assert!(
        count_differing_pixels(&login_rgba, &register_rgba, vp_rect) > 1_000,
        "Login and Register auth screens must visually differ"
    );
    assert!(
        count_differing_pixels(&login_rgba, &error_rgba, vp_rect) > 1_000,
        "Login and Error auth screens must visually differ"
    );
    assert!(
        count_differing_pixels(&register_rgba, &error_rgba, vp_rect) > 1_000,
        "Register and Error auth screens must visually differ"
    );

    // Interactive tab switching: Login -> Register -> Login.
    assert_eq!(login_app.auth_screen().active_tab, AuthTab::Login);
    let register_tab_rect = login_app
        .auth_screen()
        .layout()
        .tab_rects
        .iter()
        .find(|(tab, _)| *tab == AuthTab::Register)
        .map(|(_, rect)| *rect)
        .expect("Register tab rect");
    let (rx, ry) = rect_center(register_tab_rect);
    let _ = click_at(&mut login_app, rx, ry);
    assert_eq!(
        login_app.auth_screen().active_tab,
        AuthTab::Register,
        "clicking Register tab must switch active_tab to Register"
    );
    render_and_audit("auth-switched-to-register", &mut login_app);
    assert!(
        login_app.auth_screen().layout().display_name_rect.is_some(),
        "Register tab must expose display_name field"
    );

    let login_tab_rect = login_app
        .auth_screen()
        .layout()
        .tab_rects
        .iter()
        .find(|(tab, _)| *tab == AuthTab::Login)
        .map(|(_, rect)| *rect)
        .expect("Login tab rect");
    let (lx, ly) = rect_center(login_tab_rect);
    let _ = click_at(&mut login_app, lx, ly);
    assert_eq!(
        login_app.auth_screen().active_tab,
        AuthTab::Login,
        "clicking Login tab must switch active_tab back to Login"
    );
    render_and_audit("auth-switched-back-to-login", &mut login_app);
    assert!(
        login_app.auth_screen().layout().display_name_rect.is_none(),
        "Login tab must hide display_name field"
    );
}

#[test]
fn admin_panel_renders_qhd_and_passes_audit() {
    let vp_rect = viewport_rect();
    let mut app = scene_settings_admin();
    assert!(
        app.settings_modal().is_open(),
        "scene_settings_admin must open settings modal"
    );
    assert_eq!(app.settings_modal().active_tab, SettingsTab::Admin);

    render_and_audit("settings-admin", &mut app);

    let layout = app.settings_modal().layout().clone();
    assert_rect_inside(layout.card_rect, vp_rect, "settings-admin card");
    assert!(
        layout.card_rect.w >= 500.0 && layout.card_rect.h >= 360.0,
        "unexpectedly small admin modal card {:?}",
        layout.card_rect
    );
    assert!(
        layout.admin_copy_static_rect.is_some(),
        "admin tab must lay out static invite copy button"
    );
    assert!(
        layout.admin_users_viewport_rect.is_some(),
        "admin tab must lay out users viewport"
    );
    assert!(
        !layout.admin_user_actions.is_empty(),
        "admin tab must lay out user management action buttons"
    );

    let rgba = render_and_verify_png("settings-admin.png", &mut app);
    assert_region_non_uniform_and_distinct_from_bg(&rgba, layout.card_rect, "settings-admin");
}

#[test]
fn incoming_call_banner_renders_and_handles_accept_decline_and_group_join() {
    let vp_rect = viewport_rect();
    let mut base_chat_app = scene_chat_filled();
    let base_chat_rgba = render_ui_rgba(&mut base_chat_app);

    // 1. Incoming DM call floating overlay.
    let mut incoming_app = scene_call_incoming_dm();
    let incoming_call_id = incoming_app
        .snapshot()
        .incoming_call
        .as_ref()
        .expect("incoming_call state")
        .call_id;
    render_and_audit("call-incoming-dm", &mut incoming_app);

    let inc_layout = incoming_app.call_panel().incoming_layout().clone();
    assert_rect_inside(inc_layout.card_rect, vp_rect, "incoming call card");
    assert_rect_inside(
        inc_layout.accept_audio_rect,
        inc_layout.card_rect,
        "incoming accept_audio_rect",
    );
    assert_rect_inside(
        inc_layout.accept_video_rect,
        inc_layout.card_rect,
        "incoming accept_video_rect",
    );
    assert_rect_inside(
        inc_layout.decline_rect,
        inc_layout.card_rect,
        "incoming decline_rect",
    );
    assert_no_overlap(
        inc_layout.accept_audio_rect,
        inc_layout.accept_video_rect,
        "incoming accept audio vs video",
    );
    assert_no_overlap(
        inc_layout.accept_video_rect,
        inc_layout.decline_rect,
        "incoming accept video vs decline",
    );

    let incoming_rgba = render_and_verify_png("call-incoming-dm.png", &mut incoming_app);
    assert_region_non_uniform_and_distinct_from_bg(
        &incoming_rgba,
        inc_layout.card_rect,
        "call-incoming-dm",
    );
    assert!(
        count_differing_pixels(&incoming_rgba, &base_chat_rgba, inc_layout.card_rect) > 300,
        "incoming call card must be visually drawn over chat background"
    );

    let (ax, ay) = rect_center(inc_layout.accept_audio_rect);
    let accept_audio_actions = click_at(&mut incoming_app, ax, ay);
    assert!(
        accept_audio_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::AcceptCall {
                call_id,
                with_video: false
            }) if *call_id == incoming_call_id
        )),
        "clicking Accept Audio must emit AcceptCall(with_video: false), got {accept_audio_actions:?}"
    );

    let (vx, vy) = rect_center(inc_layout.accept_video_rect);
    let accept_video_actions = click_at(&mut incoming_app, vx, vy);
    assert!(
        accept_video_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::AcceptCall {
                call_id,
                with_video: true
            }) if *call_id == incoming_call_id
        )),
        "clicking Accept Video must emit AcceptCall(with_video: true), got {accept_video_actions:?}"
    );

    let (dx, dy) = rect_center(inc_layout.decline_rect);
    let decline_actions = click_at(&mut incoming_app, dx, dy);
    assert!(
        decline_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::DeclineCall { call_id }) if *call_id == incoming_call_id
        )),
        "clicking Decline must emit DeclineCall, got {decline_actions:?}"
    );

    // 2. Active group call join banner.
    let mut group_app = scene_call_group_banner();
    let group_id = Uuid::from_u128(0x10);
    let group_call_id = group_app
        .snapshot()
        .active_calls_by_chat
        .get(&group_id)
        .expect("active group call summary")
        .id;
    render_and_audit("call-group-banner", &mut group_app);

    let banner = group_app.call_panel().banner_layout().clone();
    assert_rect_inside(banner.banner_rect, vp_rect, "group call banner");
    assert_rect_inside(
        banner.join_audio_rect,
        banner.banner_rect,
        "group banner join_audio_rect",
    );
    assert_rect_inside(
        banner.join_video_rect,
        banner.banner_rect,
        "group banner join_video_rect",
    );
    assert_no_overlap(
        banner.join_audio_rect,
        banner.join_video_rect,
        "group banner join audio vs video",
    );

    let group_rgba = render_and_verify_png("call-group-banner.png", &mut group_app);
    assert_region_non_uniform_and_distinct_from_bg(
        &group_rgba,
        banner.banner_rect,
        "call-group-banner",
    );
    assert!(
        count_differing_pixels(&group_rgba, &base_chat_rgba, banner.banner_rect) > 300,
        "group call banner must be visually drawn over chat top zone"
    );

    let (jax, jay) = rect_center(banner.join_audio_rect);
    let join_audio_actions = click_at(&mut group_app, jax, jay);
    assert!(
        join_audio_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::JoinCall {
                call_id,
                with_video: false
            }) if *call_id == group_call_id
        )),
        "clicking Join Audio must emit JoinCall(with_video: false), got {join_audio_actions:?}"
    );

    let (jvx, jvy) = rect_center(banner.join_video_rect);
    let join_video_actions = click_at(&mut group_app, jvx, jvy);
    assert!(
        join_video_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::JoinCall {
                call_id,
                with_video: true
            }) if *call_id == group_call_id
        )),
        "clicking Join Video must emit JoinCall(with_video: true), got {join_video_actions:?}"
    );
}

#[test]
fn confirm_modal_kick_and_leave_render_and_handle_confirm_cancel_esc() {
    let vp_rect = viewport_rect();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let group_id = Uuid::from_u128(0x10);

    let mut app = scene_chat_filled();
    render_and_audit("chat-filled-base", &mut app);
    let base_rgba = render_ui_rgba(&mut app);

    let member_actions = app.members_search().panel_layout().member_actions.clone();
    let kick_rect = member_actions
        .iter()
        .find_map(|(act, rect)| match act {
            MemberRowAction::Kick(uid) if *uid == oleg_id => Some(*rect),
            _ => None,
        })
        .expect("Kick action rect for Олег must exist in members panel");
    let leave_rect = member_actions
        .iter()
        .find_map(|(act, rect)| match act {
            MemberRowAction::Leave(uid) if *uid == me_id => Some(*rect),
            _ => None,
        })
        .expect("Leave action rect for self (Сергей) must exist in members panel");

    // --- Kick flow ---
    let (kx, ky) = rect_center(kick_rect);
    let open_kick_actions = click_at(&mut app, kx, ky);
    assert!(
        open_kick_actions.is_empty(),
        "opening Kick confirm modal must not emit CoreCommand yet"
    );
    let pending_kick = app
        .members_search()
        .pending_member_removal()
        .expect("Kick confirm modal must be open");
    assert_eq!(pending_kick.chat_id, group_id);
    assert_eq!(pending_kick.user_id, oleg_id);
    assert!(!pending_kick.is_self_leave);

    render_and_audit("confirm-modal-kick", &mut app);
    let kick_layout = app.members_search().confirm_modal_layout().clone();
    assert_rect_inside(kick_layout.card_rect, vp_rect, "confirm-modal-kick card");
    assert_rect_inside(
        kick_layout.confirm_rect,
        kick_layout.card_rect,
        "confirm-modal-kick confirm_rect",
    );
    assert_rect_inside(
        kick_layout.cancel_rect,
        kick_layout.card_rect,
        "confirm-modal-kick cancel_rect",
    );
    assert_rect_inside(
        kick_layout.close_rect,
        kick_layout.card_rect,
        "confirm-modal-kick close_rect",
    );
    assert_no_overlap(
        kick_layout.cancel_rect,
        kick_layout.confirm_rect,
        "confirm-modal-kick cancel vs confirm",
    );

    let kick_rgba = render_and_verify_png("confirm-modal-kick.png", &mut app);
    assert_region_non_uniform_and_distinct_from_bg(
        &kick_rgba,
        kick_layout.card_rect,
        "confirm-modal-kick",
    );
    assert!(
        count_differing_pixels(&kick_rgba, &base_rgba, kick_layout.card_rect) > 500,
        "Kick confirm modal must visually differ from underlying chat"
    );

    // Clicking Cancel closes without emitting UiAction.
    let (cx, cy) = rect_center(kick_layout.cancel_rect);
    let cancel_actions = click_at(&mut app, cx, cy);
    assert!(
        cancel_actions.is_empty(),
        "Cancel must close confirm modal without UiAction, got {cancel_actions:?}"
    );
    assert!(app.members_search().pending_member_removal().is_none());

    // Re-open Kick modal and press Escape -> closes without emitting UiAction.
    let _ = click_at(&mut app, kx, ky);
    assert!(app.members_search().pending_member_removal().is_some());
    let esc_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        physical_key: None,
        modifiers: Modifiers::default(),
    });
    assert!(
        esc_actions.is_empty(),
        "Escape must close confirm modal without UiAction, got {esc_actions:?}"
    );
    assert!(app.members_search().pending_member_removal().is_none());

    // Re-open Kick modal and click Confirm -> emits CoreCommand::KickMember.
    let _ = click_at(&mut app, kx, ky);
    assert!(app.members_search().pending_member_removal().is_some());
    render_and_audit("confirm-modal-kick-reopen", &mut app);
    let confirm_kick_rect = app.members_search().confirm_modal_layout().confirm_rect;
    let (cfx, cfy) = rect_center(confirm_kick_rect);
    let confirm_kick_actions = click_at(&mut app, cfx, cfy);
    assert!(app.members_search().pending_member_removal().is_none());
    assert!(
        confirm_kick_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::KickMember { chat_id, user_id })
                if *chat_id == group_id && *user_id == oleg_id
        )),
        "Confirm Kick must emit CoreCommand::KickMember, got {confirm_kick_actions:?}"
    );

    // --- Leave flow ---
    let (lx, ly) = rect_center(leave_rect);
    let open_leave_actions = click_at(&mut app, lx, ly);
    assert!(
        open_leave_actions.is_empty(),
        "opening Leave confirm modal must not emit CoreCommand yet"
    );
    let pending_leave = app
        .members_search()
        .pending_member_removal()
        .expect("Leave confirm modal must be open");
    assert_eq!(pending_leave.chat_id, group_id);
    assert_eq!(pending_leave.user_id, me_id);
    assert!(pending_leave.is_self_leave);

    render_and_audit("confirm-modal-leave", &mut app);
    let leave_layout = app.members_search().confirm_modal_layout().clone();
    assert_rect_inside(leave_layout.card_rect, vp_rect, "confirm-modal-leave card");
    assert_rect_inside(
        leave_layout.confirm_rect,
        leave_layout.card_rect,
        "confirm-modal-leave confirm_rect",
    );
    assert_rect_inside(
        leave_layout.cancel_rect,
        leave_layout.card_rect,
        "confirm-modal-leave cancel_rect",
    );
    assert_rect_inside(
        leave_layout.close_rect,
        leave_layout.card_rect,
        "confirm-modal-leave close_rect",
    );
    assert_no_overlap(
        leave_layout.cancel_rect,
        leave_layout.confirm_rect,
        "confirm-modal-leave cancel vs confirm",
    );

    let leave_rgba = render_and_verify_png("confirm-modal-leave.png", &mut app);
    assert_region_non_uniform_and_distinct_from_bg(
        &leave_rgba,
        leave_layout.card_rect,
        "confirm-modal-leave",
    );
    assert!(
        count_differing_pixels(&leave_rgba, &base_rgba, leave_layout.card_rect) > 500,
        "Leave confirm modal must visually differ from underlying chat"
    );

    let (lfx, lfy) = rect_center(leave_layout.confirm_rect);
    let confirm_leave_actions = click_at(&mut app, lfx, lfy);
    assert!(app.members_search().pending_member_removal().is_none());
    assert!(
        confirm_leave_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::LeaveChat { chat_id }) if *chat_id == group_id
        )),
        "Confirm Leave must emit CoreCommand::LeaveChat, got {confirm_leave_actions:?}"
    );
}
