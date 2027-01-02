//! Unit & interaction tests for Task 17: call panel (adaptive grid, speaking
//! border, 0–200% local volume popover, video frame texture reuse), incoming DM
//! overlay, group call banner, in-focus PTT/Mute hotkeys, and Settings modal
//! (Profile + guest upgrade, Audio & Video, Notifications & Tray, Admin RBAC).

use std::sync::Arc;

use chrono::Utc;
use rudis_core::traits::{CallPipelineTelemetry, MediaDevice, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, CoreCommand, IncomingCallState, WsConnectionState,
};
use rudis_draw::{DrawCmd, DrawList, QuadKind, Rect, palette};
use rudis_media::DecodedRgba;
use rudis_proto::{
    AdminOverviewDto, AdminSettingsDto, AttachmentDto, AttachmentKind, CallKind,
    CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, ChatKind, ChatMemberRole,
    MessageDto, UserDto, UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, KeyCode, Modifiers, MouseButtonKind, SettingsTab, UiAction, UiApp, UiInputEvent,
    UiVideoFrame, VideoSlot, Viewport, is_visible_call_participant, route_ping_ms,
};
use uuid::Uuid;

fn test_viewport() -> Viewport {
    Viewport::new(1600, 960, 1.0)
}

fn render_once(app: &mut UiApp) -> DrawList {
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.0);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, test_viewport());
    list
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

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn base_snapshot(is_admin: bool, kind: UserKind) -> AppStateSnapshot {
    let now = Utc::now();
    let me_id = Uuid::from_u128(1);
    let group_id = Uuid::from_u128(10);
    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: me_id,
            username: if kind == UserKind::Registered {
                Some("sergey".to_string())
            } else {
                None
            },
            display_name: "Сергей".to_string(),
            kind,
            is_admin,
            disabled_at: None,
            created_at: now,
            last_seen_at: Some(now),
            avatar_hash: None,
        }),
        chats: vec![ChatSummaryView {
            id: group_id,
            kind: ChatKind::Group,
            title: "Игровая и код".to_string(),
            raw_title: Some("Игровая и код".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 3,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: Some(now),
            active_call_id: None,
        }],
        selected_chat_id: Some(group_id),
        audio_inputs: vec![MediaDevice {
            id: "mic-1".to_string(),
            name: "USB Mic".to_string(),
            is_default: true,
        }],
        audio_outputs: vec![MediaDevice {
            id: "out-1".to_string(),
            name: "Headphones".to_string(),
            is_default: true,
        }],
        cameras: vec![MediaDevice {
            id: "cam-1".to_string(),
            name: "C920 Webcam".to_string(),
            is_default: true,
        }],
        ..AppStateSnapshot::default()
    }
}

#[test]
fn call_grid_layout_speaking_border_and_volume_popover() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    let me_id = Uuid::from_u128(1);
    let oleg_id = Uuid::from_u128(2);
    let alex_id = Uuid::from_u128(3);
    let group_id = Uuid::from_u128(10);

    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(14),
        jitter_ms: Some(3),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(99),
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: alex_id,
                display_name: "Алексей".to_string(),
                state: CallParticipantState::Joined,
                muted: true,
                deafened: false,
                camera_on: false,
                speaking: true, // muted -> must NOT show speaking border
                local_volume: 0.8,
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(oleg_id),
        version: 1,
        width: 8,
        height: 4,
        premul_rgba: Arc::from(vec![128u8; 8 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });

    let list = render_once(&mut app);
    let layout = app.call_panel().call_layout().clone();
    assert_eq!(layout.tile_rects.len(), 3);
    // Speaking border for Олег uses palette::SUCCESS.
    let success_arr = [
        palette::SUCCESS.r,
        palette::SUCCESS.g,
        palette::SUCCESS.b,
        palette::SUCCESS.a,
    ];
    assert!(
        list.quads().iter().any(|q| {
            q.kind() == QuadKind::Rounded && q.params[5] > 0.0 && q.color == success_arr
        })
    );
    // Video frame drawn via DrawList::image with a TextureId.
    let img_quads: Vec<_> = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Image)
        .collect();
    assert!(!img_quads.is_empty(), "expected video frame image quad");

    // Click Олег's volume pill -> opens popover.
    let (_, vol_rect) = layout
        .volume_btn_rects
        .iter()
        .find(|(uid, _)| *uid == oleg_id)
        .copied()
        .expect("oleg volume button");
    let (vx, vy) = rect_center(vol_rect);
    let _ = click_at(&mut app, vx, vy);
    assert!(app.call_panel().volume_popover.is_some());

    // Re-render to compute popover slider rect, then click 75% across slider -> ~1.5 (150%).
    let _ = render_once(&mut app);
    let slider = app
        .call_panel()
        .call_layout()
        .popover_slider_rect
        .expect("volume slider rect");
    let target_x = slider.x + slider.w * 0.75;
    let target_y = slider.y + slider.h * 0.5;
    let actions = click_at(&mut app, target_x, target_y);
    let vol_cmd = actions.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::SetPeerVolume { user_id, gain }) => Some((*user_id, *gain)),
        _ => None,
    });
    let (uid, gain) = vol_cmd.expect("SetPeerVolume command");
    assert_eq!(uid, oleg_id);
    assert!((gain - 1.5).abs() <= 0.02, "expected ~1.5 gain, got {gain}");

    // Collapse button collapses the call panel and closes the popover.
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(app.call_panel().volume_popover.is_none());
    let collapse = app.call_panel().call_layout().collapse_btn_rect;
    let (cx, cy) = rect_center(collapse);
    let _ = click_at(&mut app, cx, cy);
    assert!(app.call_panel().collapsed);
}

#[test]
fn incoming_dm_overlay_and_group_banner_actions() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    let group_id = Uuid::from_u128(10);
    let group_call_id = Uuid::from_u128(500);
    let dm_call_id = Uuid::from_u128(600);

    snap.active_calls_by_chat.insert(
        group_id,
        CallSummaryDto {
            id: group_call_id,
            chat_id: group_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: Uuid::from_u128(2),
            started_at: Utc::now(),
            participants: vec![CallParticipantDto {
                user_id: Uuid::from_u128(2),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(Utc::now()),
            }],
        },
    );
    snap.incoming_call = Some(IncomingCallState {
        call_id: dm_call_id,
        chat_id: Uuid::from_u128(22),
        caller_id: Uuid::from_u128(4),
        caller_name: "Макс".to_string(),
        with_video: true,
        received_at: Utc::now(),
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. Incoming DM overlay actions: Accept audio, Accept video, Decline.
    let inc = app.call_panel().incoming_layout().clone();
    let (ax, ay) = rect_center(inc.accept_audio_rect);
    let acts = click_at(&mut app, ax, ay);
    assert!(acts.contains(&UiAction::Core(CoreCommand::AcceptCall {
        call_id: dm_call_id,
        with_video: false,
    })));

    let (vx, vy) = rect_center(inc.accept_video_rect);
    let acts = click_at(&mut app, vx, vy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::AcceptCall {
        call_id: dm_call_id,
        with_video: true,
    })));

    let (dx, dy) = rect_center(inc.decline_rect);
    let acts = click_at(&mut app, dx, dy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::DeclineCall {
        call_id: dm_call_id,
    })));

    // 2. Group banner join actions (with and without video).
    let ban = app.call_panel().banner_layout().clone();
    let (jx, jy) = rect_center(ban.join_audio_rect);
    let acts = click_at(&mut app, jx, jy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::JoinCall {
        call_id: group_call_id,
        with_video: false,
    })));

    let (jvx, jvy) = rect_center(ban.join_video_rect);
    let acts = click_at(&mut app, jvx, jvy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::JoinCall {
        call_id: group_call_id,
        with_video: true,
    })));

    // Negative case: when livekit_degraded == true, Join and Accept are blocked,
    // while Decline remains allowed.
    let mut degraded = snap;
    degraded.livekit_degraded = true;
    app.apply_snapshot(degraded);
    let _ = render_once(&mut app);
    let acts = click_at(&mut app, ax, ay);
    assert!(
        acts.is_empty(),
        "Accept must be disabled when livekit_degraded"
    );
    let acts = click_at(&mut app, jx, jy);
    assert!(
        acts.is_empty(),
        "Join must be disabled when livekit_degraded"
    );
    let acts = click_at(&mut app, dx, dy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::DeclineCall {
        call_id: dm_call_id,
    })));
}

