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
use rudis_draw::{DrawCmd, DrawList, Quad, QuadKind, Rect, palette};
use rudis_proto::{
    CallKind, CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, ChatKind,
    ChatMemberRole, UserDto, UserKind,
};
use rudis_text::{Icon, IconRasterizer, TextSystem, rasterize};
use rudis_ui::call_panel_screen::{
    CALL_SPLITTER_HEIGHT_DP, clamp_call_panel_height_dp, contain_rect, format_screen_hud_stats,
    format_screen_quality_badge,
};
use rudis_ui::sidebar_voice::{VoiceSectionArgs, render_voice_section};
use rudis_ui::{
    CallTile, CallViewMode, ElementState, KeyCode, Modifiers, MouseButtonKind, UiAction, UiApp,
    UiCursor, UiInputEvent, UiVideoFrame, VideoSlot, Viewport, VolumeTarget, active_video_slots,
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
            avatar_hash: None,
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
                    rtt_ms: None,
                    vad_threshold_db: None,
                    mic_gain: None,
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
                    rtt_ms: None,
                    vad_threshold_db: None,
                    mic_gain: None,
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
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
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

    let err = [
        palette::ERROR.r,
        palette::ERROR.g,
        palette::ERROR.b,
        palette::ERROR.a,
    ];
    let text_col = [
        palette::TEXT.r,
        palette::TEXT.g,
        palette::TEXT.b,
        palette::TEXT.a,
    ];
    let succ = [
        palette::SUCCESS.r,
        palette::SUCCESS.g,
        palette::SUCCESS.b,
        palette::SUCCESS.a,
    ];

    let find_icon_upload = |list: &DrawList, icon: Icon| -> Option<(u32, u32, u32, u32)> {
        let raster = rasterize(icon, 12);
        list.uploads().iter().find_map(|u| {
            let end = u.offset + (u.w * u.h) as usize;
            (u.w == raster.width
                && u.h == raster.height
                && list.upload_pixels().get(u.offset..end) == Some(raster.mask.as_slice()))
            .then_some((u.x, u.y, u.w, u.h))
        })
    };
    let quad_matches_upload = |q: &Quad, upload: (u32, u32, u32, u32)| -> bool {
        let (du, dv) = (q.uv[2] - q.uv[0], q.uv[3] - q.uv[1]);
        if du <= 0.0 || dv <= 0.0 {
            return false;
        }
        let atlas_w = (upload.2 as f32 / du).round();
        let atlas_h = (upload.3 as f32 / dv).round();
        (q.uv[0] * atlas_w - upload.0 as f32).abs() < 0.5
            && (q.uv[1] * atlas_h - upload.1 as f32).abs() < 0.5
    };

    let render_case = |local: bool, remote: bool| -> (usize, usize, usize) {
        let snap = make_snapshot_with_call(local, remote);
        let mut list = DrawList::new();
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        list.begin(240, 600, 1.0, Some(palette::BG));
        ts.begin_frame(&mut list);
        let h = render_voice_section(&mut list, &mut ts, &mut icons, &snap, args, false);
        assert!(h > 0.0);

        let pills: Vec<&Quad> = list
            .quads()
            .iter()
            .filter(|q| {
                q.kind() == QuadKind::Rounded
                    && q.color == err
                    && q.rect[2] >= 24.0
                    && q.rect[3] >= 12.0
                    && q.rect[3] <= 18.0
            })
            .collect();

        // Each LIVE pill must contain the 4 glyphs of "LIVE" in palette::TEXT.
        for pill in &pills {
            let live_glyphs = list
                .quads()
                .iter()
                .filter(|q| {
                    q.kind() == QuadKind::Glyph
                        && q.color == text_col
                        && q.rect[0] >= pill.rect[0] - 1.0
                        && q.rect[1] >= pill.rect[1] - 1.0
                        && q.rect[0] + q.rect[2] <= pill.rect[0] + pill.rect[2] + 1.0
                        && q.rect[1] + q.rect[3] <= pill.rect[1] + pill.rect[3] + 1.0
                })
                .count();
            assert_eq!(
                live_glyphs, 4,
                "expected 4 glyphs ('L', 'I', 'V', 'E') inside LIVE pill"
            );
        }

        let monitor_upload = find_icon_upload(&list, Icon::Monitor);
        let monitor_quads = if let Some(upload) = monitor_upload {
            list.quads()
                .iter()
                .filter(|q| {
                    q.kind() == QuadKind::Glyph
                        && q.color == err
                        && (q.rect[2] - 12.0).abs() < 0.5
                        && (q.rect[3] - 12.0).abs() < 0.5
                        && quad_matches_upload(q, upload)
                })
                .count()
        } else {
            0
        };

        (pills.len(), monitor_quads, list.quads().len())
    };

    let (pills_none, monitors_none, quads_none) = render_case(false, false);
    let (pills_local, monitors_local, quads_local) = render_case(true, false);
    let (pills_both, monitors_both, quads_both) = render_case(true, true);

    assert_eq!(pills_none, 0, "no LIVE pills when nobody is screen sharing");
    assert_eq!(
        monitors_none, 0,
        "no Monitor icon when nobody is screen sharing"
    );
    assert_eq!(pills_local, 1, "expected 1 LIVE pill for local sharer");
    assert_eq!(
        monitors_local, 1,
        "expected 1 Monitor icon for local sharer"
    );
    assert_eq!(
        pills_both, 2,
        "expected 2 LIVE pills for local + remote sharers"
    );
    assert_eq!(
        monitors_both, 2,
        "expected 2 Monitor icons for local + remote sharers"
    );
    assert!(quads_local > quads_none);
    assert!(quads_both > quads_local);

    // Verify right-to-left icon order on a row with all indicators active:
    // MicOff < HeadphonesOff < Video < Monitor < LIVE pill.
    let mut snap = make_snapshot_with_call(true, false);
    snap.local_muted = true;
    snap.local_deafened = true;
    if let Some(call) = snap.active_call.as_mut() {
        call.camera_on = true;
        call.deafened = true;
        call.muted = true;
        if let Some(p) = call.participants.first_mut() {
            p.camera_on = true;
            p.deafened = true;
            p.muted = true;
        }
    }
    let mut list = DrawList::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.0);
    list.begin(240, 600, 1.0, Some(palette::BG));
    ts.begin_frame(&mut list);
    render_voice_section(&mut list, &mut ts, &mut icons, &snap, args, false);

    let pill = list
        .quads()
        .iter()
        .find(|q| {
            q.kind() == QuadKind::Rounded
                && q.color == err
                && q.rect[2] >= 24.0
                && q.rect[3] >= 12.0
                && q.rect[3] <= 18.0
        })
        .expect("expected LIVE pill for participant with all indicators");

    let icon_x = |icon: Icon, expected_color: [f32; 4]| -> f32 {
        let upload = find_icon_upload(&list, icon)
            .unwrap_or_else(|| panic!("expected atlas upload for {icon:?}"));
        list.quads()
            .iter()
            .find(|q| {
                q.kind() == QuadKind::Glyph
                    && q.color == expected_color
                    && (q.rect[2] - 12.0).abs() < 0.5
                    && (q.rect[3] - 12.0).abs() < 0.5
                    && (q.rect[1] - pill.rect[1]).abs() <= 4.0
                    && quad_matches_upload(q, upload)
            })
            .unwrap_or_else(|| panic!("expected {icon:?} quad on participant row"))
            .rect[0]
    };

    let mic_x = icon_x(Icon::MicOff, err);
    let deaf_x = icon_x(Icon::HeadphonesOff, err);
    let cam_x = icon_x(Icon::Video, succ);
    let mon_x = icon_x(Icon::Monitor, err);
    assert!(
        mic_x < deaf_x && deaf_x < cam_x && cam_x < mon_x && mon_x + 12.0 < pill.rect[0],
        "expected icon order MicOff ({mic_x}) < HeadphonesOff ({deaf_x}) < Video ({cam_x}) < Monitor ({mon_x}) < LIVE ({})",
        pill.rect[0]
    );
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

    let accent = [
        palette::ACCENT.r,
        palette::ACCENT.g,
        palette::ACCENT.b,
        palette::ACCENT.a,
    ];
    let count_header_hud_glyphs = |list: &DrawList, panel_rect: Rect| -> usize {
        let mut count = 0usize;
        for cmd in list.cmds() {
            if let DrawCmd::Quads { start, end } = *cmd {
                for q in &list.quads()[start as usize..end as usize] {
                    if q.kind() == QuadKind::Glyph
                        && q.color == accent
                        && q.rect[0] >= panel_rect.x
                        && q.rect[0] + q.rect[2] <= panel_rect.right()
                        && q.rect[1] >= panel_rect.y
                        && q.rect[1] + q.rect[3] <= panel_rect.y + 38.0
                    {
                        count += 1;
                    }
                }
            }
        }
        count
    };

    // Baseline: without screen HUD metrics, no accent HUD glyphs are emitted in the call header.
    let mut snap_no_hud = make_snapshot_with_call(true, false);
    snap_no_hud.connection_quality = ConnectionQuality {
        rtt_ms: Some(22),
        jitter_ms: Some(4),
        loss_pct: 0.0,
        transport: "UDP".to_string(),
        ..ConnectionQuality::default()
    };
    let mut app_no_hud = UiApp::new();
    app_no_hud.apply_snapshot(snap_no_hud);
    let list_no_hud = render_vp(&mut app_no_hud, Viewport::new(1600, 960, 1.0));
    let panel_rect_no_hud = app_no_hud.call_panel().call_layout().panel_rect;
    assert_eq!(
        count_header_hud_glyphs(&list_no_hud, panel_rect_no_hud),
        0,
        "no screen HUD glyphs expected when screen telemetry is absent"
    );

    // Render active call panel with active screen stats and verify the formatted HUD glyphs
    // are emitted in the call panel header draw commands.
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
    let panel_rect = app.call_panel().call_layout().panel_rect;
    let expected_glyphs = formatted_hw.chars().filter(|c| !c.is_whitespace()).count();
    let actual_glyphs = count_header_hud_glyphs(&list, panel_rect);
    assert_eq!(
        actual_glyphs, expected_glyphs,
        "expected call panel header draw commands to contain all glyphs of '{formatted_hw}'"
    );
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

