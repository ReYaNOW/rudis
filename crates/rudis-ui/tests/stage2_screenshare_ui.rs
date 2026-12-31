//! Stage 2 Task 11 UI tests: sidebar LIVE badge, draggable 6dp call splitter,
//! active screen video slots, and active screen-share HUD telemetry formatting.

use std::sync::Arc;

use chrono::Utc;
use rudis_core::traits::{
    LocalScreenShareState, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
    ScreenShareConfig, ScreenSourceKind,
};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, QuadKind, Rect, palette};
use rudis_proto::{
    CallKind, CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, ChatKind,
    ChatMemberRole, UserDto, UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::call_panel_screen::{
    CALL_SPLITTER_HEIGHT_DP, clamp_call_panel_height_dp, format_screen_hud_stats,
};
use rudis_ui::sidebar_voice::{VoiceSectionArgs, render_voice_section};
use rudis_ui::{
    ElementState, Modifiers, MouseButtonKind, UiAction, UiApp, UiCursor, UiInputEvent,
    UiVideoFrame, VideoSlot, Viewport, active_video_slots,
};
use uuid::Uuid;

fn make_snapshot_with_call(local_sharing: bool, remote_sharing: bool) -> AppStateSnapshot {
    let now = Utc::now();
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let chat_id = Uuid::from_u128(10);
    let call_id = Uuid::from_u128(99);

    let local_screen_share = local_sharing.then(|| LocalScreenShareState {
        config: ScreenShareConfig {
            source_id: "monitor:0".to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P1080,
            fps: ScreenFrameRate::Fps60,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        },
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: false,
        audio_warning: None,
        starting: false,
    });

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: now,
            last_seen_at: Some(now),
        }),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Игровая".to_string(),
            raw_title: Some("Игровая".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: Some(now),
            active_call_id: Some(call_id),
        }],
        selected_chat_id: Some(chat_id),
        active_call: Some(ActiveCallState {
            call_id,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_at: now,
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share,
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
                    screen_sharing: local_sharing,
                    screen_width: if local_sharing { 1920 } else { 0 },
                    screen_height: if local_sharing { 1080 } else { 0 },
                    screen_fps: if local_sharing { 60 } else { 0 },
                    screen_audio_active: false,
                    screen_local_volume: 1.0,
                },
                CallParticipantView {
                    user_id: peer_id,
                    display_name: "Олег".to_string(),
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    speaking: false,
                    local_volume: 1.0,
                    screen_sharing: remote_sharing,
                    screen_width: if remote_sharing { 1280 } else { 0 },
                    screen_height: if remote_sharing { 720 } else { 0 },
                    screen_fps: if remote_sharing { 60 } else { 0 },
                    screen_audio_active: remote_sharing,
                    screen_local_volume: 1.0,
                },
            ],
        }),
        ..AppStateSnapshot::default()
    };

    snap.active_calls_by_chat.insert(
        chat_id,
        CallSummaryDto {
            id: call_id,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: me_id,
            started_at: now,
            participants: vec![
                CallParticipantDto {
                    user_id: me_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(now),
                },
                CallParticipantDto {
                    user_id: peer_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(now),
                },
            ],
        },
    );
    snap
}

fn render_vp(app: &mut UiApp, vp: Viewport) -> DrawList {
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(vp.scale);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);
    list
}

fn make_frame(slot: VideoSlot) -> UiVideoFrame {
    UiVideoFrame {
        slot,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![255u8; 4 * 4 * 4]),
        version: 1,
    }
}