#[test]
fn in_focus_ptt_and_mute_hotkey_commands() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.ptt_key = "KeyV".to_string();
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(99),
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    // 1. KeyDown V -> SetPttActive(true); repeated KeyDown V -> suppressed.
    let a1 = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(a1, vec![UiAction::Core(CoreCommand::SetPttActive(true))]);
    let a_repeat = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(a_repeat.is_empty(), "repeated KeyDown must not re-emit PTT");
    let a2 = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(a2, vec![UiAction::Core(CoreCommand::SetPttActive(false))]);

    // 2. Mute hotkey M toggles mute; repeat suppressed until KeyUp.
    let m1 = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(m1, vec![UiAction::Core(CoreCommand::SetMuted(true))]);
    let m_rep = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(m_rep.is_empty(), "repeated KeyDown M must be suppressed");
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });

    // 3. Negative case: when composer TextInput has focus, V and M do NOT fire hotkeys.
    app.chat_feed_mut().composer.set_focused(true);
    let blocked_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(
        !blocked_v
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::SetPttActive(_)))),
        "PTT must not fire while typing in composer"
    );
    let blocked_m = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(
        !blocked_m
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::SetMuted(_)))),
        "Mute hotkey must not fire while typing in composer"
    );

    // 4. Negative case: losing window focus releases held PTT and blocks hotkeys.
    app.chat_feed_mut().composer.set_focused(false);
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    let blur = app.handle_event(UiInputEvent::FocusChanged(false));
    assert!(blur.contains(&UiAction::Core(CoreCommand::SetWindowFocused(false))));
    assert!(blur.contains(&UiAction::Core(CoreCommand::SetPttActive(false))));
    let unfocused_m = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(
        unfocused_m.is_empty(),
        "hotkeys must not fire when unfocused"
    );
}

#[test]
fn settings_profile_guest_upgrade_form() {
    let snap = base_snapshot(false, UserKind::Guest);
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap);
    let _ = render_once(&mut app);

    let layout = app.settings_modal().layout().clone();
    let submit = layout
        .upgrade_submit_rect
        .expect("guest upgrade submit button");
    assert!(
        layout.upgrade_confirm_password_rect.is_some(),
        "confirm password input must be laid out for Guest"
    );

    // Negative case 1: empty username / short password must not emit UpgradeGuest.
    let (sx, sy) = rect_center(submit);
    let acts = click_at(&mut app, sx, sy);
    assert!(acts.is_empty());
    assert!(app.settings_modal().upgrade_error.is_some());

    // Negative case 2: missing or mismatched confirm password must not emit UpgradeGuest.
    app.settings_modal_mut()
        .upgrade_username
        .set_value("maks_new");
    app.settings_modal_mut()
        .upgrade_password
        .set_value("strongpass123");
    app.settings_modal_mut()
        .upgrade_display_name
        .set_value("Максим");
    let acts = click_at(&mut app, sx, sy);
    assert!(
        acts.is_empty(),
        "empty confirm password must not emit UpgradeGuest"
    );
    assert_eq!(
        app.settings_modal().upgrade_error.as_deref(),
        Some("Пароли не совпадают")
    );

    app.settings_modal_mut()
        .upgrade_confirm_password
        .set_value("wrongpass999");
    let acts = click_at(&mut app, sx, sy);
    assert!(
        acts.is_empty(),
        "mismatched confirm password must not emit UpgradeGuest"
    );
    assert_eq!(
        app.settings_modal().upgrade_error.as_deref(),
        Some("Пароли не совпадают")
    );

    // Positive case: matching confirm password emits CoreCommand::UpgradeGuest.
    app.settings_modal_mut()
        .upgrade_confirm_password
        .set_value("strongpass123");
    let acts = click_at(&mut app, sx, sy);
    assert_eq!(
        acts,
        vec![UiAction::Core(CoreCommand::UpgradeGuest {
            username: "maks_new".to_string(),
            password: "strongpass123".to_string(),
            display_name: Some("Максим".to_string()),
        })]
    );
    assert!(app.settings_modal().upgrade_error.is_none());

    // Transition to Registered clears all upgrade fields, hides form, and shows success banner.
    let reg_snap = base_snapshot(false, UserKind::Registered);
    app.apply_snapshot(reg_snap);
    let _ = render_once(&mut app);
    let modal = app.settings_modal();
    assert!(modal.layout().upgrade_submit_rect.is_none());
    assert!(modal.layout().upgrade_confirm_password_rect.is_none());
    assert!(modal.upgrade_username.value().is_empty());
    assert!(modal.upgrade_password.value().is_empty());
    assert!(modal.upgrade_confirm_password.value().is_empty());
    assert!(modal.upgrade_display_name.value().is_empty());
    assert!(modal.upgrade_error.is_none());
    assert_eq!(
        modal.upgrade_success.as_deref(),
        Some("Аккаунт зарегистрирован")
    );
}

#[test]
fn settings_audio_video_vad_ptt_controls() {
    let snap = base_snapshot(false, UserKind::Registered);
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let init = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    assert!(init.contains(&UiAction::Core(CoreCommand::RefreshDevices)));
    let _ = render_once(&mut app);

    let layout = app.settings_modal().layout().clone();
    // 1. Clicking VAD slider emits SetVadThreshold AND synced UpdateClientSettings.
    let slider = layout.vad_slider_rect.expect("vad slider");
    let (vx, vy) = rect_center(slider);
    let acts = click_at(&mut app, vx, vy);
    let vad_val = acts.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::SetVadThreshold(db)) => Some(*db),
        _ => None,
    });
    let db = vad_val.expect("SetVadThreshold");
    assert!(
        (-40.0..=-30.0).contains(&db),
        "mid slider should be ~-35 dB, got {db}"
    );
    let synced = acts.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
        _ => None,
    });
    let s_view = synced.expect("UpdateClientSettings");
    assert_eq!(s_view.vad_threshold, db);
    assert_eq!(s_view.voice_mode, VoiceMode::Vad { threshold_db: db });

    // 2. Switching to PTT mode emits SetVoiceMode(PushToTalk).
    let (px, py) = rect_center(layout.ptt_mode_rect.expect("ptt mode btn"));
    let acts = click_at(&mut app, px, py);
    assert!(acts.contains(&UiAction::Core(CoreCommand::SetVoiceMode(
        VoiceMode::PushToTalk { active: false }
    ))));

    // 3. Mic test & camera preview toggle commands.
    let (mx, my) = rect_center(layout.mic_test_rect.expect("mic test btn"));
    let acts = click_at(&mut app, mx, my);
    assert!(acts.contains(&UiAction::Core(CoreCommand::SetMicTest(true))));

    let (cx, cy) = rect_center(layout.camera_preview_rect.expect("camera preview btn"));
    let acts = click_at(&mut app, cx, cy);
    assert!(acts.contains(&UiAction::Core(CoreCommand::SetCameraPreview(true))));

    // 4. Negative case: when device lists are empty, mic test / camera preview cannot start.
    let mut empty_snap = snap;
    empty_snap.audio_inputs.clear();
    empty_snap.audio_outputs.clear();
    empty_snap.cameras.clear();
    app.apply_snapshot(empty_snap);
    let _ = render_once(&mut app);
    let empty_layout = app.settings_modal().layout().clone();
    let (mx, my) = rect_center(empty_layout.mic_test_rect.expect("mic test btn"));
    assert!(click_at(&mut app, mx, my).is_empty());
    let (cx, cy) = rect_center(empty_layout.camera_preview_rect.expect("cam btn"));
    assert!(click_at(&mut app, cx, cy).is_empty());
}

