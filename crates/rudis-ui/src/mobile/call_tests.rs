use std::sync::Arc;

use chrono::Utc;
use rudis_core::traits::{MediaDevice, UiVideoFrame, VideoColorSpace, VideoSlot, YuvI420Frame};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, CoreCommand,
};
use rudis_draw::{DrawCmd, DrawList, QuadKind, Rect};
use rudis_proto::{CallKind, CallParticipantState, CallStatus, ChatKind, UserDto, UserKind};
use rudis_text::TextSystem;
use uuid::Uuid;

use crate::avatar_cache::AvatarTextureCache;
use crate::call_panel::VideoTexturePool;
use crate::mobile::gesture::{TouchAction, TouchInput};
use crate::mobile::stack::{BottomSheetKind, ScreenId};
use crate::mobile::{MobileFrameCtx, MobileOrientation, MobileOutput, MobileUi, ShellEffect};

fn tap_rect(ui: &mut MobileUi, rect: Rect, scale: f32, t_ns: u64) {
    let x = (rect.x + rect.w * 0.5) * scale;
    let y = (rect.y + rect.h * 0.5) * scale;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x,
        y,
        time_nanos: t_ns,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x,
        y,
        time_nanos: t_ns + 20_000_000,
    });
}

fn make_call_snapshot(
    camera_on: bool,
    screen_sharing: bool,
    with_cameras: bool,
) -> (AppStateSnapshot, Uuid, Uuid, Uuid) {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let cameras = if with_cameras {
        vec![
            MediaDevice {
                id: "cam-front".to_owned(),
                name: "Фронтальная камера".to_owned(),
                is_default: true,
            },
            MediaDevice {
                id: "cam-back".to_owned(),
                name: "Основная камера".to_owned(),
                is_default: false,
            },
        ]
    } else {
        Vec::new()
    };

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(UserDto {
            id: me_id,
            username: Some("sergey".to_owned()),
            display_name: "Сергей".to_owned(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Семья".to_owned(),
            raw_title: Some("Семья".to_owned()),
            peer_user_id: None,
            peer_online: false,
            member_count: 3,
            my_role: None,
            last_msg_seq: 10,
            last_read_seq: 8,
            unread_count: 2,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: Some(call_id),
        }],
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
            camera_on,
            local_screen_share: None,
            participants: vec![
                CallParticipantView {
                    user_id: me_id,
                    display_name: "Сергей".to_owned(),
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on,
                    speaking: false,
                    local_volume: 1.0,
                    screen_sharing: false,
                    screen_width: 0,
                    screen_height: 0,
                    screen_fps: 0,
                    screen_audio_active: false,
                    screen_local_volume: 1.0,
                    rtt_ms: Some(18),
                    vad_threshold_db: None,
                    mic_gain: None,
                },
                CallParticipantView {
                    user_id: peer_id,
                    display_name: "Максим".to_owned(),
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    speaking: true,
                    local_volume: 1.0,
                    screen_sharing,
                    screen_width: if screen_sharing { 1920 } else { 0 },
                    screen_height: if screen_sharing { 1080 } else { 0 },
                    screen_fps: if screen_sharing { 30 } else { 0 },
                    screen_audio_active: false,
                    screen_local_volume: 1.0,
                    rtt_ms: Some(16),
                    vad_threshold_db: None,
                    mic_gain: None,
                },
            ],
        }),
        connection_quality: ConnectionQuality {
            rtt_ms: Some(18),
            ..ConnectionQuality::default()
        },
        cameras,
        ..AppStateSnapshot::default()
    };
    if with_cameras {
        snap.settings.selected_camera = Some("cam-front".to_owned());
    }
    (snap, me_id, peer_id, chat_id)
}

fn render_frame(
    ui: &mut MobileUi,
    snapshot: &AppStateSnapshot,
    frames: &[UiVideoFrame],
    viewport_px: (u32, u32),
    t_ns: u64,
) -> (MobileOutput, DrawList) {
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();
    let out = ui.frame(MobileFrameCtx {
        snapshot,
        video_frames: frames,
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px,
        scale: 2.0,
        frame_time_nanos: t_ns,
    });
    (out, list)
}

