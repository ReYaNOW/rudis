//! Headless QHD (`2560x1440`, scale `1.333`) visual PNG renders and layout
//! assertions for Stage 2 (Screen Share & Global Hotkeys).

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};

use rudis_core::traits::GlobalHotkeyAction;
use rudis_draw::Rect;
use rudis_headless::stage2_scenes::{
    OLEG_ID, STAGE2_HEIGHT, STAGE2_SCALE, STAGE2_WIDTH, layout_stage2_scene, rect_within_viewport,
    rects_overlap, render_stage2_scene_png, scene_stage2_focus_banner_volume,
    scene_stage2_fullscreen, scene_stage2_grid_splitter_default,
    scene_stage2_grid_splitter_dragged, scene_stage2_picker_start, scene_stage2_picker_update,
    scene_stage2_settings_hotkeys, scene_stage2_settings_hotkeys_capture, stage2_viewport,
};
use rudis_ui::{CallTile, CallViewMode, ScreenSharePickerMode, SettingsTab, VolumeTarget};

fn out_path(name: &str) -> PathBuf {
    PathBuf::from("/tmp/rudis-stage2-png").join(name)
}

fn verify_qhd_png(path: &Path, rgba: &[u8]) {
    assert_eq!(
        rgba.len(),
        (STAGE2_WIDTH * STAGE2_HEIGHT * 4) as usize,
        "{} RGBA buffer size mismatch",
        path.display()
    );
    let meta = std::fs::metadata(path).expect("PNG file metadata");
    assert!(
        meta.len() > 20_000,
        "{} unexpectedly small: {} bytes",
        path.display(),
        meta.len()
    );
    let file = std::fs::File::open(path).expect("open rendered PNG");
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let reader = decoder.read_info().expect("decode PNG header");
    let info = reader.info();
    assert_eq!(info.width, STAGE2_WIDTH, "{} width", path.display());
    assert_eq!(info.height, STAGE2_HEIGHT, "{} height", path.display());
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
}

fn assert_stage_has_colorful_video_pixels(label: &str, rgba: &[u8], stage_rect: Rect) {
    let x0 = ((stage_rect.x + stage_rect.w * 0.2) * STAGE2_SCALE)
        .round()
        .clamp(0.0, (STAGE2_WIDTH - 1) as f32) as u32;
    let x1 = ((stage_rect.x + stage_rect.w * 0.8) * STAGE2_SCALE)
        .round()
        .clamp(0.0, STAGE2_WIDTH as f32) as u32;
    let y0 = ((stage_rect.y + stage_rect.h * 0.2) * STAGE2_SCALE)
        .round()
        .clamp(0.0, (STAGE2_HEIGHT - 1) as f32) as u32;
    let y1 = ((stage_rect.y + stage_rect.h * 0.8) * STAGE2_SCALE)
        .round()
        .clamp(0.0, STAGE2_HEIGHT as f32) as u32;

    assert!(
        x1 > x0 && y1 > y0,
        "{label}: empty stage sample region ({x0}..{x1}, {y0}..{y1}) for {stage_rect:?}"
    );

    let mut total = 0usize;
    let mut non_black = 0usize;
    let mut colorful = 0usize;

    for y in (y0..y1).step_by(2) {
        for x in (x0..x1).step_by(2) {
            let idx = ((y as usize) * (STAGE2_WIDTH as usize) + (x as usize)) * 4;
            let r = rgba[idx];
            let g = rgba[idx + 1];
            let b = rgba[idx + 2];
            total += 1;
            if r > 15 || g > 15 || b > 15 {
                non_black += 1;
            }
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            if max_c >= 100 && max_c.saturating_sub(min_c) >= 40 {
                colorful += 1;
            }
        }
    }

    assert!(total > 0, "{label}: no pixels sampled");
    assert!(
        non_black * 100 >= total * 50,
        "{label}: stage video area is mostly black ({non_black}/{total} non-black pixels)"
    );
    assert!(
        colorful * 100 >= total * 10,
        "{label}: stage video area lacks colorful video pixels ({colorful}/{total} colorful pixels)"
    );
}