#[test]
fn settings_admin_tab_hidden_for_non_admin_and_visible_for_admin() {
    // 1. Non-admin: Admin tab must NOT appear in nav_tabs and select_tab(Admin) must be refused.
    let non_admin = base_snapshot(false, UserKind::Registered);
    let mut app = UiApp::new();
    app.apply_snapshot(non_admin.clone());
    let init = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Admin, &non_admin);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Profile);
    assert!(
        !init
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminLoadOverview)))
    );
    let _ = render_once(&mut app);
    assert!(
        !app.settings_modal()
            .layout()
            .nav_tabs
            .iter()
            .any(|(t, _)| *t == SettingsTab::Admin),
        "Admin tab must be completely hidden for non-admin"
    );

    // 2. Admin: Admin tab IS visible, clickable, and emits admin commands.
    let mut admin_snap = base_snapshot(true, UserKind::Registered);
    let now = Utc::now();
    admin_snap.admin_overview = Some(AdminOverviewDto {
        settings: AdminSettingsDto {
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            updated_at: now,
        },
        static_invite_code: "RUDIS-SECRET".to_string(),
        total_users: 4,
        active_users: 4,
        online_users: 2,
        active_calls: 1,
        storage_bytes: 1024 * 1024,
    });
    app.apply_snapshot(admin_snap.clone());
    let _ = render_once(&mut app);
    let admin_tab_rect = app
        .settings_modal()
        .layout()
        .nav_tabs
        .iter()
        .find(|(t, _)| *t == SettingsTab::Admin)
        .map(|(_, r)| *r)
        .expect("Admin tab must be visible for admin");
    let (tx, ty) = rect_center(admin_tab_rect);
    let acts = click_at(&mut app, tx, ty);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Admin);
    assert!(acts.contains(&UiAction::Core(CoreCommand::AdminLoadOverview)));

    let _ = render_once(&mut app);
    let copy_r = app
        .settings_modal()
        .layout()
        .admin_copy_static_rect
        .expect("copy static invite button");
    let (cx, cy) = rect_center(copy_r);
    let acts = click_at(&mut app, cx, cy);
    assert!(acts.contains(&UiAction::CopyToClipboard("RUDIS-SECRET".to_string())));

    // 3. Losing is_admin while modal is open immediately kicks user off Admin tab.
    let mut demoted = admin_snap;
    if let Some(me) = demoted.me.as_mut() {
        me.is_admin = false;
    }
    app.apply_snapshot(demoted);
    assert_eq!(
        app.settings_modal().active_tab(),
        SettingsTab::Profile,
        "losing is_admin must immediately leave Admin tab"
    );
}

#[test]
fn video_frame_reuses_texture_id_and_degraded_no_camera_states() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.cameras.clear();
    snap.livekit_degraded = true;
    let oleg_id = Uuid::from_u128(2);
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(77),
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![CallParticipantView {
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
            rtt_ms: None,
            vad_threshold_db: None,
            mic_gain: None,
        }],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap);

    // Frame v1 uploads once and allocates one TextureId.
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(oleg_id),
        version: 1,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![200u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    let list1 = render_once(&mut app);
    let tid1 = app
        .video_textures()
        .texture_id(VideoSlot::Remote(oleg_id))
        .expect("allocated TextureId");
    let uploads1 = list1
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(u) if u.tex == tid1))
        .count();
    assert_eq!(uploads1, 1);

    // Re-rendering same version emits ZERO redundant texture uploads.
    let list2 = render_once(&mut app);
    let uploads2 = list2
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(u) if u.tex == tid1))
        .count();
    assert_eq!(uploads2, 0);

    // Frame v2 reuses the exact same TextureId and uploads once.
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(oleg_id),
        version: 2,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![50u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    let list3 = render_once(&mut app);
    assert_eq!(
        app.video_textures().texture_id(VideoSlot::Remote(oleg_id)),
        Some(tid1)
    );
    let uploads3 = list3
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(u) if u.tex == tid1))
        .count();
    assert_eq!(uploads3, 1);

    // Camera toggle button in active call is disabled when no cameras are present.
    let cam_btn = app
        .call_panel()
        .call_layout()
        .camera_btn_rect
        .expect("camera button rect");
    let (cx, cy) = rect_center(cam_btn);
    let acts = click_at(&mut app, cx, cy);
    assert!(
        acts.is_empty(),
        "camera toggle must be disabled when cameras list is empty"
    );
}

#[test]
fn held_ptt_and_mute_keys_release_on_key_up_while_modal_is_open() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.ptt_key = "KeyV".to_string();
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(101),
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. KeyDown V -> open Settings modal -> KeyUp V must still release PTT.
    let down_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        down_v,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );

    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    assert!(app.settings_modal().is_open());

    let up_v = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        up_v,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))],
        "KeyUp of held PTT key must emit SetPttActive(false) even when Settings modal is open"
    );

    // Close Settings modal (Escape) and verify next KeyDown V works (not suppressed as repeat).
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(!app.settings_modal().is_open());

    let down_v_again = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        down_v_again,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))],
        "subsequent KeyDown V after closing Settings must activate PTT again"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });

    // 2. KeyDown M -> open Settings modal -> KeyUp M must clear mute_key_held.
    let down_m = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(down_m, vec![UiAction::Core(CoreCommand::SetMuted(true))]);

    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap);
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(!app.settings_modal().is_open());

    let down_m_again = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        down_m_again,
        vec![UiAction::Core(CoreCommand::SetMuted(true))],
        "subsequent KeyDown M after closing Settings must not be suppressed as repeat"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: None,
    });

    // 3. KeyDown V -> open Search modal -> KeyUp V releases PTT.
    let down_v_search = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        down_v_search,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );
    app.members_search_mut().open_search();
    assert!(app.members_search().has_open_modal());

    let up_v_search = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        up_v_search,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))],
        "KeyUp of held PTT key must release PTT even when Search modal is open"
    );

    // 4. KeyDown V -> open Settings modal -> FocusChanged(false) releases PTT.
    app.members_search_mut().close_modal();
    let down_v_blur = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        down_v_blur,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    let blur = app.handle_event(UiInputEvent::FocusChanged(false));
    assert!(blur.contains(&UiAction::Core(CoreCommand::SetWindowFocused(false))));
    assert!(blur.contains(&UiAction::Core(CoreCommand::SetPttActive(false))));
}