fn press_esc(app: &mut UiApp) -> Vec<UiAction> {
    app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    })
}

fn make_screen_frame(slot: VideoSlot, width: u32, height: u32) -> UiVideoFrame {
    UiVideoFrame {
        slot,
        width,
        height,
        premul_rgba: Arc::from(vec![200u8; (width * height * 4) as usize]),
        version: 1,
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    }
}

#[test]
fn call_grid_creates_separate_tiles_for_participants_and_screenshares() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);

    // Quality badge formatting: 720p 60 FPS vs fps == 0 (never emits "0 FPS").
    assert_eq!(
        format_screen_quality_badge(1280, 720, 60).as_deref(),
        Some("720p 60 FPS")
    );
    let badge_zero_fps = format_screen_quality_badge(1280, 720, 0);
    assert_eq!(badge_zero_fps.as_deref(), Some("720p"));
    assert!(!badge_zero_fps.unwrap_or_default().contains("0 FPS"));
    assert_eq!(format_screen_quality_badge(0, 0, 0), None);

    // Contain aspect-ratio fit preserves full frame without cropping.
    let dst = Rect::new(0.0, 0.0, 400.0, 400.0);
    let fit = contain_rect(dst, 1280.0, 720.0, 1.0);
    assert!((fit.w - 400.0).abs() <= 1.0);
    assert!((fit.h - 225.0).abs() <= 1.0);
    assert!(fit.y > dst.y && fit.bottom() < dst.bottom());

    let mut snap = make_snapshot_with_call(true, true);
    // Negative case: peer has screen_fps == 0 -> still renders cleanly without "0 FPS".
    if let Some(call) = snap.active_call.as_mut()
        && let Some(p) = call.participants.iter_mut().find(|p| p.user_id == peer_id)
    {
        p.screen_fps = 0;
    }

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    app.update_video_frame(make_screen_frame(VideoSlot::LocalScreen, 16, 9));
    app.update_video_frame(make_screen_frame(VideoSlot::RemoteScreen(peer_id), 16, 9));

    let vp = Viewport::new(1600, 960, 1.0);
    let list = render_vp(&mut app, vp);
    let layout = app.call_panel().call_layout();

    // 2 participants + 1 local screen + 1 remote screen = 4 distinct tiles.
    assert_eq!(layout.call_tile_rects.len(), 4);
    assert!(
        layout
            .call_tile_rects
            .iter()
            .any(|(t, _)| *t == CallTile::Participant(me_id))
    );
    assert!(
        layout
            .call_tile_rects
            .iter()
            .any(|(t, _)| *t == CallTile::Participant(peer_id))
    );
    assert!(layout.call_tile_rects.iter().any(|(t, _)| *t
        == CallTile::ScreenShare {
            user_id: me_id,
            is_local: true,
        }));
    assert!(layout.call_tile_rects.iter().any(|(t, _)| *t
        == CallTile::ScreenShare {
            user_id: peer_id,
            is_local: false,
        }));

    // Image quads for screen shares use full [0, 0, 1, 1] UV (contain, no crop).
    let img_quads: Vec<_> = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Image)
        .collect();
    assert_eq!(img_quads.len(), 2, "expected 2 screen share image quads");
    for q in img_quads {
        assert_eq!(
            q.uv,
            [0.0, 0.0, 1.0, 1.0],
            "screen video must use contain UV"
        );
    }

    // Red "В ЭФИРЕ" badges drawn with palette::ERROR.
    let err = [
        palette::ERROR.r,
        palette::ERROR.g,
        palette::ERROR.b,
        palette::ERROR.a,
    ];
    let live_pills = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Rounded && q.color == err && q.rect[3] <= 22.0)
        .count();
    assert!(live_pills >= 2, "expected at least 2 red В ЭФИРЕ badges");
}