#[test]
fn splitter_drag_updates_height_and_persists_on_mouse_up() {
    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, false));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    let splitter = app.call_panel().splitter_rect();
    assert!(
        (splitter.h - CALL_SPLITTER_HEIGHT_DP).abs() < 0.5,
        "expected 6dp splitter rect, got {splitter:?}"
    );
    let initial_h = app.call_panel().call_layout().panel_rect.h;
    let cx = splitter.x + splitter.w * 0.5;
    let cy = splitter.y + splitter.h * 0.5;

    // Hover sets NsResize cursor.
    app.handle_event(UiInputEvent::MouseMove { x_dp: cx, y_dp: cy });
    render_vp(&mut app, vp);
    assert_eq!(app.desired_cursor(), UiCursor::NsResize);

    // Drag down by 100dp.
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: cx,
        y_dp: cy,
        modifiers: Modifiers::default(),
    });
    let move_actions = app.handle_event(UiInputEvent::MouseMove {
        x_dp: cx,
        y_dp: cy + 100.0,
    });
    assert!(
        !move_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::UpdateClientSettings(_)))),
        "height must not persist during drag move"
    );
    assert_eq!(app.desired_cursor(), UiCursor::NsResize);

    // Release persists new height.
    let up_actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: cx,
        y_dp: cy + 100.0,
        modifiers: Modifiers::default(),
    });
    let saved_h = up_actions.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::UpdateClientSettings(settings)) => {
            settings.call_panel_height_dp
        }
        _ => None,
    });
    let saved_h = saved_h.expect("MouseUp after drag must persist call_panel_height_dp");
    assert!(
        (saved_h - (initial_h + 100.0)).abs() <= 2.0,
        "expected persisted height ~{}, got {saved_h}",
        initial_h + 100.0
    );

    render_vp(&mut app, vp);
    let after_drag_h = app.call_panel().call_layout().panel_rect.h;
    assert!(
        (after_drag_h - saved_h).abs() <= 2.0,
        "panel height should reflect dragged height"
    );

    // Double-click on splitter resets call_panel_height_dp to None (default).
    let new_splitter = app.call_panel().splitter_rect();
    let ncx = new_splitter.x + new_splitter.w * 0.5;
    let ncy = new_splitter.y + new_splitter.h * 0.5;

    for _ in 0..2 {
        let down_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: ncx,
            y_dp: ncy,
            modifiers: Modifiers::default(),
        });
        let up_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: ncx,
            y_dp: ncy,
            modifiers: Modifiers::default(),
        });
        let all = down_actions.into_iter().chain(up_actions);
        if all.into_iter().any(|a| {
            matches!(
                a,
                UiAction::Core(CoreCommand::UpdateClientSettings(s))
                    if s.call_panel_height_dp.is_none()
            )
        }) {
            render_vp(&mut app, vp);
            assert!(
                app.snapshot().settings.call_panel_height_dp.is_none(),
                "double-click must clear persisted call_panel_height_dp"
            );
            assert!(
                (app.call_panel().call_layout().panel_rect.h - initial_h).abs() <= 2.0,
                "double-click must restore default call panel height"
            );
            return;
        }
    }
    panic!(
        "double-click on splitter did not emit UpdateClientSettings with call_panel_height_dp = None"
    );
}

#[test]
fn splitter_clamps_safely_on_480x360_and_preserves_height_when_collapsed() {
    // Pure clamp check on 480x360 minimum window (center_h = 360).
    let clamped_hi = clamp_call_panel_height_dp(999.0, 360.0);
    let clamped_lo = clamp_call_panel_height_dp(10.0, 360.0);
    assert!((clamped_hi - 240.0).abs() < 0.01);
    assert!((clamped_lo - 160.0).abs() < 0.01);
    // Extreme tiny viewport must not panic.
    let tiny = clamp_call_panel_height_dp(500.0, 150.0);
    assert!(tiny.is_finite() && tiny >= 80.0);

    let mut snap = make_snapshot_with_call(false, false);
    snap.settings.call_panel_height_dp = Some(220.0);
    let mut app = UiApp::new();
    app.apply_snapshot(snap);

    let small_vp = Viewport::new(480, 360, 1.0);
    render_vp(&mut app, small_vp);

    // Drag splitter far past bottom of 480x360 window.
    let splitter = app.call_panel().splitter_rect();
    let cx = splitter.x + splitter.w * 0.5;
    let cy = splitter.y + splitter.h * 0.5;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: cx,
        y_dp: cy,
        modifiers: Modifiers::default(),
    });
    app.handle_event(UiInputEvent::MouseMove {
        x_dp: cx,
        y_dp: 355.0,
    });
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: cx,
        y_dp: 355.0,
        modifiers: Modifiers::default(),
    });
    render_vp(&mut app, small_vp);

    let panel_h = app.call_panel().call_layout().panel_rect.h;
    assert!(
        panel_h <= 240.5,
        "call panel height on 480x360 must stay <= 240dp, got {panel_h}"
    );
    let remaining_for_chat = small_vp.height_dp() - panel_h - CALL_SPLITTER_HEIGHT_DP;
    assert!(
        remaining_for_chat >= 100.0,
        "chat feed must not be zeroed on 480x360, remaining={remaining_for_chat}"
    );

    let persisted_before_collapse = app.snapshot().settings.call_panel_height_dp;
    assert!(persisted_before_collapse.is_some());

    // Collapse call panel: height shrinks to header, splitter hides, persisted height preserved.
    app.call_panel_mut().set_collapsed(true);
    render_vp(&mut app, small_vp);
    assert_eq!(
        app.snapshot().settings.call_panel_height_dp,
        persisted_before_collapse,
        "collapsing panel must not erase call_panel_height_dp"
    );
    assert_eq!(
        app.call_panel().splitter_rect().h,
        0.0,
        "splitter must hide when call panel is collapsed"
    );

    // Uncollapse restores custom height.
    app.call_panel_mut().set_collapsed(false);
    render_vp(&mut app, small_vp);
    assert!(
        (app.call_panel().call_layout().panel_rect.h - panel_h).abs() <= 2.0,
        "uncollapsing must restore custom call_panel_height_dp"
    );
}