#[test]
fn video_textures_and_frames_reclaimed_on_call_exit_and_participant_leave() {
    let oleg_id = Uuid::from_u128(201);
    let anna_id = Uuid::from_u128(202);
    let ivan_id = Uuid::from_u128(203);
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(300),
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: anna_id,
                display_name: "Анна".to_string(),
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: ivan_id,
                display_name: "Иван".to_string(),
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(oleg_id),
        version: 1,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![180u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(anna_id),
        version: 1,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![120u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(ivan_id),
        version: 1,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![90u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    let _ = render_once(&mut app);
    let tid_oleg = app
        .video_textures()
        .texture_id(VideoSlot::Remote(oleg_id))
        .expect("Oleg texture allocated");
    let tid_anna = app
        .video_textures()
        .texture_id(VideoSlot::Remote(anna_id))
        .expect("Anna texture allocated");
    let tid_ivan = app
        .video_textures()
        .texture_id(VideoSlot::Remote(ivan_id))
        .expect("Ivan texture allocated");

    // 1. Oleg transitions to CallParticipantState::Left (remains in participants)
    //    -> Oleg's frame and GPU texture are freed, Anna's and Ivan's stay.
    let mut snap_after_leave = snap.clone();
    if let Some(call) = snap_after_leave.active_call.as_mut()
        && let Some(oleg) = call.participants.iter_mut().find(|p| p.user_id == oleg_id)
    {
        oleg.state = CallParticipantState::Left;
    }
    app.apply_snapshot(snap_after_leave.clone());
    assert!(app.video_frame(VideoSlot::Remote(oleg_id)).is_none());
    assert!(app.video_frame(VideoSlot::Remote(anna_id)).is_some());
    assert!(app.video_frame(VideoSlot::Remote(ivan_id)).is_some());

    let list_after_leave = render_once(&mut app);
    assert!(
        list_after_leave
            .cmds()
            .contains(&DrawCmd::FreeTexture(tid_oleg)),
        "leaving participant texture must be freed via DrawCmd::FreeTexture"
    );
    assert!(
        !list_after_leave
            .cmds()
            .contains(&DrawCmd::FreeTexture(tid_anna))
    );
    assert!(
        !list_after_leave
            .cmds()
            .contains(&DrawCmd::FreeTexture(tid_ivan))
    );
    assert!(
        app.video_textures()
            .texture_id(VideoSlot::Remote(oleg_id))
            .is_none()
    );
    assert_eq!(
        app.video_textures().texture_id(VideoSlot::Remote(anna_id)),
        Some(tid_anna)
    );
    assert_eq!(
        app.video_textures().texture_id(VideoSlot::Remote(ivan_id)),
        Some(tid_ivan)
    );

    // 2. Anna turns camera off while remaining Joined -> Anna's frame and GPU texture are freed.
    let mut snap_after_cam_off = snap_after_leave;
    if let Some(call) = snap_after_cam_off.active_call.as_mut()
        && let Some(anna) = call.participants.iter_mut().find(|p| p.user_id == anna_id)
    {
        anna.camera_on = false;
    }
    app.apply_snapshot(snap_after_cam_off);
    assert!(app.video_frame(VideoSlot::Remote(anna_id)).is_none());
    assert!(app.video_frame(VideoSlot::Remote(ivan_id)).is_some());

    let list_after_cam_off = render_once(&mut app);
    assert!(
        list_after_cam_off
            .cmds()
            .contains(&DrawCmd::FreeTexture(tid_anna)),
        "camera-off participant texture must be freed via DrawCmd::FreeTexture"
    );
    assert!(
        !list_after_cam_off
            .cmds()
            .contains(&DrawCmd::FreeTexture(tid_ivan))
    );
    assert!(
        app.video_textures()
            .texture_id(VideoSlot::Remote(anna_id))
            .is_none()
    );
    assert_eq!(
        app.video_textures().texture_id(VideoSlot::Remote(ivan_id)),
        Some(tid_ivan)
    );

    // 3. Call ends -> remaining video frames and GPU textures are freed.
    let mut snap_ended = snap;
    snap_ended.active_call = None;
    snap_ended.camera_preview_active = false;
    app.apply_snapshot(snap_ended);
    assert!(app.video_frame(VideoSlot::Remote(ivan_id)).is_none());

    let list_ended = render_once(&mut app);
    assert!(
        list_ended.cmds().contains(&DrawCmd::FreeTexture(tid_ivan)),
        "ending call must emit DrawCmd::FreeTexture for remaining video textures"
    );
    assert!(
        app.video_textures()
            .texture_id(VideoSlot::Remote(ivan_id))
            .is_none()
    );
}

#[test]
fn logout_clears_modals_sensitive_fields_chat_feed_and_frees_textures() {
    let att_id = Uuid::from_u128(501);
    let chat_id = Uuid::from_u128(10);
    let me_id = Uuid::from_u128(1);
    let now = Utc::now();

    let mut snap = base_snapshot(false, UserKind::Guest);
    snap.mic_test_active = true;
    snap.camera_preview_active = true;
    snap.messages = vec![MessageDto {
        id: Uuid::from_u128(500),
        chat_id,
        seq: 1,
        sender_id: me_id,
        client_msg_id: Uuid::from_u128(502),
        reply_to_id: None,
        body: "photo".to_string(),
        attachments: vec![AttachmentDto {
            id: att_id,
            chat_id,
            uploader_id: me_id,
            kind: AttachmentKind::Image,
            original_filename: "pic.png".to_string(),
            mime_type: "image/png".to_string(),
            size_bytes: 64,
            width: Some(4),
            height: Some(4),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: now,
        }],
        reactions: vec![],
        created_at: now,
        edited_at: None,
        deleted_at: None,
    }];
    snap.decoded_images.insert(
        att_id,
        Arc::new(DecodedRgba {
            w: 4,
            h: 4,
            has_alpha: true,
            rgba: vec![255u8; 4 * 4 * 4],
            frames: Vec::new(),
        }),
    );

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: 1,
        width: 4,
        height: 4,
        premul_rgba: Arc::from(vec![200u8; 4 * 4 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });

    // Populate chat feed composer/reply/edit and open Settings modal with guest upgrade credentials.
    app.chat_feed_mut().composer.set_value("draft message");
    app.chat_feed_mut().reply_to = Some(Uuid::from_u128(500));
    app.chat_feed_mut().editing_message_id = Some(Uuid::from_u128(500));
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap);
    app.settings_modal_mut()
        .upgrade_username
        .set_value("guest_next");
    app.settings_modal_mut()
        .upgrade_password
        .set_value("secret-pass-123");

    // Render once so chat_feed uploads the decoded image texture and settings_modal computes layout.
    let list_before = render_once(&mut app);
    let uploaded_textures: Vec<_> = list_before
        .cmds()
        .iter()
        .filter_map(|c| match c {
            DrawCmd::UploadTexture(u) => Some(u.tex),
            _ => None,
        })
        .collect();
    assert!(
        !uploaded_textures.is_empty(),
        "expected decoded attachment texture to be uploaded"
    );

    // Clicking Logout in Profile tab closes modal, stops mic/camera tests, clears fields, emits Logout.
    let logout_rect = app
        .settings_modal()
        .layout()
        .profile_logout_rect
        .expect("logout button rect");
    let (lx, ly) = rect_center(logout_rect);
    let logout_actions = click_at(&mut app, lx, ly);
    assert!(logout_actions.contains(&UiAction::Core(CoreCommand::SetMicTest(false))));
    assert!(logout_actions.contains(&UiAction::Core(CoreCommand::SetCameraPreview(false))));
    assert!(logout_actions.contains(&UiAction::Core(CoreCommand::Logout)));
    assert!(!app.settings_modal().is_open());
    assert!(app.settings_modal().upgrade_username.value().is_empty());
    assert!(app.settings_modal().upgrade_password.value().is_empty());

    // Open members_search modal before LoggedOut snapshot arrives to verify snapshot reset closes it too.
    app.members_search_mut().open_search();
    assert!(app.members_search().has_open_modal());

    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    });
    assert!(!app.members_search().has_open_modal());
    assert!(app.chat_feed().composer.value().is_empty());
    assert!(app.chat_feed().reply_to.is_none());
    assert!(app.chat_feed().editing_message_id.is_none());

    // Next render on LoggedOut screen frees all chat_feed textures.
    let list_after_logout = render_once(&mut app);
    for tex in uploaded_textures {
        assert!(
            list_after_logout
                .cmds()
                .contains(&DrawCmd::FreeTexture(tex)),
            "expected DrawCmd::FreeTexture({tex:?}) after logout"
        );
    }
}

#[test]
fn admin_users_scroll_uses_positive_delta_for_scroll_down() {
    let now = Utc::now();
    let mut snap = base_snapshot(true, UserKind::Registered);
    snap.admin_users = (0..30)
        .map(|i| UserDto {
            id: Uuid::from_u128(1000 + i),
            username: Some(format!("user_{i}")),
            display_name: format!("Пользователь {i}"),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: now,
            last_seen_at: Some(now),
            avatar_hash: None,
        })
        .collect();

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Admin, &snap);
    let _ = render_once(&mut app);

    let vp_rect = app
        .settings_modal()
        .layout()
        .admin_users_viewport_rect
        .expect("admin users viewport rect");
    let (cx, cy) = rect_center(vp_rect);

    assert_eq!(app.settings_modal().admin_users_scroll.offset_dp(1.0), 0.0);
    app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: 60.0,
        x_dp: cx,
        y_dp: cy,
    });
    assert!(
        app.has_active_animations(),
        "smooth wheel scroll must activate animation loop"
    );
    app.tick_animations(0.016);
    assert!(
        app.settings_modal().admin_users_scroll.offset_dp(1.0) > 0.0,
        "positive delta_y_dp must scroll admin_users_scroll downward"
    );
}