#[test]
fn click_tile_enters_focus_and_debounce_holds_1500ms_on_republish() {
    let peer_id = Uuid::from_u128(2);
    let remote_screen = CallTile::ScreenShare {
        user_id: peer_id,
        is_local: false,
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, true));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);
    assert_eq!(app.call_panel().view_mode(), CallViewMode::Grid);

    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == remote_screen)
        .map(|(_, r)| *r)
        .expect("remote screen tile rect");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen)
    );

    render_vp(&mut app, vp);
    assert!(app.call_panel().call_layout().focus_bar_rect.is_some());
    assert!(app.call_panel().call_layout().focus_grid_btn_rect.is_some());
    assert!(
        app.call_panel()
            .call_layout()
            .focus_fullscreen_btn_rect
            .is_some()
    );

    // Simulate live republish drop: remote screen disappears for 1000ms (< 1500ms debounce).
    app.apply_snapshot(make_snapshot_with_call(false, false));
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen),
        "focus must hold immediately after screen disappears"
    );
    assert!(app.next_animation_wake().is_some());
    assert!(!app.tick_animations(1.0));
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen),
        "focus must still hold at 1000ms < 1500ms"
    );

    // Screen reappears before 1500ms -> debounce cancels and focus stays active.
    app.apply_snapshot(make_snapshot_with_call(false, true));
    assert!(!app.tick_animations(1.0));
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen)
    );

    // Now screen disappears permanently -> after >= 1500ms returns to Grid.
    app.apply_snapshot(make_snapshot_with_call(false, false));
    let changed = app.tick_animations(1.6);
    assert!(changed, "expiring 1500ms debounce must report state change");
    assert_eq!(app.call_panel().view_mode(), CallViewMode::Grid);
}

