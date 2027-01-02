use std::f32::consts::{FRAC_PI_2, PI};
use std::sync::Arc;

use chrono::Utc;
use rudis_core::traits::{
    LocalScreenShareState, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
    ScreenShareConfig, ScreenSourceKind, YuvI420Frame,
};
use rudis_draw::{DrawCmd, QuadKind};
use rudis_proto::{CallKind, CallParticipantState, CallStatus, UserDto, UserKind};

use super::*;
use crate::{Modifiers, Viewport};

const TEST_SCALE: f32 = 1.333;

fn test_viewport() -> Viewport {
    Viewport::new(2560, 1440, TEST_SCALE)
}

fn test_top_rect() -> Rect {
    Rect::new(290.0, 0.0, 960.0, 320.0)
}

fn rect_center(rect: Rect) -> (f32, f32) {
    (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
}

fn left_press(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

fn left_release(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

fn escape_key() -> UiInputEvent {
    UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    }
}

fn make_user(id: Uuid, display_name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(display_name.to_lowercase()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: Utc::now(),
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn make_participant(user_id: Uuid, display_name: &str) -> CallParticipantView {
    CallParticipantView {
        user_id,
        display_name: display_name.to_string(),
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
        rtt_ms: None,
        vad_threshold_db: None,
        mic_gain: None,
    }
}

fn make_local_screen_share(starting: bool) -> LocalScreenShareState {
    LocalScreenShareState {
        config: ScreenShareConfig {
            source_id: "monitor-1".to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P1080,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        },
        width: 1920,
        height: 1080,
        fps: 30,
        audio_active: false,
        audio_warning: None,
        starting,
    }
}

fn make_active_call_snapshot(
    me_id: Uuid,
    participants: Vec<CallParticipantView>,
    local_screen_share: Option<LocalScreenShareState>,
) -> AppStateSnapshot {
    let call_id = Uuid::from_u128(100);
    let chat_id = Uuid::from_u128(200);
    AppStateSnapshot {
        me: Some(make_user(me_id, "Me")),
        active_call: Some(ActiveCallState {
            call_id,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share,
            participants,
        }),
        ..AppStateSnapshot::default()
    }
}

#[test]
fn volume_popover_closes_on_escape_and_outside_click() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let snapshot = make_active_call_snapshot(
        me_id,
        vec![
            make_participant(me_id, "Me"),
            make_participant(peer_id, "Alice"),
        ],
        None,
    );
    let top_rect = test_top_rect();
    let vp = test_viewport();
    let mut panel = CallPanelState::new();
    panel.sync_from_snapshot(&snapshot);

    // Trigger layout population via a neutral mouse move.
    panel.handle_panel_event(
        &UiInputEvent::MouseMove {
            x_dp: top_rect.x + 4.0,
            y_dp: top_rect.y + 4.0,
        },
        &snapshot,
        top_rect,
        vp,
    );
    let peer_vol_rect = panel
        .call_layout()
        .target_volume_btn_rects
        .iter()
        .find(|(t, _)| *t == VolumeTarget::Voice(peer_id))
        .map(|(_, r)| *r)
        .expect("peer volume button rect");

    // Click peer volume button to open popover.
    let (vx, vy) = rect_center(peer_vol_rect);
    let (consumed, actions, _) =
        panel.handle_panel_event(&left_press(vx, vy), &snapshot, top_rect, vp);
    assert!(consumed);
    assert!(actions.is_empty());
    assert!(panel.volume_popover.is_some());

    // Escape closes the popover.
    let (consumed, actions, _) = panel.handle_panel_event(&escape_key(), &snapshot, top_rect, vp);
    assert!(consumed);
    assert!(actions.is_empty());
    assert!(panel.volume_popover.is_none());

    // Reopen popover and recompute layout so popover_rect is populated.
    panel.handle_panel_event(&left_press(vx, vy), &snapshot, top_rect, vp);
    assert!(panel.volume_popover.is_some());
    panel.handle_panel_event(
        &UiInputEvent::MouseMove { x_dp: vx, y_dp: vy },
        &snapshot,
        top_rect,
        vp,
    );
    let pop_rect = panel
        .call_layout()
        .popover_rect
        .expect("volume popover rect");

    // Clicking inside the popover away from the slider keeps it open without dragging.
    let (consumed, actions, _) = panel.handle_panel_event(
        &left_press(pop_rect.x + 4.0, pop_rect.y + 4.0),
        &snapshot,
        top_rect,
        vp,
    );
    assert!(consumed);
    assert!(actions.is_empty());
    assert!(panel.volume_popover.is_some());
    assert!(!panel.is_dragging_overlay());

    // Clicking outside the popover closes it.
    let (consumed, actions, _) = panel.handle_panel_event(
        &left_press(pop_rect.x - 20.0, pop_rect.y - 20.0),
        &snapshot,
        top_rect,
        vp,
    );
    assert!(consumed);
    assert!(actions.is_empty());
    assert!(panel.volume_popover.is_none());
}

#[test]
fn volume_popover_clears_dragging_on_focus_loss() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let pop_rect = Rect::new(100.0, 100.0, 248.0, 88.0);
    let slider_rect = Rect::new(114.0, 142.0, 220.0, 8.0);
    let layout = CallPanelLayout {
        popover_rect: Some(pop_rect),
        popover_slider_rect: Some(slider_rect),
        ..CallPanelLayout::default()
    };
    let mut popover = Some(VolumePopoverState {
        call_id: Uuid::from_u128(100),
        target: VolumeTarget::Voice(peer_id),
        user_id: peer_id,
        display_name: "Alice".to_string(),
        anchor_rect: Rect::new(100.0, 70.0, 68.0, 24.0),
        dragging: false,
    });
    let mut actions = Vec::new();

    // Start dragging at the middle of the slider.
    let (sx, sy) = rect_center(slider_rect);
    let consumed = handle_volume_popover_event(
        &mut popover,
        &layout,
        Some(me_id),
        &left_press(sx, sy),
        &mut actions,
    );
    assert!(consumed);
    assert!(popover.as_ref().is_some_and(|p| p.dragging));
    assert_eq!(actions.len(), 1);

    // Focus loss clears dragging while keeping the popover open.
    actions.clear();
    let consumed = handle_volume_popover_event(
        &mut popover,
        &layout,
        Some(me_id),
        &UiInputEvent::FocusChanged(false),
        &mut actions,
    );
    assert!(!consumed);
    assert!(popover.as_ref().is_some_and(|p| !p.dragging));
    assert!(actions.is_empty());

    // Subsequent mouse moves must not emit volume changes once dragging is cleared.
    handle_volume_popover_event(
        &mut popover,
        &layout,
        Some(me_id),
        &UiInputEvent::MouseMove {
            x_dp: slider_rect.right(),
            y_dp: sy,
        },
        &mut actions,
    );
    assert!(actions.is_empty());
}

#[test]
fn volume_popover_clamps_gain_at_edges_and_invalid_coords() {
    let slider = Rect::new(100.0, 140.0, 200.0, 8.0);
    assert!(slider_x_to_gain(slider.x - 50.0, slider).abs() < 1e-5);
    assert!(slider_x_to_gain(slider.x, slider).abs() < 1e-5);
    assert!((slider_x_to_gain(slider.x + slider.w * 0.5, slider) - 1.0).abs() < 1e-5);
    assert!((slider_x_to_gain(slider.right(), slider) - 2.0).abs() < 1e-5);
    assert!((slider_x_to_gain(slider.right() + 50.0, slider) - 2.0).abs() < 1e-5);

    // Non-finite coordinates and degenerate slider widths fall back safely to 1.0.
    assert!((slider_x_to_gain(f32::NAN, slider) - 1.0).abs() < 1e-5);
    assert!((slider_x_to_gain(f32::INFINITY, slider) - 1.0).abs() < 1e-5);
    assert!((slider_x_to_gain(f32::NEG_INFINITY, slider) - 1.0).abs() < 1e-5);
    assert!((slider_x_to_gain(150.0, Rect::new(100.0, 140.0, 0.0, 8.0)) - 1.0).abs() < 1e-5);
    assert!((slider_x_to_gain(150.0, Rect::new(100.0, 140.0, -10.0, 8.0)) - 1.0).abs() < 1e-5);

    // Verify command routing for self mic, peer voice, and peer screen share.
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let layout = CallPanelLayout {
        popover_rect: Some(Rect::new(80.0, 100.0, 240.0, 88.0)),
        popover_slider_rect: Some(slider),
        ..CallPanelLayout::default()
    };

    for (target, x_dp, expected) in [
        (
            VolumeTarget::Voice(me_id),
            slider.x - 10.0,
            UiAction::Core(CoreCommand::SetMicGain(0.0)),
        ),
        (
            VolumeTarget::Voice(peer_id),
            slider.right() + 10.0,
            UiAction::Core(CoreCommand::SetPeerVolume {
                user_id: peer_id,
                gain: 2.0,
            }),
        ),
        (
            VolumeTarget::Screen(peer_id),
            slider.x + slider.w * 0.5,
            UiAction::Core(CoreCommand::SetScreenShareVolume {
                user_id: peer_id,
                gain: 1.0,
            }),
        ),
    ] {
        let mut popover = Some(VolumePopoverState {
            call_id: Uuid::from_u128(100),
            target,
            user_id: target.user_id(),
            display_name: "User".to_string(),
            anchor_rect: Rect::new(80.0, 70.0, 68.0, 24.0),
            dragging: true,
        });
        let mut actions = Vec::new();
        let consumed = handle_volume_popover_event(
            &mut popover,
            &layout,
            Some(me_id),
            &UiInputEvent::MouseMove {
                x_dp,
                y_dp: slider.y + 4.0,
            },
            &mut actions,
        );
        assert!(consumed);
        assert_eq!(actions, vec![expected]);
    }
}

#[test]
fn screen_menu_selects_update_source_and_stop_and_respects_disabled() {
    let me_id = Uuid::from_u128(1);
    let snapshot = make_active_call_snapshot(
        me_id,
        vec![make_participant(me_id, "Me")],
        Some(make_local_screen_share(false)),
    );
    let top_rect = test_top_rect();
    let vp = test_viewport();
    let mut panel = CallPanelState::new();
    panel.sync_from_snapshot(&snapshot);

    // Populate layout, then click ScreenShare button to open the active screen menu.
    panel.handle_panel_event(
        &UiInputEvent::MouseMove {
            x_dp: top_rect.x + 10.0,
            y_dp: top_rect.y + 10.0,
        },
        &snapshot,
        top_rect,
        vp,
    );
    let screen_btn = panel
        .call_layout()
        .screen_share_btn_rect
        .expect("screen share button rect");
    let (sx, sy) = rect_center(screen_btn);
    panel.handle_panel_event(&left_press(sx, sy), &snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(sx, sy), &snapshot, top_rect, vp);
    assert!(panel.is_screen_menu_open());

    // Populate screen menu layout via move, then click "Update source".
    panel.handle_panel_event(
        &UiInputEvent::MouseMove { x_dp: sx, y_dp: sy },
        &snapshot,
        top_rect,
        vp,
    );
    let update_rect = panel
        .call_layout()
        .screen_menu_update_rect
        .expect("screen menu update rect");
    let stop_rect = panel
        .call_layout()
        .screen_menu_stop_rect
        .expect("screen menu stop rect");
    let menu_rect = panel
        .call_layout()
        .screen_menu_rect
        .expect("screen menu rect");

    let (ux, uy) = rect_center(update_rect);
    panel.handle_panel_event(&left_press(ux, uy), &snapshot, top_rect, vp);
    let (consumed, actions, outcome) =
        panel.handle_panel_event(&left_release(ux, uy), &snapshot, top_rect, vp);
    assert!(consumed);
    assert!(!panel.is_screen_menu_open());
    assert_eq!(outcome, CallPanelOutcome::OpenScreenSharePickerUpdate);
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::RefreshScreenSources)]
    );

    // Reopen and click "Stop screen share".
    panel.handle_panel_event(&left_press(sx, sy), &snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(sx, sy), &snapshot, top_rect, vp);
    assert!(panel.is_screen_menu_open());

    let (stx, sty) = rect_center(stop_rect);
    panel.handle_panel_event(&left_press(stx, sty), &snapshot, top_rect, vp);
    let (consumed, actions, outcome) =
        panel.handle_panel_event(&left_release(stx, sty), &snapshot, top_rect, vp);
    assert!(consumed);
    assert!(!panel.is_screen_menu_open());
    assert_eq!(outcome, CallPanelOutcome::None);
    assert_eq!(actions, vec![UiAction::Core(CoreCommand::StopScreenShare)]);

    // While starting == true, update item is disabled and Escape/outside click close the menu.
    let starting_snapshot = make_active_call_snapshot(
        me_id,
        vec![make_participant(me_id, "Me")],
        Some(make_local_screen_share(true)),
    );
    panel.handle_panel_event(&left_press(sx, sy), &starting_snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(sx, sy), &starting_snapshot, top_rect, vp);
    assert!(panel.is_screen_menu_open());

    panel.handle_panel_event(&left_press(ux, uy), &starting_snapshot, top_rect, vp);
    let (_, actions, outcome) =
        panel.handle_panel_event(&left_release(ux, uy), &starting_snapshot, top_rect, vp);
    assert!(actions.is_empty());
    assert_eq!(outcome, CallPanelOutcome::None);
    assert!(panel.is_screen_menu_open());

    // Clicking outside closes the screen menu.
    let (consumed, _, _) = panel.handle_panel_event(
        &left_press(menu_rect.x - 30.0, menu_rect.y - 30.0),
        &starting_snapshot,
        top_rect,
        vp,
    );
    assert!(consumed);
    assert!(!panel.is_screen_menu_open());

    // Reopen and close via Escape.
    panel.handle_panel_event(&left_press(sx, sy), &starting_snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(sx, sy), &starting_snapshot, top_rect, vp);
    assert!(panel.is_screen_menu_open());
    let (consumed, _, _) =
        panel.handle_panel_event(&escape_key(), &starting_snapshot, top_rect, vp);
    assert!(consumed);
    assert!(!panel.is_screen_menu_open());
}