#[test]
fn settings_notifications_telemetry_toggle_emits_update() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.settings.telemetry_enabled = true;
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    let _ = render_once(&mut app);

    let sw_rect = app
        .settings_modal()
        .layout()
        .toggle_telemetry_rect
        .expect("telemetry toggle switch rect");
    let (sx, sy) = rect_center(sw_rect);
    let acts = click_at(&mut app, sx, sy);
    assert!(
        acts.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) if !s.telemetry_enabled
        )),
        "clicking telemetry switch must invert telemetry_enabled to false, got {acts:?}"
    );

    // Clicking the row label area with telemetry_enabled=false must invert it back to true.
    snap.settings.telemetry_enabled = false;
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);
    let row_rect = app
        .settings_modal()
        .layout()
        .toggle_telemetry_row_rect
        .expect("telemetry toggle row rect");
    let acts = click_at(&mut app, row_rect.x + 24.0, row_rect.y + 14.0);
    assert!(
        acts.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) if s.telemetry_enabled
        )),
        "clicking telemetry row must invert telemetry_enabled to true, got {acts:?}"
    );
}

#[test]
fn settings_metrics_tab_gating_and_period_refresh_commands() {
    // 1. Non-admin: Metrics tab IS visible and selectable WITHOUT emitting AdminLoadTelemetry.
    let non_admin = base_snapshot(false, UserKind::Registered);
    let mut app = UiApp::new();
    app.apply_snapshot(non_admin.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &non_admin);
    let acts = app
        .settings_modal_mut()
        .select_tab(SettingsTab::Metrics, &non_admin);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Metrics);
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminLoadTelemetry { .. }))),
        "non-admin opening Metrics must never emit AdminLoadTelemetry"
    );
    let _ = render_once(&mut app);
    assert!(
        app.settings_modal()
            .layout()
            .nav_tabs
            .iter()
            .any(|(t, _)| *t == SettingsTab::Metrics),
        "Metrics tab must be visible for non-admin"
    );
    assert!(
        app.settings_modal()
            .layout()
            .metrics_period_1h_rect
            .is_none(),
        "admin period buttons must be hidden for non-admin"
    );

    // 2. Admin: Metrics tab is visible right after Admin and emits AdminLoadTelemetry on open.
    let mut admin_snap = base_snapshot(true, UserKind::Registered);
    admin_snap.admin_telemetry_hours = 24;
    app.apply_snapshot(admin_snap.clone());
    let _ = app
        .settings_modal_mut()
        .select_tab(SettingsTab::Profile, &admin_snap);
    let _ = render_once(&mut app);
    let nav_tabs = app.settings_modal().layout().nav_tabs.clone();
    let admin_idx = nav_tabs
        .iter()
        .position(|(t, _)| *t == SettingsTab::Admin)
        .expect("Admin tab visible");
    let metrics_idx = nav_tabs
        .iter()
        .position(|(t, _)| *t == SettingsTab::Metrics)
        .expect("Metrics tab visible");
    assert_eq!(
        metrics_idx,
        admin_idx + 1,
        "Metrics tab must appear right after Admin"
    );

    let (mx, my) = rect_center(nav_tabs[metrics_idx].1);
    let acts = click_at(&mut app, mx, my);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Metrics);
    assert!(
        acts.contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 24,
        }))
    );

    // 3. Period buttons (1h / 24h / 7d) and Refresh emit AdminLoadTelemetry with expected hours.
    let _ = render_once(&mut app);
    let r_1h = app
        .settings_modal()
        .layout()
        .metrics_period_1h_rect
        .expect("1h button rect");
    let r_24h = app
        .settings_modal()
        .layout()
        .metrics_period_24h_rect
        .expect("24h button rect");
    let r_7d = app
        .settings_modal()
        .layout()
        .metrics_period_7d_rect
        .expect("7d button rect");
    let r_refresh = app
        .settings_modal()
        .layout()
        .metrics_refresh_rect
        .expect("refresh button rect");

    let (x, y) = rect_center(r_1h);
    assert!(
        click_at(&mut app, x, y).contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 1
        }))
    );
    let (x, y) = rect_center(r_24h);
    assert!(
        click_at(&mut app, x, y).contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 24
        }))
    );
    let (x, y) = rect_center(r_7d);
    assert!(
        click_at(&mut app, x, y).contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 168
        }))
    );

    admin_snap.admin_telemetry_hours = 168;
    app.apply_snapshot(admin_snap.clone());
    let _ = render_once(&mut app);
    let (x, y) = rect_center(r_refresh);
    assert!(
        click_at(&mut app, x, y).contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 168
        }))
    );

    // Refresh click must be ignored while a load is already in flight.
    admin_snap.admin_telemetry_loading = true;
    app.apply_snapshot(admin_snap.clone());
    let _ = render_once(&mut app);
    assert!(
        !click_at(&mut app, x, y).contains(&UiAction::Core(CoreCommand::AdminLoadTelemetry {
            hours: 168
        }))
    );
    admin_snap.admin_telemetry_loading = false;

    // 4. Losing is_admin while on Metrics keeps Metrics active (live client block), hiding admin buttons.
    let mut demoted = admin_snap;
    if let Some(me) = demoted.me.as_mut() {
        me.is_admin = false;
    }
    app.apply_snapshot(demoted);
    let _ = render_once(&mut app);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Metrics);
    assert!(
        app.settings_modal()
            .layout()
            .metrics_period_1h_rect
            .is_none()
    );
}

#[test]
fn settings_audio_dropdowns_include_system_row_and_emit_none() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.audio_inputs = vec![
        MediaDevice {
            id: "pulse:source:alsa_input.usb-Yeti".to_string(),
            name: "Yeti Stereo Microphone Mono".to_string(),
            is_default: true,
        },
        MediaDevice {
            id: "pulse:source:easyeffects_source".to_string(),
            name: "Easy Effects Source".to_string(),
            is_default: false,
        },
    ];
    snap.audio_outputs = vec![
        MediaDevice {
            id: "pulse:sink:alsa_output.pci-0000_01_00.1.hdmi-stereo".to_string(),
            name: "AD104 High Definition Audio Controller Digital Stereo (HDMI) [Mi Monitor]"
                .to_string(),
            is_default: true,
        },
        MediaDevice {
            id: "pulse:sink:easyeffects_sink".to_string(),
            name: "Easy Effects Sink".to_string(),
            is_default: false,
        },
    ];
    snap.settings.selected_audio_input = Some("pulse:source:easyeffects_source".to_string());
    snap.settings.selected_audio_output = None;

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    let _ = render_once(&mut app);

    // 1. Open input dropdown -> first row is "Система" (None), followed by the 2 sources.
    let r_in = app
        .settings_modal()
        .layout()
        .audio_in_rect
        .expect("audio_in_rect");
    let (ix, iy) = rect_center(r_in);
    let _ = click_at(&mut app, ix, iy);
    let _ = render_once(&mut app);

    let items = &app.settings_modal().layout().dropdown_items;
    assert_eq!(items.len(), 3, "expected Система + 2 input devices");
    assert_eq!(items[0].1, None, "first row must represent Система (None)");
    assert_eq!(
        items[1].1.as_deref(),
        Some("pulse:source:alsa_input.usb-Yeti")
    );
    assert_eq!(
        items[2].1.as_deref(),
        Some("pulse:source:easyeffects_source")
    );

    // Click "Система" -> emits SelectDevices with audio_in: None and unchanged audio_out.
    let (sx, sy) = rect_center(items[0].2);
    let actions = click_at(&mut app, sx, sy);
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::SelectDevices {
            audio_in: None,
            audio_out: None,
            camera: None,
        })),
        "selecting Система must send audio_in: None, got {actions:?}"
    );

    // 2. Open output dropdown -> select long HDMI device name.
    snap.settings.selected_audio_input = None;
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);
    let r_out = app
        .settings_modal()
        .layout()
        .audio_out_rect
        .expect("audio_out_rect");
    let (ox, oy) = rect_center(r_out);
    let _ = click_at(&mut app, ox, oy);
    let _ = render_once(&mut app);

    let out_items = &app.settings_modal().layout().dropdown_items;
    assert_eq!(out_items.len(), 3, "expected Система + 2 output devices");
    assert_eq!(out_items[0].1, None);
    let (lx, ly) = rect_center(out_items[1].2);
    let actions = click_at(&mut app, lx, ly);
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::SelectDevices {
            audio_in: None,
            audio_out: Some("pulse:sink:alsa_output.pci-0000_01_00.1.hdmi-stereo".to_string()),
            camera: None,
        })),
        "expected long HDMI sink selection, got {actions:?}"
    );
}