#[test]
fn fullscreen_toggle_and_auto_exit_on_leave_or_minimize() {
    let peer_id = Uuid::from_u128(2);
    let remote_screen = CallTile::ScreenShare {
        user_id: peer_id,
        is_local: false,
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, true));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    // Enter Focus -> click "На весь экран".
    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == remote_screen)
        .map(|(_, r)| *r)
        .expect("remote screen tile");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    render_vp(&mut app, vp);

    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    let fs_actions = click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());
    assert!(fs_actions.contains(&UiAction::SetWindowFullscreen(true)));

    // In fullscreen, call panel covers the entire viewport (including tiny 480x360 without panic).
    render_vp(&mut app, vp);
    let full_rect = app.call_panel().call_layout().panel_rect;
    assert!((full_rect.w - vp.width_dp()).abs() <= 1.0);
    assert!((full_rect.h - vp.height_dp()).abs() <= 1.0);

    let tiny_vp = Viewport::new(480, 360, 1.0);
    render_vp(&mut app, tiny_vp);
    let tiny_panel = app.call_panel().call_layout().panel_rect;
    assert!((tiny_panel.w - 480.0).abs() <= 1.0);
    assert!((tiny_panel.h - 360.0).abs() <= 1.0);
    render_vp(&mut app, vp);

    // Auto-exit fullscreen on LeaveCall button click.
    let leave_btn = app
        .call_panel()
        .call_layout()
        .leave_btn_rect
        .expect("leave button");
    let (lx, ly) = rect_center(leave_btn);
    let leave_actions = click_at(&mut app, lx, ly);
    assert!(!app.is_call_fullscreen());
    assert!(leave_actions.contains(&UiAction::SetWindowFullscreen(false)));
    assert!(leave_actions.contains(&UiAction::Core(CoreCommand::LeaveCall)));

    // Re-enter fullscreen and verify auto-exit when active_call becomes None in apply_snapshot.
    render_vp(&mut app, vp);
    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());

    let mut ended = make_snapshot_with_call(false, false);
    ended.active_call = None;
    app.apply_snapshot(ended);
    assert!(!app.is_call_fullscreen());
    assert_eq!(app.call_panel().view_mode(), CallViewMode::Grid);

    // Re-enter call + Focus + Fullscreen and verify auto-exit when 1500ms debounce expires.
    app.apply_snapshot(make_snapshot_with_call(false, true));
    render_vp(&mut app, vp);
    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == remote_screen)
        .map(|(_, r)| *r)
        .expect("remote screen tile");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    render_vp(&mut app, vp);
    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());

    // Direct exit_call_fullscreen() (used on MinimizeToTray / host exit).
    app.exit_call_fullscreen();
    assert!(!app.is_call_fullscreen());
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen)
    );

    // Fullscreen also exits when focused screen debounce expires.
    render_vp(&mut app, vp);
    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());
    app.apply_snapshot(make_snapshot_with_call(false, false));
    app.tick_animations(1.6);
    assert!(!app.is_call_fullscreen());
    assert_eq!(app.call_panel().view_mode(), CallViewMode::Grid);
}

#[test]
fn esc_priority_popover_before_fullscreen_before_normal() {
    let peer_id = Uuid::from_u128(2);
    let remote_screen = CallTile::ScreenShare {
        user_id: peer_id,
        is_local: false,
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, true));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    // Enter Focus + Fullscreen.
    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == remote_screen)
        .map(|(_, r)| *r)
        .expect("remote screen tile");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    render_vp(&mut app, vp);
    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());
    render_vp(&mut app, vp);

    // Open screen volume popover while in Fullscreen.
    let vol_btn = app
        .call_panel()
        .call_layout()
        .target_volume_btn_rects
        .iter()
        .find(|(t, _)| *t == VolumeTarget::Screen(peer_id))
        .map(|(_, r)| *r)
        .expect("remote screen volume button");
    let (vx, vy) = rect_center(vol_btn);
    click_at(&mut app, vx, vy);
    assert!(app.call_panel().volume_popover.is_some());

    // Priority 1: Esc closes popover first, stays in Fullscreen.
    let esc1 = press_esc(&mut app);
    assert!(app.call_panel().volume_popover.is_none());
    assert!(app.is_call_fullscreen());
    assert!(!esc1.contains(&UiAction::SetWindowFullscreen(false)));

    // Priority 2: Esc exits Fullscreen -> Focus (not Grid), emits SetWindowFullscreen(false).
    let esc2 = press_esc(&mut app);
    assert!(!app.is_call_fullscreen());
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen)
    );
    assert!(esc2.contains(&UiAction::SetWindowFullscreen(false)));

    // Priority 3: Normal Esc passes through (e.g. closes local error or sidebar search, not fullscreen).
    app.sidebar_mut().search_input.set_focused(true);
    let esc3 = press_esc(&mut app);
    assert!(!esc3.contains(&UiAction::SetWindowFullscreen(false)));
    assert_eq!(
        app.call_panel().view_mode(),
        CallViewMode::Focus(remote_screen)
    );
}