#[test]
fn test_stage2_grid_and_splitter() {
    let vp = stage2_viewport();

    let mut default_app = scene_stage2_grid_splitter_default();
    let default_path = out_path("stage2_grid_splitter_default.png");
    let default_rgba =
        render_stage2_scene_png(&default_path, &mut default_app).expect("render default grid");
    verify_qhd_png(&default_path, &default_rgba);

    let default_call = default_app.call_panel().call_layout().clone();
    let default_splitter = default_app.call_panel().splitter_rect();
    let default_sidebar = default_app.sidebar().layout().panel_rect;
    let default_chat = default_app.chat_feed().layout().area_rect;

    assert!(rect_within_viewport(default_call.panel_rect, vp, 1.5));
    assert!(rect_within_viewport(default_splitter, vp, 1.5));
    assert!(default_splitter.h >= 5.0, "splitter bar must be visible");
    assert!(
        default_call.call_tile_rects.iter().any(|(tile, _)| {
            *tile
                == CallTile::ScreenShare {
                    user_id: OLEG_ID,
                    is_local: false,
                }
        }),
        "screen share tile must be present in grid"
    );
    assert!(
        !default_app.sidebar().layout().voice_rows.is_empty(),
        "sidebar voice sub-list with LIVE badge must be populated"
    );
    assert!(!rects_overlap(
        default_sidebar,
        default_call.panel_rect,
        1.0
    ));
    assert!(!rects_overlap(default_call.panel_rect, default_chat, 1.0));
    assert!(!rects_overlap(
        default_call.panel_rect,
        default_splitter,
        1.0
    ));

    let mut dragged_app = scene_stage2_grid_splitter_dragged();
    let dragged_path = out_path("stage2_grid_splitter_dragged.png");
    let dragged_rgba =
        render_stage2_scene_png(&dragged_path, &mut dragged_app).expect("render dragged grid");
    verify_qhd_png(&dragged_path, &dragged_rgba);

    let dragged_call = dragged_app.call_panel().call_layout().clone();
    let dragged_splitter = dragged_app.call_panel().splitter_rect();
    let dragged_chat = dragged_app.chat_feed().layout().area_rect;

    assert!(
        dragged_call.panel_rect.h > default_call.panel_rect.h + 100.0,
        "dragged call panel height ({}) must exceed default ({})",
        dragged_call.panel_rect.h,
        default_call.panel_rect.h
    );
    assert!(dragged_splitter.y > default_splitter.y + 100.0);
    assert!(!rects_overlap(dragged_call.panel_rect, dragged_chat, 1.0));
    assert_ne!(
        default_rgba, dragged_rgba,
        "default and dragged splitter PNGs must visually differ"
    );
}

#[test]
fn test_stage2_focus_banner_volume() {
    let vp = stage2_viewport();
    let mut app = scene_stage2_focus_banner_volume();
    let path = out_path("stage2_focus_banner_volume.png");
    let rgba = render_stage2_scene_png(&path, &mut app).expect("render focus banner volume");
    verify_qhd_png(&path, &rgba);

    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(CallTile::ScreenShare {
            user_id: OLEG_ID,
            is_local: false,
        })
    );
    let layout = app.call_panel().call_layout();
    let focus_bar = layout.focus_bar_rect.expect("focus top bar rect");
    let focus_strip = layout.focus_strip_rect.expect("focus thumbnail strip rect");
    let banner = layout
        .audio_warning_rect
        .expect("amber audio warning banner");
    let popover = layout.popover_rect.expect("screen volume popover rect");

    assert!(rect_within_viewport(focus_bar, vp, 1.5));
    assert!(rect_within_viewport(focus_strip, vp, 1.5));
    assert!(rect_within_viewport(banner, vp, 1.5));
    assert!(rect_within_viewport(popover, vp, 1.5));
    assert!(!rects_overlap(focus_bar, focus_strip, 1.0));
    assert!(!rects_overlap(focus_strip, banner, 1.0));
    assert!(
        app.call_panel()
            .volume_popover
            .as_ref()
            .is_some_and(|p| p.target == VolumeTarget::Screen(OLEG_ID)),
        "volume popover must target Олег's screen audio"
    );

    let stage_rect = layout
        .call_tile_rects
        .iter()
        .find_map(|(tile, rect)| {
            (*tile
                == CallTile::ScreenShare {
                    user_id: OLEG_ID,
                    is_local: false,
                })
            .then_some(*rect)
        })
        .expect("focused screen share stage rect");
    assert_stage_has_colorful_video_pixels("focus_banner_volume", &rgba, stage_rect);
}

#[test]
fn test_stage2_fullscreen() {
    let vp = stage2_viewport();
    let mut app = scene_stage2_fullscreen();
    let path = out_path("stage2_fullscreen.png");
    let rgba = render_stage2_scene_png(&path, &mut app).expect("render fullscreen");
    verify_qhd_png(&path, &rgba);

    assert!(app.is_call_fullscreen(), "app must be in call fullscreen");
    let call_rect = app.call_panel().call_layout().panel_rect;
    assert!(
        (call_rect.x).abs() <= 1.5
            && (call_rect.y).abs() <= 1.5
            && (call_rect.w - vp.width_dp()).abs() <= 2.0
            && (call_rect.h - vp.height_dp()).abs() <= 2.0,
        "fullscreen call panel must cover full viewport: {call_rect:?} vs {}x{}",
        vp.width_dp(),
        vp.height_dp()
    );
    assert!(
        app.call_panel().splitter_rect().h <= 0.0,
        "splitter must be hidden in fullscreen"
    );
    assert!(
        app.call_panel().call_layout().focus_bar_rect.is_some(),
        "focus top bar must remain visible in fullscreen"
    );

    let stage_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find_map(|(tile, rect)| {
            (*tile
                == CallTile::ScreenShare {
                    user_id: OLEG_ID,
                    is_local: false,
                })
            .then_some(*rect)
        })
        .expect("fullscreen focused screen share stage rect");
    assert_stage_has_colorful_video_pixels("fullscreen", &rgba, stage_rect);
}