#[test]
fn call_panel_switches_between_grid_and_focus_modes() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let snapshot = make_active_call_snapshot(
        me_id,
        vec![
            make_participant(me_id, "Me"),
            make_participant(peer_id, "Bob"),
        ],
        None,
    );
    let top_rect = test_top_rect();
    let vp = test_viewport();
    let mut panel = CallPanelState::new();
    panel.sync_from_snapshot(&snapshot);
    assert_eq!(panel.view_mode(), CallViewMode::Grid);

    panel.handle_panel_event(
        &UiInputEvent::MouseMove {
            x_dp: top_rect.x + 10.0,
            y_dp: top_rect.y + 10.0,
        },
        &snapshot,
        top_rect,
        vp,
    );
    let peer_tile = panel
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == CallTile::Participant(peer_id))
        .map(|(_, r)| *r)
        .expect("peer tile rect");

    // Click upper-left area of the tile (away from the bottom-right volume pill) to enter Focus.
    let click_x = peer_tile.x + 16.0;
    let click_y = peer_tile.y + 16.0;
    panel.handle_panel_event(&left_press(click_x, click_y), &snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(click_x, click_y), &snapshot, top_rect, vp);
    assert_eq!(
        panel.view_mode(),
        CallViewMode::Focus(CallTile::Participant(peer_id))
    );

    // Recompute focus layout and toggle strip collapse, then return to Grid.
    panel.handle_panel_event(
        &UiInputEvent::MouseMove {
            x_dp: top_rect.x + 10.0,
            y_dp: top_rect.y + 10.0,
        },
        &snapshot,
        top_rect,
        vp,
    );
    if let Some(strip_btn) = panel.call_layout().focus_strip_toggle_btn_rect {
        let (tx, ty) = rect_center(strip_btn);
        assert!(!panel.is_strip_collapsed());
        panel.handle_panel_event(&left_press(tx, ty), &snapshot, top_rect, vp);
        panel.handle_panel_event(&left_release(tx, ty), &snapshot, top_rect, vp);
        assert!(panel.is_strip_collapsed());
    }

    let grid_btn = panel
        .call_layout()
        .focus_grid_btn_rect
        .expect("focus grid button rect");
    let (gx, gy) = rect_center(grid_btn);
    panel.handle_panel_event(&left_press(gx, gy), &snapshot, top_rect, vp);
    panel.handle_panel_event(&left_release(gx, gy), &snapshot, top_rect, vp);
    assert_eq!(panel.view_mode(), CallViewMode::Grid);
}