#[test]
fn call_panel_filters_left_and_declined_participants() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    let me_id = Uuid::from_u128(1);
    let joined_id = Uuid::from_u128(2);
    let ringing_id = Uuid::from_u128(3);
    let left_id = Uuid::from_u128(4);
    let declined_id = Uuid::from_u128(5);

    let make_p = |user_id, name: &str, state| CallParticipantView {
        user_id,
        display_name: name.to_string(),
        state,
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
        rtt_ms: Some(30),
        vad_threshold_db: None,
        mic_gain: None,
    };

    let p_left = make_p(left_id, "Ушедший", CallParticipantState::Left);
    let p_declined = make_p(declined_id, "Отклонил", CallParticipantState::Declined);
    assert!(!is_visible_call_participant(&p_left));
    assert!(!is_visible_call_participant(&p_declined));

    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(501),
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            make_p(me_id, "Сергей", CallParticipantState::Joined),
            make_p(joined_id, "Олег", CallParticipantState::Joined),
            make_p(ringing_id, "Анна", CallParticipantState::Ringing),
            p_left,
            p_declined,
        ],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    let layout = app.call_panel().call_layout();
    assert_eq!(layout.tile_rects.len(), 3);
    assert_eq!(layout.volume_btn_rects.len(), 3);
    assert!(
        layout
            .tile_rects
            .iter()
            .all(|(uid, _)| *uid != left_id && *uid != declined_id)
    );

    // Open context menu on Олег, then transition Олег to Left -> context menu auto-closes.
    let (_, oleg_tile) = layout
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == joined_id)
        .copied()
        .expect("oleg tile");
    let (ox, oy) = rect_center(oleg_tile);
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: ox,
        y_dp: oy,
        modifiers: Modifiers::default(),
    });
    assert!(app.call_panel().context_menu.is_some());

    if let Some(call) = snap.active_call.as_mut()
        && let Some(oleg) = call
            .participants
            .iter_mut()
            .find(|p| p.user_id == joined_id)
    {
        oleg.state = CallParticipantState::Left;
    }
    app.apply_snapshot(snap);
    assert!(
        app.call_panel().context_menu.is_none(),
        "context menu must close when participant transitions to Left"
    );
}

#[test]
fn call_panel_self_card_volume_emits_mic_gain() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    let me_id = Uuid::from_u128(1);
    let call_id = Uuid::from_u128(502);
    snap.settings.mic_gain = 1.25;
    snap.active_call = Some(ActiveCallState {
        call_id,
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![CallParticipantView {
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
            rtt_ms: Some(18),
            vad_threshold_db: Some(-36.0),
            mic_gain: Some(1.6),
        }],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    // 1. Click self volume pill -> open popover, then click 75% across slider -> emits SetMicGain, NOT SetPeerVolume.
    let (_, self_vol_btn) = app
        .call_panel()
        .call_layout()
        .volume_btn_rects
        .iter()
        .find(|(uid, _)| *uid == me_id)
        .copied()
        .expect("self volume button");
    let (vx, vy) = rect_center(self_vol_btn);
    let _ = click_at(&mut app, vx, vy);
    assert!(app.call_panel().volume_popover.is_some());
    let _ = render_once(&mut app);

    let slider = app
        .call_panel()
        .call_layout()
        .popover_slider_rect
        .expect("popover slider");
    let acts = click_at(
        &mut app,
        slider.x + slider.w * 0.75,
        slider.y + slider.h * 0.5,
    );
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::SetPeerVolume { .. }))),
        "self card volume popover must NEVER emit SetPeerVolume"
    );
    let gain = acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMicGain(g)) => Some(*g),
            _ => None,
        })
        .expect("expected SetMicGain command");
    assert!(
        (gain - 1.5).abs() <= 0.02,
        "expected ~1.5 mic gain, got {gain}"
    );
}

#[test]
fn settings_audio_mic_gain_and_master_output_sliders_emit_commands() {
    let snap = base_snapshot(false, UserKind::Registered);
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    let _ = render_once(&mut app);

    let layout = app.settings_modal().layout().clone();
    let mic_slider = layout.mic_gain_slider_rect.expect("mic gain slider");
    let out_slider = layout
        .master_output_slider_rect
        .expect("master output slider");

    // Drag mic gain slider to 75% (1.5).
    let mic_acts = click_at(
        &mut app,
        mic_slider.x + mic_slider.w * 0.75,
        mic_slider.y + mic_slider.h * 0.5,
    );
    let mic_gain = mic_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMicGain(g)) => Some(*g),
            _ => None,
        })
        .expect("SetMicGain from audio settings slider");
    assert!(
        (mic_gain - 1.5).abs() <= 0.02,
        "expected ~1.5, got {mic_gain}"
    );

    // Drag master output slider to 25% (0.5).
    let out_acts = click_at(
        &mut app,
        out_slider.x + out_slider.w * 0.25,
        out_slider.y + out_slider.h * 0.5,
    );
    let out_gain = out_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::SetMasterOutputVolume(g)) => Some(*g),
            _ => None,
        })
        .expect("SetMasterOutputVolume from audio settings slider");
    assert!(
        (out_gain - 0.5).abs() <= 0.02,
        "expected ~0.5, got {out_gain}"
    );
}

#[test]
fn settings_audio_ai_noise_suppression_toggle_emits_update_settings() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    assert!(snap.settings.ai_noise_suppression);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    let _ = render_once(&mut app);

    let sw = app
        .settings_modal()
        .layout()
        .toggle_ai_noise_suppression_rect
        .expect("ai noise suppression toggle rect");

    // 1. Click toggle when ON -> emits UpdateClientSettings(ai_noise_suppression = false).
    let off_acts = click_at(&mut app, sw.x + sw.w * 0.5, sw.y + sw.h * 0.5);
    let updated_off = off_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
            _ => None,
        })
        .expect("clicking ai_noise_suppression toggle must emit UpdateClientSettings");
    assert!(!updated_off.ai_noise_suppression);

    // 2. Apply updated snapshot and click again -> emits ai_noise_suppression = true.
    snap.settings = *updated_off;
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);
    let on_acts = click_at(&mut app, sw.x + sw.w * 0.5, sw.y + sw.h * 0.5);
    let updated_on = on_acts
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
            _ => None,
        })
        .expect("second click must emit UpdateClientSettings");
    assert!(updated_on.ai_noise_suppression);
}