#[test]
fn test_stage2_picker_modals() {
    let vp = stage2_viewport();

    let mut start_app = scene_stage2_picker_start();
    let start_path = out_path("stage2_picker_start.png");
    let start_rgba =
        render_stage2_scene_png(&start_path, &mut start_app).expect("render picker start");
    verify_qhd_png(&start_path, &start_rgba);

    assert_eq!(
        start_app.screen_share_picker().mode(),
        Some(ScreenSharePickerMode::Start)
    );
    let start_layout = start_app.screen_share_picker().layout();
    assert!(rect_within_viewport(start_layout.card_rect, vp, 1.5));
    assert!(
        start_layout.source_rows.len() >= 3,
        "Start picker must list multiple realistic sources"
    );
    assert!(!rects_overlap(
        start_layout.res_720_rect,
        start_layout.res_1080_rect,
        0.5
    ));
    assert!(!rects_overlap(
        start_layout.fps_30_rect,
        start_layout.fps_60_rect,
        0.5
    ));
    assert!(!rects_overlap(
        start_layout.cancel_rect,
        start_layout.submit_rect,
        0.5
    ));
    assert!(
        start_layout.audio_menu_rect.h > 0.0,
        "audio dropdown menu must be open in Start picker scene"
    );

    let mut update_app = scene_stage2_picker_update();
    let update_path = out_path("stage2_picker_update.png");
    let update_rgba =
        render_stage2_scene_png(&update_path, &mut update_app).expect("render picker update");
    verify_qhd_png(&update_path, &update_rgba);

    assert_eq!(
        update_app.screen_share_picker().mode(),
        Some(ScreenSharePickerMode::Update)
    );
    let update_layout = update_app.screen_share_picker().layout();
    assert!(rect_within_viewport(update_layout.card_rect, vp, 1.5));
    assert!(
        update_layout.source_rows.is_empty(),
        "Update picker must hide source list"
    );
    assert!(!rects_overlap(
        update_layout.cancel_rect,
        update_layout.submit_rect,
        0.5
    ));
    assert_ne!(start_rgba, update_rgba);
}

#[test]
fn test_stage2_settings_hotkeys() {
    let vp = stage2_viewport();

    let mut normal_app = scene_stage2_settings_hotkeys();
    let normal_path = out_path("stage2_settings_hotkeys.png");
    let normal_rgba =
        render_stage2_scene_png(&normal_path, &mut normal_app).expect("render hotkeys tab");
    verify_qhd_png(&normal_path, &normal_rgba);

    assert_eq!(
        normal_app.settings_modal().active_tab(),
        SettingsTab::Hotkeys
    );
    assert!(!normal_app.is_capturing_hotkey());
    let hk_layout = &normal_app.settings_modal().layout().hotkeys;
    let status_card = hk_layout
        .status_card_rect
        .expect("backend status card must be rendered");
    assert!(rect_within_viewport(status_card, vp, 1.5));
    assert_eq!(hk_layout.action_rows.len(), 3);
    for (idx, row) in hk_layout.action_rows.iter().enumerate() {
        assert!(rect_within_viewport(row.row_rect, vp, 1.5));
        assert!(!rects_overlap(status_card, row.row_rect, 0.5));
        assert!(!rects_overlap(row.bind_rect, row.clear_rect, 0.5));
        if idx > 0 {
            let prev = hk_layout.action_rows[idx - 1];
            assert!(!rects_overlap(prev.row_rect, row.row_rect, 0.5));
        }
    }

    let mut capture_app = scene_stage2_settings_hotkeys_capture();
    layout_stage2_scene(&mut capture_app);
    assert_eq!(
        capture_app.settings_modal().capturing_hotkey,
        Some(GlobalHotkeyAction::ToggleMute),
        "ToggleMute hotkey capture must be active"
    );
    let capture_path = out_path("stage2_settings_hotkeys_capture.png");
    let capture_rgba =
        render_stage2_scene_png(&capture_path, &mut capture_app).expect("render hotkeys capture");
    verify_qhd_png(&capture_path, &capture_rgba);
    assert_ne!(
        normal_rgba, capture_rgba,
        "normal and capture hotkeys PNGs must visually differ"
    );
}