#[test]
fn negative_clicks_outside_and_empty_participants() {
    let me_id = Uuid::from_u128(1);
    let snapshot = make_active_call_snapshot(me_id, Vec::new(), None);
    let top_rect = test_top_rect();
    let vp = test_viewport();
    let mut panel = CallPanelState::new();
    panel.sync_from_snapshot(&snapshot);

    // Click inside empty grid area does not panic or emit commands.
    let (cx, cy) = rect_center(top_rect);
    let (consumed, actions, outcome) =
        panel.handle_panel_event(&left_press(cx, cy), &snapshot, top_rect, vp);
    assert!(consumed);
    assert!(actions.is_empty());
    assert_eq!(outcome, CallPanelOutcome::None);
    assert_eq!(panel.view_mode(), CallViewMode::Grid);
    assert!(panel.call_layout().call_tile_rects.is_empty());

    // Click completely outside top_rect is not consumed.
    let (consumed, actions, outcome) =
        panel.handle_panel_event(&left_press(5000.0, 5000.0), &snapshot, top_rect, vp);
    assert!(!consumed);
    assert!(actions.is_empty());
    assert_eq!(outcome, CallPanelOutcome::None);

    // Volume popover handler with missing popover_rect safely ignores press.
    let mut popover = Some(VolumePopoverState {
        call_id: Uuid::from_u128(100),
        target: VolumeTarget::Voice(me_id),
        user_id: me_id,
        display_name: "Me".to_string(),
        anchor_rect: Rect::default(),
        dragging: false,
    });
    let mut actions = Vec::new();
    assert!(!handle_volume_popover_event(
        &mut popover,
        &CallPanelLayout::default(),
        Some(me_id),
        &left_press(100.0, 100.0),
        &mut actions,
    ));
    assert!(actions.is_empty());

    // Cursor helpers return Default / None outside interactive controls.
    assert_eq!(
        call_panel_top_cursor(&panel, &snapshot, Some((cx, cy))),
        UiCursor::Default
    );
    assert_eq!(
        call_panel_overlay_cursor(&panel, &snapshot, Some((cx, cy))),
        None
    );
}