#[test]
fn test_call_fullscreen_live_requests_landscape_other_screens_portrait() {
    let (snap, _me_id, _peer_id, chat_id) = make_call_snapshot(false, true, true);
    let mut ui = MobileUi::new();

    // Chats screen -> Portrait.
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Chat screen -> Portrait.
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Settings screen -> Portrait.
    ui.stack_mut().push_screen(ScreenId::Settings);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 3_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Normal Call screen -> Portrait.
    ui.stack_mut().push_screen(ScreenId::Call);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 4_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Tap LIVE fullscreen expand button -> LandscapeAllowed.
    let live_expand = ui
        .call()
        .layout()
        .live_expand_rect
        .expect("LIVE expand button must be laid out");
    tap_rect(&mut ui, live_expand, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (1830, 824), 50_000_000);
    assert_eq!(out.orientation, MobileOrientation::LandscapeAllowed);
    assert!(ui.call().is_fullscreen());

    // Tap exit fullscreen -> back to Portrait.
    let exit_rect = ui
        .call()
        .layout()
        .fullscreen_exit_rect
        .expect("fullscreen exit button must be laid out");
    tap_rect(&mut ui, exit_rect, 2.0, 60_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 100_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);
    assert!(!ui.call().is_fullscreen());

    // Tap video participant tile -> LandscapeAllowed.
    let peer_tile = ui
        .call()
        .layout()
        .participant_tiles
        .iter()
        .find(|t| t.has_video)
        .expect("video participant tile must exist")
        .rect;
    tap_rect(&mut ui, peer_tile, 2.0, 120_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (1830, 824), 160_000_000);
    assert_eq!(out.orientation, MobileOrientation::LandscapeAllowed);
}

#[test]
fn test_call_camera_toggle_emits_select_devices_front_back() {
    let (mut snap, _me_id, _peer_id, _chat_id) = make_call_snapshot(true, false, true);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);

    let switch_rect = ui.call().layout().camera_switch_rect;
    assert!(switch_rect.w > 0.0 && switch_rect.h > 0.0);

    // Front -> Back.
    tap_rect(&mut ui, switch_rect, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            CoreCommand::SelectDevices {
                camera: Some(id),
                ..
            } if id == "cam-back"
        )),
        "expected SelectDevices switching to cam-back, got: {:?}",
        out.commands
    );

    // Update snapshot to cam-back, tap again -> Front.
    snap.settings.selected_camera = Some("cam-back".to_owned());
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 50_000_000);
    tap_rect(&mut ui, switch_rect, 2.0, 60_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 90_000_000);
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            CoreCommand::SelectDevices {
                camera: Some(id),
                ..
            } if id == "cam-front"
        )),
        "expected SelectDevices switching back to cam-front, got: {:?}",
        out.commands
    );
}

#[test]
fn test_call_renders_route_ping_ms_without_p2p_label_and_more_sheet_breakdown() {
    let (snap, _me_id, peer_id, _chat_id) = make_call_snapshot(false, true, true);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);

    let layout = ui.call().layout();
    assert!(
        layout.header_subtitle.contains("18 мс"),
        "header subtitle must show local RTT in мс: {}",
        layout.header_subtitle
    );
    assert!(!layout.header_subtitle.contains("P2P"));
    assert_eq!(layout.live_label.as_deref(), Some("LIVE · Экран Максим"));

    let peer_tile = layout
        .participant_tiles
        .iter()
        .find(|t| t.user_id == peer_id)
        .expect("peer tile must exist");
    // route_ping_ms(18, 16) = 34 мс
    assert_eq!(peer_tile.ping_label.as_deref(), Some("34 мс"));
    assert!(
        !peer_tile
            .ping_label
            .as_deref()
            .unwrap_or("")
            .contains("P2P")
    );

    // Tap `⋯` dock button to open CallMore sheet.
    let more_rect = layout.dock_more_rect;
    tap_rect(&mut ui, more_rect, 2.0, 10_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(ui.stack().has_interactive_overlay());
    let sheet_lines = &ui.call().layout().more_sheet_route_lines;
    assert!(
        sheet_lines
            .iter()
            .any(|l| l.contains("Вы → сервер: 18 мс") && l.contains("Участник → сервер: 16 мс")),
        "more sheet must render route breakdown line, got: {sheet_lines:?}"
    );
    assert!(
        sheet_lines.iter().all(|l| !l.contains("P2P")),
        "no P2P label allowed in more sheet"
    );
}