#[test]
fn active_video_slots_includes_local_and_remote_screens() {
    let peer_id = Uuid::from_u128(2);
    let other_id = Uuid::from_u128(3);
    let snap = make_snapshot_with_call(true, true);

    let slots = active_video_slots(&snap);
    assert!(slots.contains(&VideoSlot::LocalScreen));
    assert!(slots.contains(&VideoSlot::RemoteScreen(peer_id)));
    assert!(!slots.contains(&VideoSlot::RemoteScreen(other_id)));

    // Verify UiApp retains active screen frames and drops inactive ones on apply_snapshot.
    let mut app = UiApp::new();
    app.update_video_frame(make_frame(VideoSlot::LocalScreen));
    app.update_video_frame(make_frame(VideoSlot::RemoteScreen(peer_id)));
    app.update_video_frame(make_frame(VideoSlot::RemoteScreen(other_id)));
    app.apply_snapshot(snap);

    assert!(app.video_frame(VideoSlot::LocalScreen).is_some());
    assert!(app.video_frame(VideoSlot::RemoteScreen(peer_id)).is_some());
    assert!(app.video_frame(VideoSlot::RemoteScreen(other_id)).is_none());
}

#[test]
fn sidebar_voice_renders_live_badge_for_local_and_remote_sharers() {
    let chat_id = Uuid::from_u128(10);
    let args = VoiceSectionArgs {
        chat_id,
        container_x: 0.0,
        container_w: 240.0,
        start_y: 40.0,
        viewport: Rect::new(0.0, 0.0, 240.0, 600.0),
        scale: 1.0,
    };

    let render_case = |local: bool, remote: bool| -> (usize, usize) {
        let snap = make_snapshot_with_call(local, remote);
        let mut list = DrawList::new();
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        list.begin(240, 600, 1.0, Some(palette::BG));
        ts.begin_frame(&mut list);
        let h = render_voice_section(&mut list, &mut ts, &mut icons, &snap, args, false);
        assert!(h > 0.0);

        let mut error_pills = 0usize;
        let total_quads = list.quads().len();
        let err = [
            palette::ERROR.r,
            palette::ERROR.g,
            palette::ERROR.b,
            palette::ERROR.a,
        ];
        let rounded = QuadKind::Rounded as u32 as f32;
        for q in list.quads() {
            if (q.params[0] - rounded).abs() < 0.01
                && q.color == err
                && q.rect[2] >= 24.0
                && q.rect[3] >= 12.0
                && q.rect[3] <= 18.0
            {
                error_pills += 1;
            }
        }
        (error_pills, total_quads)
    };

    let (pills_none, quads_none) = render_case(false, false);
    let (pills_local, quads_local) = render_case(true, false);
    let (pills_both, quads_both) = render_case(true, true);

    assert_eq!(pills_none, 0, "no LIVE pills when nobody is screen sharing");
    assert_eq!(pills_local, 1, "expected 1 LIVE pill for local sharer");
    assert_eq!(
        pills_both, 2,
        "expected 2 LIVE pills for local + remote sharers"
    );
    assert!(quads_local > quads_none);
    assert!(quads_both > quads_local);
}

#[test]
fn call_panel_hud_formats_active_screen_codec_hw_and_bitrate() {
    let empty = ConnectionQuality::default();
    assert_eq!(format_screen_hud_stats(&empty), None);

    let hw_h264 = ConnectionQuality {
        screen_codec: Some("H264".to_string()),
        screen_hw_encoder: Some(true),
        screen_bitrate_kbps: Some(4000),
        ..ConnectionQuality::default()
    };
    let formatted_hw = format_screen_hud_stats(&hw_h264).expect("should format HW H264 stats");
    assert!(formatted_hw.contains("H264"), "got: {formatted_hw}");
    assert!(formatted_hw.contains("HW"), "got: {formatted_hw}");
    assert!(formatted_hw.contains("4000"), "got: {formatted_hw}");

    let sw_vp8 = ConnectionQuality {
        screen_codec: Some("VP8".to_string()),
        screen_hw_encoder: Some(false),
        screen_bitrate_kbps: Some(2500),
        ..ConnectionQuality::default()
    };
    let formatted_sw = format_screen_hud_stats(&sw_vp8).expect("should format SW VP8 stats");
    assert!(formatted_sw.contains("VP8"), "got: {formatted_sw}");
    assert!(formatted_sw.contains("SW"), "got: {formatted_sw}");
    assert!(formatted_sw.contains("2500"), "got: {formatted_sw}");

    // Render active call panel with active screen stats and verify it renders cleanly.
    let mut snap = make_snapshot_with_call(true, false);
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(22),
        jitter_ms: Some(4),
        loss_pct: 0.0,
        transport: "UDP".to_string(),
        screen_codec: Some("H264".to_string()),
        screen_hw_encoder: Some(true),
        screen_bitrate_kbps: Some(4000),
    };
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let list = render_vp(&mut app, Viewport::new(1600, 960, 1.0));
    assert!(!list.cmds().is_empty());
}