#[test]
fn video_texture_pool_deduplicates_reclaims_and_clears() {
    let mut pool = VideoTexturePool::new();
    let mut list = DrawList::new();
    let pixels: Arc<[u8]> = Arc::from(vec![255u8; 16]);
    let peer_a = VideoSlot::Remote(Uuid::from_u128(1));
    let peer_b = VideoSlot::Remote(Uuid::from_u128(2));

    let frame_a1 = UiVideoFrame {
        slot: peer_a,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: Arc::clone(&pixels),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    };
    let tex_a = pool.bind_frame(&mut list, &frame_a1);
    assert_eq!(pool.texture_id(peer_a), Some(tex_a));
    assert_eq!(
        list.cmds()
            .iter()
            .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
            .count(),
        1
    );

    // Same version does not re-upload.
    let tex_a_again = pool.bind_frame(&mut list, &frame_a1);
    assert_eq!(tex_a_again, tex_a);
    assert_eq!(
        list.cmds()
            .iter()
            .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
            .count(),
        1
    );

    // New version reuses TextureId and uploads once more.
    let frame_a2 = UiVideoFrame {
        version: 2,
        ..frame_a1
    };
    assert_eq!(pool.bind_frame(&mut list, &frame_a2), tex_a);
    assert_eq!(
        list.cmds()
            .iter()
            .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
            .count(),
        2
    );

    let frame_b = UiVideoFrame {
        slot: peer_b,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: pixels,
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    };
    let tex_b = pool.bind_frame(&mut list, &frame_b);
    assert_ne!(tex_a, tex_b);

    // Reclaim drops peer_b and keeps peer_a.
    let active = HashSet::from([peer_a]);
    pool.reclaim_inactive(&mut list, &active);
    assert_eq!(pool.texture_id(peer_a), Some(tex_a));
    assert_eq!(pool.texture_id(peer_b), None);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::FreeTexture(id) if *id == tex_b))
    );

    pool.clear_all(&mut list);
    assert_eq!(pool.texture_id(peer_a), None);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::FreeTexture(id) if *id == tex_a))
    );
}