#[test]
fn test_call_dock_camera_button_emits_shell_preflight_permission_effect() {
    let (mut snap, _me_id, _peer_id, _chat_id) = make_call_snapshot(false, false, true);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);

    // Camera is OFF -> tapping dock camera button emits ShellEffect::RequestCameraEnable.
    let cam_rect = ui.call().layout().dock_camera_rect;
    tap_rect(&mut ui, cam_rect, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(
        out.shell_effects
            .contains(&ShellEffect::RequestCameraEnable),
        "expected ShellEffect::RequestCameraEnable, got: {:?}",
        out.shell_effects
    );

    // Camera is ON -> tapping dock camera button emits CoreCommand::SetCameraEnabled(false).
    if let Some(call) = snap.active_call.as_mut() {
        call.camera_on = true;
    }
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 50_000_000);
    tap_rect(&mut ui, cam_rect, 2.0, 60_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 90_000_000);
    assert!(
        out.commands.contains(&CoreCommand::SetCameraEnabled(false)),
        "expected SetCameraEnabled(false), got: {:?}",
        out.commands
    );
}

#[test]
fn test_call_yuv_i420_odd_dimensions_and_local_preview_mirror_no_panic() {
    let (snap, _me_id, peer_id, _chat_id) = make_call_snapshot(true, true, true);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);

    // Odd-sized I420 frame (5x3 -> chroma 3x2) with BT.709 and mirror=true on LocalPreview,
    // plus an invalid/empty frame that must be ignored without panic.
    let yuv_odd = Arc::new(YuvI420Frame {
        width: 5,
        height: 3,
        y: Arc::from(vec![128_u8; 5 * 3]),
        u: Arc::from(vec![128_u8; 3 * 2]),
        v: Arc::from(vec![128_u8; 3 * 2]),
        color_space: VideoColorSpace::Bt709Limited,
    });
    let frames = vec![
        UiVideoFrame {
            slot: VideoSlot::LocalPreview,
            version: 1,
            width: 5,
            height: 3,
            premul_rgba: Arc::from([]),
            yuv_i420: Some(yuv_odd),
            rotation_deg: 0,
            mirror: true,
        },
        UiVideoFrame {
            slot: VideoSlot::RemoteScreen(peer_id),
            version: 1,
            width: 0,
            height: 0,
            premul_rgba: Arc::from([]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: false,
        },
    ];

    let (out, list) = render_frame(&mut ui, &snap, &frames, (824, 1830), 2_000_000);
    assert_eq!(out.next_frame_ms, Some(0));
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadYuvI420(_))),
        "expected UploadYuvI420 for odd-sized I420 LocalPreview frame"
    );
    assert!(
        list.quads().iter().any(|q| q.kind() == QuadKind::YuvI420),
        "expected QuadKind::YuvI420 quad for odd-sized I420 frame"
    );
}

#[test]
fn test_call_negative_inputs_empty_call_zero_viewport_no_cameras_and_call_end_resets() {
    // 1. Render Call with active_call == None and zero viewport -> no panic.
    let empty_snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &empty_snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let (out, _) = render_frame(&mut ui, &empty_snap, &[], (0, 0), 2_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);
    let (out, _) = render_frame(&mut ui, &empty_snap, &[], (824, 1830), 3_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // 2. Tap camera switch when camera_on == false or cameras list is empty -> no SelectDevices.
    let (mut snap, _me_id, _peer_id, _chat_id) = make_call_snapshot(false, true, false);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 4_000_000);
    let switch_rect = ui.call().layout().camera_switch_rect;
    tap_rect(&mut ui, switch_rect, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::SelectDevices { .. })),
        "camera switch must not emit SelectDevices when camera is off or device list is empty"
    );

    // 3. Open fullscreen LIVE and CallMore sheet, then end call (active_call -> None).
    let live_expand = ui
        .call()
        .layout()
        .live_expand_rect
        .expect("LIVE expand button must exist");
    tap_rect(&mut ui, live_expand, 2.0, 50_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (1830, 824), 80_000_000);
    assert_eq!(out.orientation, MobileOrientation::LandscapeAllowed);

    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::CallMore, 90_000_000);
    assert!(ui.stack().has_interactive_overlay());

    // Call ends -> active_call becomes None.
    snap.active_call = None;
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 100_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);
    assert!(!ui.call().is_fullscreen());
    assert!(
        !ui.stack().has_interactive_overlay(),
        "CallMore sheet must be closed when active_call ends"
    );
}