#[test]
fn volume_popover_targets_screen_audio_only_for_remote_with_audio() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);

    // Case 1: local screen share + remote screen share WITH audio.
    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(true, true));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    let targets = &app.call_panel().call_layout().target_volume_btn_rects;
    // Negative case: local screen share must NOT have a screen volume button.
    assert!(
        !targets
            .iter()
            .any(|(t, _)| *t == VolumeTarget::Screen(me_id)),
        "local screen share must not expose screen volume control"
    );
    // Remote screen share with screen_audio_active == true MUST have screen volume button.
    let screen_vol_rect = targets
        .iter()
        .find(|(t, _)| *t == VolumeTarget::Screen(peer_id))
        .map(|(_, r)| *r)
        .expect("remote screen volume button");

    let (vx, vy) = rect_center(screen_vol_rect);
    click_at(&mut app, vx, vy);
    assert_eq!(
        app.call_panel().volume_popover.as_ref().map(|p| p.target),
        Some(VolumeTarget::Screen(peer_id))
    );

    render_vp(&mut app, vp);
    let slider = app
        .call_panel()
        .call_layout()
        .popover_slider_rect
        .expect("volume slider rect");
    let actions = click_at(
        &mut app,
        slider.x + slider.w * 0.75,
        slider.y + slider.h * 0.5,
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::SetScreenShareVolume { user_id, gain })
                if *user_id == peer_id && (*gain - 1.5).abs() <= 0.05
        )),
        "expected SetScreenShareVolume for remote screen, got {actions:?}"
    );

    // Case 2 (negative): remote screen share WITHOUT audio has no screen volume button
    // and closes any open screen volume popover on snapshot update.
    let mut no_audio_snap = make_snapshot_with_call(true, true);
    if let Some(call) = no_audio_snap.active_call.as_mut()
        && let Some(p) = call.participants.iter_mut().find(|p| p.user_id == peer_id)
    {
        p.screen_audio_active = false;
    }
    app.apply_snapshot(no_audio_snap);
    assert!(
        app.call_panel().volume_popover.is_none(),
        "screen volume popover must close when remote screen audio stops"
    );
    render_vp(&mut app, vp);
    assert!(
        !app.call_panel()
            .call_layout()
            .target_volume_btn_rects
            .iter()
            .any(|(t, _)| *t == VolumeTarget::Screen(peer_id)),
        "remote screen without audio must not have volume button"
    );

    // Backward-compat wrapper open_volume_popover(user_id, ...) targets Voice(user_id).
    app.call_panel_mut().open_volume_popover(
        peer_id,
        "Олег".to_string(),
        Rect::new(100.0, 100.0, 68.0, 24.0),
    );
    assert_eq!(
        app.call_panel().volume_popover.as_ref().map(|p| p.target),
        Some(VolumeTarget::Voice(peer_id))
    );
}

#[test]
fn call_button_screenshare_compact_bar_and_active_menu() {
    // Inactive screen share: clicking ScreenShare button emits RefreshScreenSources.
    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, false));
    let wide_vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, wide_vp);

    let layout = app.call_panel().call_layout();
    assert!(!layout.control_bar_compact);
    let ss_btn = layout.screen_share_btn_rect.expect("ScreenShare button");
    let (sx, sy) = rect_center(ss_btn);
    let start_actions = click_at(&mut app, sx, sy);
    assert!(
        start_actions.contains(&UiAction::Core(CoreCommand::RefreshScreenSources)),
        "inactive ScreenShare click should request RefreshScreenSources, got {start_actions:?}"
    );
    assert!(!app.call_panel().is_screen_menu_open());

    // Narrow 480x360 window: control bar switches to compact mode and no button clips outside panel.
    let narrow_vp = Viewport::new(480, 360, 1.0);
    render_vp(&mut app, narrow_vp);
    let narrow_layout = app.call_panel().call_layout();
    assert!(
        narrow_layout.control_bar_compact,
        "expected compact control bar on 480x360 window"
    );
    let panel = narrow_layout.panel_rect;
    for btn in [
        narrow_layout.mute_btn_rect,
        narrow_layout.deafen_btn_rect,
        narrow_layout.camera_btn_rect,
        narrow_layout.screen_share_btn_rect,
        narrow_layout.settings_btn_rect,
        narrow_layout.leave_btn_rect,
    ] {
        let r = btn.expect("all 6 call control buttons must be laid out");
        assert!(
            r.x >= panel.x && r.right() <= panel.right() + 0.5,
            "button {r:?} must not clip outside panel {panel:?}"
        );
    }

    // Active screen share: clicking ScreenShare opens active menu with Update & Stop items.
    app.apply_snapshot(make_snapshot_with_call(true, false));
    render_vp(&mut app, wide_vp);
    let ss_btn = app
        .call_panel()
        .call_layout()
        .screen_share_btn_rect
        .expect("ScreenShare button");
    let (sx, sy) = rect_center(ss_btn);
    click_at(&mut app, sx, sy);
    assert!(app.call_panel().is_screen_menu_open());

    render_vp(&mut app, wide_vp);
    assert!(app.call_panel().call_layout().screen_menu_rect.is_some());
    let update_rect = app
        .call_panel()
        .call_layout()
        .screen_menu_update_rect
        .expect("menu update item");
    let stop_rect = app
        .call_panel()
        .call_layout()
        .screen_menu_stop_rect
        .expect("menu stop item");

    // Esc closes active menu.
    press_esc(&mut app);
    assert!(!app.call_panel().is_screen_menu_open());

    // Re-open menu and click "Изменить качество / звук".
    click_at(&mut app, sx, sy);
    assert!(app.call_panel().is_screen_menu_open());
    let (ux, uy) = rect_center(update_rect);
    let upd_actions = click_at(&mut app, ux, uy);
    assert!(!app.call_panel().is_screen_menu_open());
    assert!(upd_actions.contains(&UiAction::Core(CoreCommand::RefreshScreenSources)));
    assert!(app.screen_share_picker().is_open());

    // Close the Update picker modal before clicking ScreenShare again.
    press_esc(&mut app);
    assert!(!app.screen_share_picker().is_open());

    // Re-open menu and click "Остановить эфир".
    click_at(&mut app, sx, sy);
    assert!(app.call_panel().is_screen_menu_open());
    let (stx, sty) = rect_center(stop_rect);
    let stop_actions = click_at(&mut app, stx, sty);
    assert!(!app.call_panel().is_screen_menu_open());
    assert!(stop_actions.contains(&UiAction::Core(CoreCommand::StopScreenShare)));
}