#[test]
fn cover_uv_handles_zero_and_aspect_mismatch() {
    assert_eq!(cover_uv(0.0, 100.0, 160.0, 90.0), [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(cover_uv(100.0, 100.0, 0.0, 90.0), [0.0, 0.0, 1.0, 1.0]);

    let wide = cover_uv(100.0, 100.0, 200.0, 100.0);
    assert!((wide[0] - 0.25).abs() < 1e-5);
    assert!(wide[1].abs() < 1e-5);
    assert!((wide[2] - 0.75).abs() < 1e-5);
    assert!((wide[3] - 1.0).abs() < 1e-5);

    let tall = cover_uv(200.0, 100.0, 100.0, 100.0);
    assert!(tall[0].abs() < 1e-5);
    assert!((tall[1] - 0.25).abs() < 1e-5);
    assert!((tall[2] - 1.0).abs() < 1e-5);
    assert!((tall[3] - 0.75).abs() < 1e-5);
}

fn mk_yuv(w: u32, h: u32, rot: u16, mirror: bool) -> UiVideoFrame {
    let c = w.div_ceil(2) as usize * h.div_ceil(2) as usize;
    let yuv = YuvI420Frame {
        width: w,
        height: h,
        y: Arc::from(vec![128u8; (w * h) as usize]),
        u: Arc::from(vec![128u8; c]),
        v: Arc::from(vec![128u8; c]),
        color_space: VideoColorSpace::Bt709Full,
    };
    UiVideoFrame {
        yuv_i420: Some(Arc::new(yuv)),
        premul_rgba: Arc::from([]),
        ..mk_rgba(1, w, h, rot, mirror)
    }
}

fn mk_rgba(ver: u64, w: u32, h: u32, rot: u16, mirror: bool) -> UiVideoFrame {
    UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: ver,
        width: w,
        height: h,
        premul_rgba: Arc::from(vec![255u8; (w * h * 4) as usize]),
        yuv_i420: None,
        rotation_deg: rot,
        mirror,
    }
}

fn draw_one(pool: &mut VideoTexturePool, r: Rect, f: &UiVideoFrame, cover: bool) -> DrawList {
    let mut list = DrawList::new();
    list.begin(600, 600, 1.0, None);
    pool.draw_frame(&mut list, r, f, cover, 6.0, 1.0);
    list
}

#[test]
fn test_video_pool_reset_gpu_forces_reupload_on_same_version() {
    let (mut pool, mut list) = (VideoTexturePool::new(), DrawList::new());
    let (rgba, mut yuv) = (mk_rgba(7, 4, 4, 0, false), mk_yuv(5, 3, 0, false));
    (yuv.slot, yuv.version) = (VideoSlot::Remote(Uuid::from_u128(1)), 11);
    let r = Rect::new(0.0, 0.0, 100.0, 100.0);
    for (i, reset) in [(0, false), (1, false), (2, true)] {
        if reset {
            pool.reset_gpu();
        }
        list.begin(200, 200, 1.0, None);
        pool.draw_frame(&mut list, r, &rgba, true, 0.0, 1.0);
        pool.draw_frame(&mut list, r, &yuv, true, 0.0, 1.0);
        let up_r = list
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_)));
        let up_y = list
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadYuvI420(_)));
        let free = list
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::FreeTexture(_)));
        assert!(up_r == (i != 1) && up_y == (i != 1) && !free);
    }
}