#[test]
fn call_panel_right_click_context_menu_ping_volume_and_admin_controls() {
    assert_eq!(route_ping_ms(Some(24), Some(38)), Some(62));
    assert_eq!(route_ping_ms(Some(24), None), None);

    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let call_id = Uuid::from_u128(503);

    // 1. Non-admin right-clicks peer -> context menu opens, NO admin sliders.
    let mut non_admin = base_snapshot(false, UserKind::Registered);
    non_admin.connection_quality.rtt_ms = Some(25);
    non_admin.active_call = Some(ActiveCallState {
        call_id,
        chat_id: Uuid::from_u128(10),
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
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
                rtt_ms: Some(25),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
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
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(45),
                vad_threshold_db: Some(-40.0),
                mic_gain: Some(1.2),
            },
        ],
    });

    let mut app = UiApp::new();
    app.apply_snapshot(non_admin.clone());
    let _ = render_once(&mut app);

    let (_, peer_tile) = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == peer_id)
        .copied()
        .expect("peer tile");
    let (px, py) = rect_center(peer_tile);
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: px,
        y_dp: py,
        modifiers: Modifiers::default(),
    });
    let _ = render_once(&mut app);
    let menu_layout = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("context menu layout");
    assert!(menu_layout.volume_slider_rect.is_some());
    assert!(
        menu_layout.admin_vad_slider_rect.is_none(),
        "non-admin must NOT see admin remote mic sliders"
    );
    assert!(menu_layout.admin_mic_gain_slider_rect.is_none());

    // 2. Admin right-clicks self -> NO admin sliders; volume slider emits SetMicGain.
    let mut admin_snap = non_admin;
    if let Some(me) = admin_snap.me.as_mut() {
        me.is_admin = true;
    }
    app.apply_snapshot(admin_snap);
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    let _ = render_once(&mut app);

    let (_, self_tile) = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == me_id)
        .copied()
        .expect("self tile");
    let (sx, sy) = rect_center(self_tile);
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: sx,
        y_dp: sy,
        modifiers: Modifiers::default(),
    });
    let _ = render_once(&mut app);
    let self_menu = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("self context menu layout");
    assert!(self_menu.admin_vad_slider_rect.is_none());
    let self_vol_slider = self_menu.volume_slider_rect.expect("self vol slider");
    let self_acts = click_at(
        &mut app,
        self_vol_slider.x + self_vol_slider.w * 0.5,
        self_vol_slider.y + self_vol_slider.h * 0.5,
    );
    assert!(
        self_acts
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::SetMicGain(_))))
    );

    // 3. Admin right-clicks Joined peer -> admin sliders visible and emit AdminSetRemoteMic.
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: px,
        y_dp: py,
        modifiers: Modifiers::default(),
    });
    let _ = render_once(&mut app);
    let admin_menu = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("admin context menu layout");
    let vad_slider = admin_menu.admin_vad_slider_rect.expect("admin VAD slider");
    let gain_slider = admin_menu
        .admin_mic_gain_slider_rect
        .expect("admin mic gain slider");

    let vad_acts = click_at(
        &mut app,
        vad_slider.x + vad_slider.w * 0.5,
        vad_slider.y + vad_slider.h * 0.5,
    );
    assert!(vad_acts.iter().any(|a| matches!(
        a,
        UiAction::Core(CoreCommand::AdminSetRemoteMic {
            call_id: cid,
            target_user_id,
            vad_threshold_db: Some(db),
            mic_gain: None,
        }) if *cid == call_id && *target_user_id == peer_id && (-36.0..=-34.0).contains(db)
    )));

    let gain_acts = click_at(
        &mut app,
        gain_slider.x + gain_slider.w * 0.75,
        gain_slider.y + gain_slider.h * 0.5,
    );
    assert!(gain_acts.iter().any(|a| matches!(
        a,
        UiAction::Core(CoreCommand::AdminSetRemoteMic {
            call_id: cid,
            target_user_id,
            vad_threshold_db: None,
            mic_gain: Some(g),
        }) if *cid == call_id && *target_user_id == peer_id && (*g - 1.5).abs() <= 0.02
    )));
}

#[test]
fn settings_metrics_tab_renders_live_telemetry_for_non_admin_without_admin_rpc() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    snap.client_log_path = Some("/home/user/.local/share/rudis/logs/client.log".to_string());
    snap.call_pipeline_telemetry = CallPipelineTelemetry {
        audio_capture_ms: Some(10.2),
        audio_encode_ms: Some(3.4),
        network_rtt_ms: Some(24),
        video_decode_ms: Some(5.1),
        video_render_ms: Some(2.3),
        playout_underrun_events: 2,
        ..CallPipelineTelemetry::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let init = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Metrics, &snap);
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Metrics);
    assert!(
        !init
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminLoadTelemetry { .. })))
    );

    let list = render_once(&mut app);
    assert!(!list.quads().is_empty());
    assert!(
        app.settings_modal()
            .layout()
            .metrics_viewport_rect
            .is_some()
    );
    assert!(
        app.settings_modal()
            .layout()
            .metrics_period_1h_rect
            .is_none()
    );
}

#[test]
fn group_banner_counts_only_joined_participants_and_hides_inactive_calls() {
    let mut snap = base_snapshot(false, UserKind::Registered);
    let group_id = Uuid::from_u128(10);
    let call_id = Uuid::from_u128(601);
    let now = Utc::now();

    let mk_part = |id: u128, state| CallParticipantDto {
        user_id: Uuid::from_u128(id),
        state,
        muted: false,
        deafened: false,
        camera_on: false,
        joined_at: Some(now),
    };

    // 1. Active group call with 2 Joined + 1 Left + 1 Declined -> banner counts only 2 Joined.
    snap.active_calls_by_chat.insert(
        group_id,
        CallSummaryDto {
            id: call_id,
            chat_id: group_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: Uuid::from_u128(2),
            started_at: now,
            participants: vec![
                mk_part(2, CallParticipantState::Joined),
                mk_part(3, CallParticipantState::Joined),
                mk_part(4, CallParticipantState::Left),
                mk_part(5, CallParticipantState::Declined),
            ],
        },
    );
    let summary = rudis_ui::active_group_banner_summary(&snap)
        .expect("active group call with Joined participants must show banner");
    assert_eq!(
        rudis_ui::sidebar_voice::joined_participant_count(summary),
        2
    );
    assert_eq!(
        rudis_ui::call_panel::group_banner_label(summary),
        "Идёт групповой звонок · 2 участника"
    );

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);
    assert!(app.call_panel().banner_layout().banner_rect.h > 0.0);

    // 2. Only Left/Declined participants (0 Joined) -> banner must be hidden.
    if let Some(s) = snap.active_calls_by_chat.get_mut(&group_id) {
        s.participants = vec![
            mk_part(4, CallParticipantState::Left),
            mk_part(5, CallParticipantState::Declined),
        ];
    }
    assert!(rudis_ui::active_group_banner_summary(&snap).is_none());
    assert_eq!(
        app.call_panel().desired_top_height_dp(&snap, 800.0, 600.0),
        0.0
    );

    // 3. Ended or non-Group call -> banner must be hidden even if participants are Joined.
    if let Some(s) = snap.active_calls_by_chat.get_mut(&group_id) {
        s.status = CallStatus::Ended;
        s.participants = vec![mk_part(2, CallParticipantState::Joined)];
    }
    assert!(rudis_ui::active_group_banner_summary(&snap).is_none());

    if let Some(s) = snap.active_calls_by_chat.get_mut(&group_id) {
        s.kind = CallKind::Dm;
        s.status = CallStatus::Active;
    }
    assert!(rudis_ui::active_group_banner_summary(&snap).is_none());
}