#[test]
fn test_call_dock_chat_disabled_without_active_call_does_not_pop_screen() {
    let empty_snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &empty_snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let _ = render_frame(&mut ui, &empty_snap, &[], (824, 1830), 2_000_000);

    let chat_rect = ui.call().layout().dock_chat_rect;
    assert!(chat_rect.w > 0.0 && chat_rect.h > 0.0);
    tap_rect(&mut ui, chat_rect, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &empty_snap, &[], (824, 1830), 40_000_000);
    assert_eq!(
        ui.stack().current_screen(),
        ScreenId::Call,
        "dock chat button must be no-op when active_call is None"
    );
    assert!(out.commands.is_empty());
}

#[test]
fn test_call_sheets_small_viewport_do_not_panic() {
    let (snap, _me_id, _peer_id, _chat_id) = make_call_snapshot(false, true, true);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (640, 400), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);

    // 320x200 dp at scale 2.0 = 640x400 px (and 320x200 px at scale 2.0 = 160x100 dp).
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::CallMore, 2_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (640, 400), 3_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (320, 200), 4_000_000);
    assert!(ui.call().layout().sheet_rect.is_some());

    ui.on_back();
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::AudioOutputPicker, 5_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (640, 400), 6_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (320, 200), 7_000_000);
    assert!(ui.call().layout().sheet_rect.is_some());
}

#[test]
fn test_call_video_aspect_ratio_fit_portrait_landscape_and_rotated() {
    use super::fit_video_rect;

    // Zero-dimension fallback must return bounds without NaN/div-by-zero.
    let bounds = Rect::new(10.0, 20.0, 300.0, 200.0);
    assert_eq!(fit_video_rect(bounds, 0, 1080, 0, 2.0), bounds);
    assert_eq!(fit_video_rect(bounds, 1920, 0, 90, 2.0), bounds);

    let (snap, _me_id, peer_id, _chat_id) = make_call_snapshot(false, true, false);
    let rgba = Arc::<[u8]>::from(vec![0x80_u8; 160 * 90 * 4]);
    let make_frame = |rotation_deg: u16| UiVideoFrame {
        slot: VideoSlot::RemoteScreen(peer_id),
        version: 1,
        width: 160,
        height: 90,
        premul_rgba: Arc::clone(&rgba),
        yuv_i420: None,
        rotation_deg,
        mirror: false,
    };

    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);

    // 1. LIVE card in portrait preserves 16:9 inside live_card_rect.
    let frame_0 = make_frame(0);
    let (_, list) = render_frame(
        &mut ui,
        &snap,
        std::slice::from_ref(&frame_0),
        (824, 1830),
        2_000_000,
    );
    let card_rect = ui
        .call()
        .layout()
        .live_card_rect
        .expect("LIVE card must be laid out");
    let card_quad = list
        .quads()
        .iter()
        .find(|q| q.kind() == QuadKind::Image)
        .expect("LIVE card must emit an Image quad");
    let card_ratio = card_quad.rect[2] / card_quad.rect[3];
    assert!(
        (card_ratio - 16.0 / 9.0).abs() < 0.03,
        "LIVE card video must preserve 16:9 aspect ratio, got {card_ratio}"
    );
    assert!(card_quad.rect[2] <= card_rect.w * 2.0 + 1.0);
    assert!(card_quad.rect[3] <= card_rect.h * 2.0 + 1.0);

    // 2. Fullscreen 16:9 in portrait (9:20) -> letterboxed to 16:9, centered vertically.
    ui.set_fullscreen_live(true);
    let (_, list) = render_frame(
        &mut ui,
        &snap,
        std::slice::from_ref(&frame_0),
        (900, 2000),
        3_000_000,
    );
    let q_port = list
        .quads()
        .iter()
        .find(|q| q.kind() == QuadKind::Image)
        .expect("fullscreen portrait must emit an Image quad");
    let port_ratio = q_port.rect[2] / q_port.rect[3];
    assert!(
        (port_ratio - 16.0 / 9.0).abs() < 0.02,
        "portrait fullscreen must preserve 16:9, got {port_ratio}"
    );
    assert!((q_port.rect[2] - 900.0).abs() <= 2.0);
    assert!(
        q_port.rect[3] < 600.0,
        "portrait 16:9 must not stretch to full height"
    );
    let port_cy = q_port.rect[1] + q_port.rect[3] * 0.5;
    assert!(
        (port_cy - 1000.0).abs() <= 2.0,
        "portrait video must be vertically centered"
    );

    // 3. Fullscreen 16:9 in landscape (20:9) -> pillarboxed to 16:9, centered horizontally.
    let (_, list) = render_frame(&mut ui, &snap, &[frame_0], (2000, 900), 4_000_000);
    let q_land = list
        .quads()
        .iter()
        .find(|q| q.kind() == QuadKind::Image)
        .expect("fullscreen landscape must emit an Image quad");
    let land_ratio = q_land.rect[2] / q_land.rect[3];
    assert!(
        (land_ratio - 16.0 / 9.0).abs() < 0.02,
        "landscape fullscreen must preserve 16:9, got {land_ratio}"
    );
    assert!((q_land.rect[3] - 900.0).abs() <= 2.0);
    assert!(
        q_land.rect[2] < 1700.0,
        "landscape 16:9 must not stretch to full width"
    );
    let land_cx = q_land.rect[0] + q_land.rect[2] * 0.5;
    assert!(
        (land_cx - 1000.0).abs() <= 2.0,
        "landscape video must be horizontally centered"
    );

    // 4. Fullscreen 16:9 with rotation_deg = 90 in portrait (9:20) -> visual 9:16 fit.
    let frame_90 = make_frame(90);
    let (_, list) = render_frame(&mut ui, &snap, &[frame_90], (900, 2000), 5_000_000);
    let q_rot = list
        .quads()
        .iter()
        .find(|q| q.kind() == QuadKind::Image)
        .expect("rotated fullscreen must emit an Image quad");
    // draw_frame swaps w/h into draw_rect and rotates by 90 deg around center, so
    // unrotated quad w/h matches raw 16:9 and visual rotated w/h (rect[3]/rect[2]) is 9:16.
    let raw_ratio = q_rot.rect[2] / q_rot.rect[3];
    assert!(
        (raw_ratio - 16.0 / 9.0).abs() < 0.02,
        "rotated 90° quad must keep raw 16:9 texture aspect, got {raw_ratio}"
    );
    assert!(
        (q_rot.rect[3] - 900.0).abs() <= 2.0,
        "rotated 90° visual width must fit portrait width 900px, got {}",
        q_rot.rect[3]
    );
    assert!(
        (q_rot.rect[2] - 1600.0).abs() <= 2.0,
        "rotated 90° visual height must be 1600px (9:16), got {}",
        q_rot.rect[2]
    );
}