#[test]
fn test_video_pool_draw_frame_yuv_and_mirror() {
    let (r, f) = (Rect::new(10.0, 20.0, 100.0, 100.0), mk_yuv(15, 9, 0, true));
    let list = draw_one(&mut VideoTexturePool::new(), r, &f, true);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadYuvI420(_)))
    );
    let (q, exp) = (list.quads()[0], cover_uv(100.0, 100.0, 15.0, 9.0));
    assert_eq!(q.kind(), QuadKind::YuvI420);
    assert_eq!(q.params[7] as u32, YuvColorSpace::Bt709Full as u32);
    assert!((q.uv[0] - exp[2]).abs() < 1e-5 && (q.uv[2] - exp[0]).abs() < 1e-5);
    assert!((q.uv[1] - exp[1]).abs() < 1e-5 && (q.uv[3] - exp[3]).abs() < 1e-5);
}

#[test]
fn test_video_pool_draw_frame_rotation_90_270_with_mirror() {
    let r = Rect::new(20.0, 40.0, 200.0, 100.0);
    let exp = cover_uv(100.0, 200.0, 640.0, 480.0);
    for (deg, angle) in [(90u16, FRAC_PI_2), (270u16, 3.0 * FRAC_PI_2)] {
        let f = mk_yuv(640, 480, deg, true);
        let q = draw_one(&mut VideoTexturePool::new(), r, &f, true).quads()[0];
        assert_eq!(q.kind(), QuadKind::YuvI420);
        assert!((q.rect[0] - 70.0).abs() < 1e-3 && (q.rect[1] + 10.0).abs() < 1e-3);
        assert!((q.rect[2] - 100.0).abs() < 1e-3 && (q.rect[3] - 200.0).abs() < 1e-3);
        assert!((q.params[6] - angle).abs() < 1e-5);
        assert!((q.uv[0] - exp[0]).abs() < 1e-5 && (q.uv[2] - exp[2]).abs() < 1e-5);
        assert!((q.uv[1] - exp[3]).abs() < 1e-5 && (q.uv[3] - exp[1]).abs() < 1e-5);
    }
}