#[test]
fn audio_warning_banner_enables_system_audio_or_dismisses() {
    let mut snap = make_snapshot_with_call(true, false);
    if let Some(call) = snap.active_call.as_mut()
        && let Some(local) = call.local_screen_share.as_mut()
    {
        local.config.resolution = ScreenResolution::P720;
        local.config.fps = ScreenFrameRate::Fps30;
        local.config.content_type = ScreenContentType::Clarity;
        local.config.audio_mode = ScreenAudioMode::Application {
            pid: Some(1234),
            stream_id: None,
            label: Some("Game".to_string()),
        };
        local.audio_warning = Some("Не удалось изолировать звук приложения".to_string());
    }

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    let layout = app.call_panel().call_layout();
    assert!(layout.audio_warning_rect.is_some());
    let enable_btn = layout
        .audio_warning_enable_btn_rect
        .expect("enable system audio button");
    let dismiss_btn = layout
        .audio_warning_dismiss_btn_rect
        .expect("dismiss warning button");

    // Click "Включить общий звук" -> emits UpdateScreenShare with ScreenAudioMode::System.
    let (ex, ey) = rect_center(enable_btn);
    let enable_actions = click_at(&mut app, ex, ey);
    assert!(
        enable_actions.contains(&UiAction::Core(CoreCommand::UpdateScreenShare {
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Clarity,
            audio_mode: ScreenAudioMode::System,
        })),
        "expected UpdateScreenShare with System audio, got {enable_actions:?}"
    );

    // Click "×" -> emits DismissScreenAudioWarning.
    let (dx, dy) = rect_center(dismiss_btn);
    let dismiss_actions = click_at(&mut app, dx, dy);
    assert!(
        dismiss_actions.contains(&UiAction::Core(CoreCommand::DismissScreenAudioWarning)),
        "expected DismissScreenAudioWarning, got {dismiss_actions:?}"
    );
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.w > 0.0
        && a.h > 0.0
        && b.w > 0.0
        && b.h > 0.0
        && a.x < b.right()
        && a.right() > b.x
        && a.y < b.bottom()
        && a.bottom() > b.y
}

fn assert_small_call_panel_no_overlaps(layout: &rudis_ui::CallPanelLayout, label: &str) {
    let warn = layout
        .audio_warning_rect
        .expect("audio_warning_rect must be laid out");
    let controls = [
        layout.mute_btn_rect.expect("mute_btn_rect"),
        layout.deafen_btn_rect.expect("deafen_btn_rect"),
        layout.camera_btn_rect.expect("camera_btn_rect"),
        layout.screen_share_btn_rect.expect("screen_share_btn_rect"),
        layout.settings_btn_rect.expect("settings_btn_rect"),
        layout.leave_btn_rect.expect("leave_btn_rect"),
    ];
    assert!(
        layout.grid_rect.bottom() <= warn.y - 4.0 + 0.5,
        "{label}: grid_rect {:?} must stay above audio_warning {:?}",
        layout.grid_rect,
        warn
    );
    for (tile_id, tile_r) in &layout.call_tile_rects {
        assert!(
            tile_r.bottom() <= layout.grid_rect.bottom() + 0.5,
            "{label}: tile {tile_id:?} {tile_r:?} overflows grid_rect {:?}",
            layout.grid_rect
        );
        assert!(
            !rects_overlap(*tile_r, warn),
            "{label}: tile {tile_id:?} {tile_r:?} overlaps audio_warning {warn:?}"
        );
        for ctrl in controls {
            assert!(
                !rects_overlap(*tile_r, ctrl),
                "{label}: tile {tile_id:?} {tile_r:?} overlaps control {ctrl:?}"
            );
        }
    }
    for (target, vol_r) in &layout.target_volume_btn_rects {
        assert!(
            !rects_overlap(*vol_r, warn),
            "{label}: volume btn {target:?} {vol_r:?} overlaps audio_warning {warn:?}"
        );
        for ctrl in controls {
            assert!(
                !rects_overlap(*vol_r, ctrl),
                "{label}: volume btn {target:?} {vol_r:?} overlaps control {ctrl:?}"
            );
        }
    }
    if let Some(bar) = layout.focus_bar_rect {
        assert!(
            bar.bottom() <= layout.grid_rect.bottom() + 0.5 && !rects_overlap(bar, warn),
            "{label}: focus_bar_rect {bar:?} overflows grid_rect {:?} or overlaps {warn:?}",
            layout.grid_rect
        );
    }
    if let Some(strip) = layout.focus_strip_rect {
        assert!(
            strip.bottom() <= layout.grid_rect.bottom() + 0.5 && !rects_overlap(strip, warn),
            "{label}: focus_strip_rect {strip:?} overflows grid_rect {:?} or overlaps {warn:?}",
            layout.grid_rect
        );
    }
}