#[test]
fn mobile_call_survival_shows_badge_and_screen_audio_toggle_while_normal_is_clean() {
    use rudis_core::ui_contract::SurvivalVideoStatus;
    use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};

    let (mut snap, _chat_id, _me_id, _peer_id) = make_call_snapshot(false, true, false);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);

    // 1. Normal mode: 0 new badges and no screen-audio override button.
    snap.effective_network_mode = EffectiveNetworkMode::Normal;
    snap.survival_video_status = SurvivalVideoStatus::Inactive;
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);
    let normal_layout = ui.call().layout().clone();
    assert_eq!(normal_layout.survival_badge_label, None);
    assert_eq!(normal_layout.survival_video_status_label, None);
    assert_eq!(normal_layout.screen_audio_toggle_rect, None);

    // 2. Survival mode with TileScreen: shows "12–15 КБ/с" and "Тайловая демка",
    //    but hides "Звук демки" while the sharer has no screen audio track.
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.survival_video_status = SurvivalVideoStatus::TileScreen;
    snap.screen_audio_override = false;
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 3_000_000);
    let no_audio_layout = ui.call().layout().clone();
    assert_eq!(
        no_audio_layout.survival_badge_label.as_deref(),
        Some("12–15 КБ/с")
    );
    assert_eq!(
        no_audio_layout.survival_video_status_label.as_deref(),
        Some("Тайловая демка")
    );
    assert_eq!(
        no_audio_layout.screen_audio_toggle_rect, None,
        "Звук демки must be hidden when sharer has screen_audio_active == false"
    );

    // 2b. Once sharer publishes screen audio, "Звук демки" button appears.
    if let Some(call) = snap.active_call.as_mut() {
        for p in &mut call.participants {
            if p.screen_sharing {
                p.screen_audio_active = true;
            }
        }
    }
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 4_000_000);
    let surv_layout = ui.call().layout().clone();
    let audio_btn = surv_layout
        .screen_audio_toggle_rect
        .expect("Survival LIVE card must expose screen audio toggle when screen_audio_active");

    // Tapping "Звук демки" emits SetScreenShareAudioOverride(true) and does NOT enter fullscreen.
    tap_rect(&mut ui, audio_btn, 2.0, 10_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(
        out.commands
            .contains(&CoreCommand::SetScreenShareAudioOverride(true)),
        "expected SetScreenShareAudioOverride(true), got: {:?}",
        out.commands
    );
    assert!(
        !ui.call().is_fullscreen(),
        "tapping screen audio button must not enter fullscreen"
    );

    // 3. Other Survival video statuses render expected labels.
    snap.survival_video_status = SurvivalVideoStatus::SingleWebcam(Uuid::new_v4());
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 50_000_000);
    assert_eq!(
        ui.call().layout().survival_video_status_label.as_deref(),
        Some("1 вебка")
    );

    snap.survival_video_status = SurvivalVideoStatus::SuspendedForVoice;
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 60_000_000);
    assert_eq!(
        ui.call().layout().survival_video_status_label.as_deref(),
        Some("Видео на паузе ради голоса")
    );

    // 4. Open CallMore bottom sheet and tap quick network mode selector -> SetNetworkModePreference.
    let more_rect = ui.call().layout().dock_more_rect;
    tap_rect(&mut ui, more_rect, 2.0, 70_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 100_000_000);
    let normal_btn = ui
        .call()
        .layout()
        .sheet_network_normal_rect
        .expect("CallMore sheet must expose quick network mode selector");
    tap_rect(&mut ui, normal_btn, 2.0, 110_000_000);
    let (out, _) = render_frame(&mut ui, &snap, &[], (824, 1830), 140_000_000);
    assert!(
        out.commands
            .contains(&CoreCommand::SetNetworkModePreference(
                NetworkModePreference::Normal
            )),
        "expected SetNetworkModePreference(Normal) from call sheet, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_call_sheet_background_tap_does_not_dismiss_while_scrim_does() {
    let (mut snap, _chat_id, _me_id, _peer_id) = make_call_snapshot(false, false, false);
    snap.audio_outputs = vec![MediaDevice {
        id: "speaker".to_owned(),
        name: "Динамик".to_owned(),
        is_default: true,
    }];

    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 2_000_000);

    // 1. CallMore sheet: tap inside sheet background keeps it open; tap on scrim closes it.
    let more_rect = ui.call().layout().dock_more_rect;
    tap_rect(&mut ui, more_rect, 2.0, 10_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 40_000_000);
    assert!(ui.stack().has_interactive_overlay());
    let sr = ui
        .call()
        .layout()
        .sheet_rect
        .expect("CallMore sheet_rect must be set");

    let inside_bg = Rect::new(sr.x + 8.0, sr.y + 8.0, 4.0, 4.0);
    tap_rect(&mut ui, inside_bg, 2.0, 600_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 640_000_000);
    assert!(
        ui.stack().has_interactive_overlay(),
        "tapping empty background inside CallMore sheet must not dismiss it"
    );

    let scrim_rect = Rect::new(20.0, (sr.y * 0.5).max(10.0), 4.0, 4.0);
    tap_rect(&mut ui, scrim_rect, 2.0, 700_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 740_000_000);
    assert!(
        !ui.stack().has_interactive_overlay(),
        "tapping scrim outside CallMore sheet must dismiss it"
    );

    // 2. AudioOutputPicker sheet: tap inside sheet background keeps it open; tap on scrim closes it.
    let audio_rect = ui.call().layout().audio_output_rect;
    tap_rect(&mut ui, audio_rect, 2.0, 800_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 840_000_000);
    assert!(ui.stack().has_interactive_overlay());
    let audio_sr = ui
        .call()
        .layout()
        .sheet_rect
        .expect("AudioOutputPicker sheet_rect must be set");

    let audio_inside_bg = Rect::new(audio_sr.x + 8.0, audio_sr.y + 8.0, 4.0, 4.0);
    tap_rect(&mut ui, audio_inside_bg, 2.0, 1_400_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_440_000_000);
    assert!(
        ui.stack().has_interactive_overlay(),
        "tapping empty background inside AudioOutputPicker sheet must not dismiss it"
    );

    let audio_scrim = Rect::new(20.0, (audio_sr.y * 0.5).max(10.0), 4.0, 4.0);
    tap_rect(&mut ui, audio_scrim, 2.0, 1_500_000_000);
    let _ = render_frame(&mut ui, &snap, &[], (824, 1830), 1_540_000_000);
    assert!(
        !ui.stack().has_interactive_overlay(),
        "tapping scrim outside AudioOutputPicker sheet must dismiss it"
    );
}