#[test]
fn test_video_pool_draw_frame_rgba_fallback() {
    let (mut pool, r) = (VideoTexturePool::new(), Rect::new(0.0, 0.0, 120.0, 80.0));
    for (f, angle, uv) in [
        (mk_rgba(1, 16, 16, 0, false), 0.0, [0.0, 0.0, 1.0, 1.0]),
        (mk_rgba(2, 16, 16, 180, true), PI, [1.0, 0.0, 0.0, 1.0]),
    ] {
        let q = draw_one(&mut pool, r, &f, false).quads()[0];
        assert!(q.kind() == QuadKind::Image && (q.params[6] - angle).abs() < 1e-5);
        assert_eq!(q.uv, uv);
    }
}

#[test]
fn test_video_pool_draw_frame_invalid_dims_or_buffers_no_panic() {
    let (mut pool, mut list) = (VideoTexturePool::new(), DrawList::new());
    let r = Rect::new(0.0, 0.0, 100.0, 100.0);
    list.begin(200, 200, 1.0, None);
    let mut bad = [
        mk_rgba(1, 0, 10, 0, false),
        mk_rgba(2, 4, 4, 0, false),
        mk_yuv(4, 4, 90, true),
    ];
    bad[1].premul_rgba = Arc::from([1u8, 2, 3]);
    if let Some(y) = bad[2].yuv_i420.as_mut() {
        Arc::make_mut(y).y = Arc::from(vec![0u8; 8]);
    }
    for f in &bad {
        pool.draw_frame(&mut list, r, f, true, 0.0, 1.0);
    }
    assert!(list.quads().is_empty() && list.cmds().is_empty());
    assert!(pool.texture_id(VideoSlot::LocalPreview).is_none());
}