#[test]
fn call_overlays_close_on_direct_call_switch_and_guard_admin_drag_release() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let call_a = Uuid::from_u128(610);
    let call_b = Uuid::from_u128(611);
    let call_c = Uuid::from_u128(612);
    let group_id = Uuid::from_u128(10);

    let make_call = |call_id, peer_state| ActiveCallState {
        call_id,
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: Utc::now(),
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
                rtt_ms: Some(15),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
            CallParticipantView {
                user_id: peer_id,
                display_name: "Олег".to_string(),
                state: peer_state,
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
                rtt_ms: Some(30),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
            },
        ],
    };

    let mut snap = base_snapshot(true, UserKind::Registered);
    snap.active_call = Some(make_call(call_a, CallParticipantState::Joined));

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // Open admin context menu on peer in call A.
    let (_, peer_tile) = app
        .call_panel()
        .call_layout()
        .tile_rects
        .iter()
        .find(|(uid, _)| *uid == peer_id)
        .copied()
        .expect("peer tile");
    let (px, py) = rect_center(peer_tile);
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Right,
        state: ElementState::Pressed,
        x_dp: px,
        y_dp: py,
        modifiers: Modifiers::default(),
    });
    let _ = render_once(&mut app);
    let menu_layout = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("context menu layout");
    let vad_slider = menu_layout.admin_vad_slider_rect.expect("admin vad slider");
    let gain_slider = menu_layout
        .admin_mic_gain_slider_rect
        .expect("admin mic gain slider");

    // 1a. Start dragging admin VAD slider, move (throttled draft), revoke admin -> release must NOT emit.
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: vad_slider.x + vad_slider.w * 0.25,
        y_dp: vad_slider.y + vad_slider.h * 0.5,
        modifiers: Modifiers::default(),
    });
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: vad_slider.x + vad_slider.w * 0.85,
        y_dp: vad_slider.y + vad_slider.h * 0.5,
    });
    if let Some(me) = snap.me.as_mut() {
        me.is_admin = false;
    }
    app.apply_snapshot(snap.clone());
    let release_acts = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: vad_slider.x + vad_slider.w * 0.85,
        y_dp: vad_slider.y + vad_slider.h * 0.5,
        modifiers: Modifiers::default(),
    });
    assert!(
        !release_acts
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminSetRemoteMic { .. }))),
        "revoked admin must not emit AdminSetRemoteMic on release"
    );
    assert!(
        app.call_panel()
            .context_menu
            .as_ref()
            .expect("context menu stays open")
            .dragging
            .is_none()
    );

    // 1b. Re-enable admin, drag mic gain, transition peer to Ringing -> FocusChanged(false) must NOT emit.
    if let Some(me) = snap.me.as_mut() {
        me.is_admin = true;
    }
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: gain_slider.x + gain_slider.w * 0.3,
        y_dp: gain_slider.y + gain_slider.h * 0.5,
        modifiers: Modifiers::default(),
    });
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: gain_slider.x + gain_slider.w * 0.9,
        y_dp: gain_slider.y + gain_slider.h * 0.5,
    });
    snap.active_call = Some(make_call(call_a, CallParticipantState::Ringing));
    app.apply_snapshot(snap.clone());
    let blur_acts = app.handle_event(UiInputEvent::FocusChanged(false));
    assert!(
        !blur_acts
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AdminSetRemoteMic { .. }))),
        "non-Joined target must not emit AdminSetRemoteMic on focus loss"
    );
    assert!(
        app.call_panel()
            .context_menu
            .as_ref()
            .expect("context menu")
            .dragging
            .is_none()
    );

    // 2a. Direct active_call switch call_a -> call_b with same peer_id closes context_menu.
    assert_eq!(
        app.call_panel()
            .context_menu
            .as_ref()
            .expect("menu open on call A")
            .call_id,
        call_a
    );
    snap.active_call = Some(make_call(call_b, CallParticipantState::Joined));
    app.apply_snapshot(snap.clone());
    assert!(
        app.call_panel().context_menu.is_none(),
        "context menu must close when active_call switches directly to another call_id"
    );

    // 2b. Direct active_call switch call_b -> call_c with same peer_id closes volume_popover.
    let _ = render_once(&mut app);
    let (_, vol_rect) = app
        .call_panel()
        .call_layout()
        .volume_btn_rects
        .iter()
        .find(|(uid, _)| *uid == peer_id)
        .copied()
        .expect("peer volume button");
    let (vx, vy) = rect_center(vol_rect);
    let _ = click_at(&mut app, vx, vy);
    assert_eq!(
        app.call_panel()
            .volume_popover
            .as_ref()
            .expect("popover open on call B")
            .call_id,
        call_b
    );
    snap.active_call = Some(make_call(call_c, CallParticipantState::Joined));
    app.apply_snapshot(snap);
    assert!(
        app.call_panel().volume_popover.is_none(),
        "volume popover must close when active_call switches directly to another call_id"
    );
}

#[test]
fn call_context_menu_absorbs_mouse_move_and_scroll_inside_menu_rect() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let group_id = Uuid::from_u128(10);
    let call_id = Uuid::from_u128(620);
    let now = Utc::now();

    let mut snap = base_snapshot(true, UserKind::Registered);
    snap.messages = (1..=40)
        .map(|seq| MessageDto {
            id: Uuid::from_u128(9000 + seq as u128),
            chat_id: group_id,
            seq,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(9500 + seq as u128),
            reply_to_id: None,
            body: format!("Сообщение #{seq} для проверки прокрутки под контекстным меню"),
            attachments: vec![],
            reactions: vec![],
            created_at: now,
            edited_at: None,
            deleted_at: None,
        })
        .collect();
    snap.active_call = Some(ActiveCallState {
        call_id,
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: now,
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
                rtt_ms: Some(15),
                vad_threshold_db: Some(-42.0),
                mic_gain: Some(1.0),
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
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(35),
                vad_threshold_db: Some(-40.0),
                mic_gain: Some(1.1),
            },
        ],
    });

    // Use a compact height (520dp) so the 248dp admin context menu extends over chat_feed.
    let vp = Viewport::new(1000, 520, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let render_compact = |app: &mut UiApp| {
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        let mut list = DrawList::new();
        app.render(&mut list, &mut ts, &mut icons, vp);
    };
    render_compact(&mut app);

    let max_scroll = app.chat_feed().scroll.max_scroll_dp();
    assert!(
        max_scroll > 50.0,
        "expected scrollable chat feed, got max_scroll={max_scroll}"
    );
    let mid_scroll = max_scroll * 0.5;
    app.chat_feed_mut().scroll.jump_to(mid_scroll);

    // Open admin context menu anchored near bottom of call panel so it overlaps chat_feed.
    let panel_rect = app.call_panel().call_layout().panel_rect;
    app.call_panel_mut()
        .open_context_menu(peer_id, (panel_rect.x + 24.0, panel_rect.bottom() - 40.0));
    render_compact(&mut app);

    let menu_rect = app
        .call_panel()
        .call_layout()
        .context_menu_layout
        .clone()
        .expect("context menu layout")
        .menu_rect;
    let feed_rect = app.chat_feed().layout().feed_viewport_rect;
    let overlap_x = menu_rect.x + menu_rect.w * 0.5;
    let overlap_y = menu_rect.bottom() - 6.0;
    assert!(
        overlap_y >= feed_rect.y && overlap_y < feed_rect.bottom(),
        "expected context menu ({menu_rect:?}) to overlap chat feed ({feed_rect:?})"
    );
    assert!(
        app.call_panel()
            .context_menu
            .as_ref()
            .expect("menu")
            .dragging
            .is_none()
    );

    // 1. Scroll inside menu_rect (even over chat_feed) must be absorbed and NOT scroll chat_feed.
    let _ = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -40.0,
        x_dp: overlap_x,
        y_dp: overlap_y,
    });
    assert!(
        (app.chat_feed().scroll.target_dp() - mid_scroll).abs() < 0.01,
        "scroll inside context menu leaked to chat_feed"
    );

    // 2. MouseMove inside menu_rect must be absorbed and must not activate panel divider cursor.
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: app.sidebar_width_dp(),
        y_dp: feed_rect.bottom() - 20.0,
    });
    assert_eq!(app.desired_cursor(), rudis_ui::UiCursor::EwResize);

    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: overlap_x,
        y_dp: overlap_y,
    });
    render_compact(&mut app);
    assert_ne!(
        app.desired_cursor(),
        rudis_ui::UiCursor::EwResize,
        "MouseMove inside context menu must not keep divider resize hover"
    );

    // 3. Control check: Scroll in chat_feed outside menu_rect DOES scroll chat_feed.
    let outside_x = (menu_rect.right() + 40.0).min(feed_rect.right() - 20.0);
    let outside_y = feed_rect.bottom() - 20.0;
    let _ = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -40.0,
        x_dp: outside_x,
        y_dp: outside_y,
    });
    assert!(
        app.chat_feed().scroll.target_dp() < mid_scroll - 10.0,
        "scroll outside context menu should still scroll chat_feed"
    );
}