#[test]
fn small_call_panel_480x360_grid_and_focus_do_not_overlap_warning_or_controls() {
    let make_warn_snap = |height_dp: Option<f32>| {
        let mut snap = make_snapshot_with_call(true, true);
        snap.settings.call_panel_height_dp = height_dp;
        if let Some(call) = snap.active_call.as_mut()
            && let Some(local) = call.local_screen_share.as_mut()
        {
            local.audio_warning = Some("Не удалось изолировать звук приложения".to_string());
        }
        snap
    };

    let small_vp = Viewport::new(480, 360, 1.0);
    let peer_id = Uuid::from_u128(2);

    // 1. Grid mode with 4 tiles at 480x360 and minimum 160dp panel height.
    let mut app = UiApp::new();
    app.apply_snapshot(make_warn_snap(Some(160.0)));
    render_vp(&mut app, small_vp);
    let grid_layout = app.call_panel().call_layout().clone();
    assert_small_call_panel_no_overlaps(&grid_layout, "grid 160dp");

    let (mx, my) = rect_center(grid_layout.mute_btn_rect.expect("mute"));
    let mute_actions = click_at(&mut app, mx, my);
    assert!(
        mute_actions.contains(&UiAction::Core(CoreCommand::SetMuted(true))),
        "grid 160dp: mute click must not be intercepted, got {mute_actions:?}"
    );
    assert!(app.call_panel().volume_popover.is_none());
    assert_eq!(app.call_panel().view_mode(), CallViewMode::Grid);

    let (dx, dy) = rect_center(grid_layout.audio_warning_dismiss_btn_rect.expect("dismiss"));
    let dismiss_actions = click_at(&mut app, dx, dy);
    assert!(
        dismiss_actions.contains(&UiAction::Core(CoreCommand::DismissScreenAudioWarning)),
        "grid 160dp: warning dismiss click must not be intercepted, got {dismiss_actions:?}"
    );
    assert!(app.call_panel().volume_popover.is_none());

    // 2. Focus mode on remote screen share at 480x360 with 160dp and default 180dp heights.
    for (label, height_dp) in [("focus 160dp", Some(160.0)), ("focus 180dp", None)] {
        let mut focus_app = UiApp::new();
        focus_app.apply_snapshot(make_warn_snap(height_dp));
        // Enter Focus mode on the remote screen tile via normal click on wide viewport first.
        render_vp(&mut focus_app, Viewport::new(1600, 960, 1.0));
        let remote_screen_rect = focus_app
            .call_panel()
            .call_layout()
            .call_tile_rects
            .iter()
            .find(|(t, _)| {
                *t == CallTile::ScreenShare {
                    user_id: peer_id,
                    is_local: false,
                }
            })
            .map(|(_, r)| *r)
            .expect("remote screen tile");
        let (rx, ry) = rect_center(remote_screen_rect);
        click_at(&mut focus_app, rx, ry);
        assert_eq!(
            focus_app.call_panel().view_mode(),
            CallViewMode::Focus(CallTile::ScreenShare {
                user_id: peer_id,
                is_local: false,
            })
        );

        render_vp(&mut focus_app, small_vp);
        let focus_layout = focus_app.call_panel().call_layout().clone();
        assert_small_call_panel_no_overlaps(&focus_layout, label);

        let (mx, my) = rect_center(focus_layout.mute_btn_rect.expect("mute"));
        let mute_actions = click_at(&mut focus_app, mx, my);
        assert!(
            mute_actions.contains(&UiAction::Core(CoreCommand::SetMuted(true))),
            "{label}: mute click must not be intercepted, got {mute_actions:?}"
        );
        assert!(focus_app.call_panel().volume_popover.is_none());

        let (dx, dy) = rect_center(
            focus_layout
                .audio_warning_dismiss_btn_rect
                .expect("dismiss"),
        );
        let dismiss_actions = click_at(&mut focus_app, dx, dy);
        assert!(
            dismiss_actions.contains(&UiAction::Core(CoreCommand::DismissScreenAudioWarning)),
            "{label}: warning dismiss click must not be intercepted, got {dismiss_actions:?}"
        );
        assert!(focus_app.call_panel().volume_popover.is_none());
    }
}

#[test]
fn fullscreen_context_menu_slider_drag_uses_fullscreen_rect() {
    let peer_id = Uuid::from_u128(2);
    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, false));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    let normal_panel_rect = app.call_panel().call_layout().panel_rect;

    // Enter Focus on the peer participant tile, then Fullscreen.
    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == CallTile::Participant(peer_id))
        .map(|(_, r)| *r)
        .expect("peer participant tile");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    render_vp(&mut app, vp);

    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("fullscreen button");
    let (fx, fy) = rect_center(fs_btn);
    click_at(&mut app, fx, fy);
    assert!(app.is_call_fullscreen());
    render_vp(&mut app, vp);

    // Right-click near the bottom-right edge of the fullscreen peer tile, outside normal call_top_rect.
    let peer_tile = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == peer_id)
        .map(|(_, r)| *r)
        .expect("fullscreen peer tile");
    let anchor_x = peer_tile.right() - 10.0;
    let anchor_y = peer_tile.bottom() - 10.0;
    assert!(
        anchor_x > normal_panel_rect.right() && anchor_y > normal_panel_rect.bottom(),
        "anchor ({anchor_x}, {anchor_y}) must lie outside normal call_top_rect {normal_panel_rect:?}"
    );

    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: anchor_x,
        y_dp: anchor_y,
        modifiers: Modifiers::default(),
    });
    assert!(app.call_panel().context_menu.is_some());
    let menu_layout = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("context menu layout");
    assert!(
        menu_layout.menu_rect.right() > normal_panel_rect.right()
            && menu_layout.menu_rect.bottom() > normal_panel_rect.bottom(),
        "fullscreen context menu {:?} must stay positioned outside normal call_top_rect {:?}",
        menu_layout.menu_rect,
        normal_panel_rect
    );

    // Start dragging the volume slider at 50% (gain ~ 1.0) and drag to 25% (gain ~ 0.5).
    let slider = menu_layout
        .volume_slider_rect
        .expect("context menu volume slider");
    let start_x = slider.x + slider.w * 0.5;
    let start_y = slider.y + slider.h * 0.5;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: start_x,
        y_dp: start_y,
        modifiers: Modifiers::default(),
    });
    assert!(app.call_panel().is_dragging_overlay());

    let drag_x = slider.x + slider.w * 0.25;
    let drag_actions = app.handle_event(UiInputEvent::MouseMove {
        x_dp: drag_x,
        y_dp: start_y,
    });
    assert!(
        drag_actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::SetPeerVolume { user_id, gain })
                if *user_id == peer_id && (*gain - 0.5).abs() <= 0.05
        )),
        "fullscreen slider drag must compute gain (~0.5) against fullscreen rect, got {drag_actions:?}"
    );
    assert_eq!(
        app.call_panel()
            .call_layout()
            .context_menu_layout
            .as_ref()
            .map(|l| l.menu_rect),
        Some(menu_layout.menu_rect),
        "fullscreen context menu must not shift into call_top_rect during drag"
    );

    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: drag_x,
        y_dp: start_y,
        modifiers: Modifiers::default(),
    });
    assert!(!app.call_panel().is_dragging_overlay());
    assert_eq!(
        app.call_panel()
            .call_layout()
            .context_menu_layout
            .as_ref()
            .map(|l| l.menu_rect),
        Some(menu_layout.menu_rect)
    );
}

#[test]
fn screen_volume_popover_closes_when_peer_leaves_with_stale_screen_flags() {
    let peer_id = Uuid::from_u128(2);
    let remote_screen = CallTile::ScreenShare {
        user_id: peer_id,
        is_local: false,
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_snapshot_with_call(false, true));
    let vp = Viewport::new(1600, 960, 1.0);
    render_vp(&mut app, vp);

    // Focus the remote screen share so we also cover the 1500ms focus-debounce window.
    let tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| *t == remote_screen)
        .map(|(_, r)| *r)
        .expect("remote screen tile");
    let (tx, ty) = rect_center(tile_rect);
    click_at(&mut app, tx, ty);
    render_vp(&mut app, vp);

    // Open VolumeTarget::Screen(peer_id) popover.
    let vol_btn = app
        .call_panel()
        .call_layout()
        .target_volume_btn_rects
        .iter()
        .find(|(t, _)| *t == VolumeTarget::Screen(peer_id))
        .map(|(_, r)| *r)
        .expect("remote screen volume button");
    let (vx, vy) = rect_center(vol_btn);
    click_at(&mut app, vx, vy);
    assert_eq!(
        app.call_panel().volume_popover.as_ref().map(|p| p.target),
        Some(VolumeTarget::Screen(peer_id))
    );
    assert!(app.call_panel().has_open_overlay());
    render_vp(&mut app, vp);
    assert!(app.call_panel().call_layout().popover_rect.is_some());

    // Peer transitions to Left while retaining screen_sharing=true, screen_audio_active=true.
    let mut left_snap = make_snapshot_with_call(false, true);
    if let Some(call) = left_snap.active_call.as_mut()
        && let Some(p) = call.participants.iter_mut().find(|p| p.user_id == peer_id)
    {
        p.state = CallParticipantState::Left;
        p.screen_sharing = true;
        p.screen_audio_active = true;
    }
    app.apply_snapshot(left_snap);

    assert!(
        app.call_panel().volume_popover.is_none(),
        "screen volume popover must close immediately when peer leaves"
    );
    assert!(
        !app.call_panel().has_open_overlay(),
        "no ghost overlay must remain after peer leaves"
    );
    assert!(app.call_panel().call_layout().popover_rect.is_none());
    assert!(app.call_panel().call_layout().popover_slider_rect.is_none());

    // Re-rendering during focus debounce must not expose a screen volume button for the Left peer.
    render_vp(&mut app, vp);
    assert!(
        !app.call_panel()
            .call_layout()
            .target_volume_btn_rects
            .iter()
            .any(|(t, _)| *t == VolumeTarget::Screen(peer_id)),
        "Left peer must not expose VolumeTarget::Screen button"
    );
}
