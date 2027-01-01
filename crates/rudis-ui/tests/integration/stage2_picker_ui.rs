//! Stage 2 Task 13 UI tests: Vesktop-style `ScreenSharePickerModal` (Start & Update modes,
//! Wayland portal card, Linux echo warning policy, monitor app-audio gating, Escape priority).

use chrono::Utc;
use rudis_core::traits::{
    AudioAppSourceInfo, LocalScreenShareState, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
    ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, QuadKind, Rect, palette};
use rudis_proto::{
    CallKind, CallParticipantState, CallStatus, ChatKind, ChatMemberRole, UserDto, UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    AudioMenuOption, ElementState, KeyCode, Modifiers, MouseButtonKind, ScreenSharePickerMode,
    ScreenSourceTab, UiAction, UiApp, UiInputEvent, Viewport,
};
use uuid::Uuid;

fn make_call_snapshot(
    local_sharing: bool,
    screen_sources: Vec<ScreenSourceInfo>,
    screen_audio_sources: Vec<AudioAppSourceInfo>,
) -> AppStateSnapshot {
    let now = Utc::now();
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let chat_id = Uuid::from_u128(10);
    let call_id = Uuid::from_u128(99);

    let local_screen_share = local_sharing.then(|| LocalScreenShareState {
        config: ScreenShareConfig {
            source_id: "window:101".to_string(),
            source_kind: ScreenSourceKind::Window,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::Application {
                pid: Some(4242),
                stream_id: Some("pa:12".to_string()),
                label: Some("CS2".to_string()),
            },
        },
        width: 1280,
        height: 720,
        fps: 30,
        audio_active: true,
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
                    screen_width: if local_sharing { 1280 } else { 0 },
                    screen_height: if local_sharing { 720 } else { 0 },
                    screen_fps: if local_sharing { 30 } else { 0 },
                    screen_audio_active: local_sharing,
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
        }),
        connection_quality: ConnectionQuality::default(),
        screen_sources,
        screen_audio_sources,
        ..AppStateSnapshot::default()
    };
    snap.settings.call_panel_height_dp = Some(360.0);
    snap
}

fn sample_window_source() -> ScreenSourceInfo {
    ScreenSourceInfo {
        id: "window:101".to_string(),
        kind: ScreenSourceKind::Window,
        title: "Counter-Strike 2".to_string(),
        app_name: Some("cs2".to_string()),
        pid: Some(4242),
        width: 1920,
        height: 1080,
        is_primary: false,
    }
}

fn sample_monitor_source() -> ScreenSourceInfo {
    ScreenSourceInfo {
        id: "monitor:0".to_string(),
        kind: ScreenSourceKind::Monitor,
        title: "DisplayPort-0 (2560×1440)".to_string(),
        app_name: None,
        pid: None,
        width: 2560,
        height: 1440,
        is_primary: true,
    }
}

fn sample_wayland_portal_source() -> ScreenSourceInfo {
    ScreenSourceInfo {
        id: "wayland:portal".to_string(),
        kind: ScreenSourceKind::Portal,
        title: "Выбрать экран или окно (Wayland)".to_string(),
        app_name: None,
        pid: None,
        width: 0,
        height: 0,
        is_primary: true,
    }
}

fn sample_audio_stream() -> AudioAppSourceInfo {
    AudioAppSourceInfo {
        id: "pa:12".to_string(),
        pid: Some(4242),
        stream_id: Some("pa:12".to_string()),
        label: "CS2 (Audio)".to_string(),
    }
}

fn render_once(app: &mut UiApp, vp: Viewport) -> DrawList {
    let mut list = DrawList::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(vp.scale);
    list.begin(vp.width_px, vp.height_px, vp.scale, None);
    ts.begin_frame(&mut list);
    app.render(&mut list, &mut ts, &mut icons, vp);
    list
}

fn click_rect(app: &mut UiApp, r: Rect) -> Vec<UiAction> {
    assert!(
        r.w > 0.0 && r.h > 0.0,
        "attempted to click empty rect {r:?}"
    );
    let x = r.x + r.w * 0.5;
    let y = r.y + r.h * 0.5;
    let mut out = app.handle_event(UiInputEvent::MouseMove { x_dp: x, y_dp: y });
    out.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    }));
    out.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    }));
    out
}

fn press_escape(app: &mut UiApp) -> Vec<UiAction> {
    app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    })
}

#[test]
fn picker_start_disabled_when_no_source_selected() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(false, Vec::new(), Vec::new()));
    let _ = render_once(&mut app, vp);

    // Click the ScreenShare button in call controls to open Start modal.
    let screen_btn = app
        .call_panel()
        .call_layout()
        .screen_share_btn_rect
        .expect("screen_share_btn_rect");
    let open_actions = click_rect(&mut app, screen_btn);
    assert!(
        open_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::RefreshScreenSources))),
        "clicking ScreenShare should request RefreshScreenSources"
    );
    assert!(app.screen_share_picker().is_open());
    assert_eq!(
        app.screen_share_picker().mode(),
        Some(ScreenSharePickerMode::Start)
    );
    assert!(!app.screen_share_picker().can_submit(app.snapshot()));

    let _ = render_once(&mut app, vp);
    let submit_rect = app.screen_share_picker().layout().submit_rect;
    let actions = click_rect(&mut app, submit_rect);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::StartScreenShare(_)))),
        "disabled Start button must not emit StartScreenShare"
    );
    assert!(app.screen_share_picker().is_open());

    // Even when sources arrive, Start remains disabled until user selects one.
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_window_source(), sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    assert!(!app.screen_share_picker().can_submit(app.snapshot()));

    // Escape closes modal without emitting StartScreenShare.
    let esc_actions = press_escape(&mut app);
    assert!(!app.screen_share_picker().is_open());
    assert!(
        !esc_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::StartScreenShare(_))))
    );
}

#[test]
fn picker_start_selects_window_defaults_to_app_audio_and_emits_start() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_window_source(), sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    let _ = render_once(&mut app, vp);

    let screen_btn = app
        .call_panel()
        .call_layout()
        .screen_share_btn_rect
        .expect("screen_share_btn_rect");
    let _ = click_rect(&mut app, screen_btn);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().active_tab(),
        ScreenSourceTab::Windows
    );
    let row_rect = app
        .screen_share_picker()
        .layout()
        .source_rows
        .iter()
        .find(|(id, _)| id == "window:101")
        .map(|(_, r)| *r)
        .expect("window:101 row should be laid out");
    let _ = click_rect(&mut app, row_rect);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().selected_source_id(),
        Some("window:101")
    );
    assert!(
        matches!(
            app.screen_share_picker().audio_mode(),
            ScreenAudioMode::Application {
                pid: Some(4242),
                ..
            }
        ),
        "selecting a window must default to Application audio for that window, got {:?}",
        app.screen_share_picker().audio_mode()
    );

    // Switch resolution to 1080p, FPS to 60, content to Clarity.
    let res_1080 = app.screen_share_picker().layout().res_1080_rect;
    let fps_60 = app.screen_share_picker().layout().fps_60_rect;
    let clarity = app.screen_share_picker().layout().content_clarity_rect;
    let _ = click_rect(&mut app, res_1080);
    let _ = click_rect(&mut app, fps_60);
    let _ = click_rect(&mut app, clarity);
    let _ = render_once(&mut app, vp);

    let submit_rect = app.screen_share_picker().layout().submit_rect;
    let actions = click_rect(&mut app, submit_rect);
    let emitted = actions.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::StartScreenShare(cfg)) => Some(cfg.clone()),
        _ => None,
    });
    let cfg = emitted.expect("Start button should emit CoreCommand::StartScreenShare");
    assert_eq!(cfg.source_id, "window:101");
    assert_eq!(cfg.source_kind, ScreenSourceKind::Window);
    assert_eq!(cfg.resolution, ScreenResolution::P1080);
    assert_eq!(cfg.fps, ScreenFrameRate::Fps60);
    assert_eq!(cfg.content_type, ScreenContentType::Clarity);
    assert!(matches!(
        cfg.audio_mode,
        ScreenAudioMode::Application {
            pid: Some(4242),
            ..
        }
    ));
    assert!(!app.screen_share_picker().is_open());
}

#[test]
fn picker_update_mode_hides_source_picker_and_emits_update() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        true,
        vec![sample_window_source(), sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    let _ = render_once(&mut app, vp);

    // Open active screen menu -> click "Изменить качество / звук".
    let screen_btn = app
        .call_panel()
        .call_layout()
        .screen_share_btn_rect
        .expect("screen_share_btn_rect");
    let _ = click_rect(&mut app, screen_btn);
    let _ = render_once(&mut app, vp);
    let update_menu_item = app
        .call_panel()
        .call_layout()
        .screen_menu_update_rect
        .expect("screen_menu_update_rect");
    let _ = click_rect(&mut app, update_menu_item);
    let _ = render_once(&mut app, vp);

    assert!(app.screen_share_picker().is_open());
    assert_eq!(
        app.screen_share_picker().mode(),
        Some(ScreenSharePickerMode::Update)
    );
    let layout = app.screen_share_picker().layout().clone();
    assert_eq!(
        layout.source_list_rect,
        Rect::default(),
        "Update mode must hide the source list"
    );
    assert_eq!(
        layout.tab_windows_rect,
        Rect::default(),
        "Update mode must hide source tabs"
    );
    assert_eq!(
        app.screen_share_picker().resolution(),
        ScreenResolution::P720
    );
    assert_eq!(app.screen_share_picker().fps(), ScreenFrameRate::Fps30);

    // Change quality to 1080p / 60 FPS / Clarity and apply.
    let _ = click_rect(&mut app, layout.res_1080_rect);
    let _ = click_rect(&mut app, layout.fps_60_rect);
    let _ = click_rect(&mut app, layout.content_clarity_rect);
    let _ = render_once(&mut app, vp);

    let submit_rect = app.screen_share_picker().layout().submit_rect;
    let actions = click_rect(&mut app, submit_rect);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UpdateScreenShare {
                resolution: ScreenResolution::P1080,
                fps: ScreenFrameRate::Fps60,
                content_type: ScreenContentType::Clarity,
                audio_mode: ScreenAudioMode::Application {
                    pid: Some(4242),
                    ..
                },
            })
        )),
        "Apply in Update mode must emit CoreCommand::UpdateScreenShare, got {actions:?}"
    );
    assert!(!app.screen_share_picker().is_open());
}

#[test]
fn picker_linux_monitor_defaults_none_and_warns_on_system_echo() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_window_source(), sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut()
        .set_system_audio_excludes_self(false);
    app.screen_share_picker_mut().open_start(&snap);
    let _ = render_once(&mut app, vp);

    // Switch to Monitors tab and select monitor:0.
    let tab_monitors = app.screen_share_picker().layout().tab_monitors_rect;
    let _ = click_rect(&mut app, tab_monitors);
    let _ = render_once(&mut app, vp);
    assert_eq!(
        app.screen_share_picker().active_tab(),
        ScreenSourceTab::Monitors
    );

    let mon_rect = app
        .screen_share_picker()
        .layout()
        .source_rows
        .iter()
        .find(|(id, _)| id == "monitor:0")
        .map(|(_, r)| *r)
        .expect("monitor:0 row should be laid out");
    let _ = click_rect(&mut app, mon_rect);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::None
    );
    assert!(!app.screen_share_picker().echo_warning_visible());

    // Open audio dropdown and select System audio.
    let dd_rect = app.screen_share_picker().layout().audio_dropdown_rect;
    let _ = click_rect(&mut app, dd_rect);
    let _ = render_once(&mut app, vp);

    let sys_item = app
        .screen_share_picker()
        .layout()
        .audio_menu_items
        .iter()
        .find(|item| item.kind == AudioMenuOption::System)
        .expect("System audio item must be in dropdown")
        .rect;
    let _ = click_rect(&mut app, sys_item);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::System
    );
    assert!(app.screen_share_picker().echo_warning_visible());
    assert!(
        app.screen_share_picker().layout().echo_warning_rect.h > 0.0,
        "echo warning banner must be rendered when System audio is chosen on Linux"
    );
}

#[test]
fn picker_monitor_app_audio_disabled_without_selected_app_stream() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut()
        .set_system_audio_excludes_self(false);
    app.screen_share_picker_mut().open_start(&snap);
    let _ = render_once(&mut app, vp);

    // Switch to Monitors and select monitor:0.
    let tab_monitors = app.screen_share_picker().layout().tab_monitors_rect;
    let _ = click_rect(&mut app, tab_monitors);
    let _ = render_once(&mut app, vp);
    let mon_rect = app
        .screen_share_picker()
        .layout()
        .source_rows
        .first()
        .map(|(_, r)| *r)
        .expect("monitor row");
    let _ = click_rect(&mut app, mon_rect);
    let _ = render_once(&mut app, vp);

    assert!(
        app.screen_share_picker()
            .is_app_audio_option_disabled(app.snapshot()),
        "generic Application audio must be disabled for Monitor when no app stream is picked"
    );

    // Open dropdown: generic WindowApp item must be disabled, clicking it must keep None.
    let dd_rect = app.screen_share_picker().layout().audio_dropdown_rect;
    let _ = click_rect(&mut app, dd_rect);
    let _ = render_once(&mut app, vp);
    let app_item = app
        .screen_share_picker()
        .layout()
        .audio_menu_items
        .iter()
        .find(|item| item.kind == AudioMenuOption::WindowApp)
        .cloned()
        .expect("WindowApp menu item");
    assert!(app_item.disabled);
    let _ = click_rect(&mut app, app_item.rect);
    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::None
    );

    // Selecting a concrete audio app stream from the dropdown is allowed and switches to Application.
    let stream_item = app
        .screen_share_picker()
        .layout()
        .audio_menu_items
        .iter()
        .find(|item| item.kind == AudioMenuOption::AppStream(0))
        .cloned()
        .expect("AppStream(0) menu item");
    assert!(!stream_item.disabled);
    let _ = click_rect(&mut app, stream_item.rect);
    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::Application {
            pid: Some(4242),
            stream_id: Some("pa:12".to_string()),
            label: Some("CS2 (Audio)".to_string()),
        }
    );
}

#[test]
fn picker_wayland_portal_card_allows_start_without_prelisted_window() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_wayland_portal_source()],
        vec![sample_audio_stream()],
    ));
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut().open_start(&snap);
    let _ = render_once(&mut app, vp);

    assert!(
        app.screen_share_picker()
            .is_wayland_portal_mode(app.snapshot())
    );
    assert!(app.screen_share_picker().can_submit(app.snapshot()));
    let layout = app.screen_share_picker().layout().clone();
    assert!(
        layout.portal_card_rect.w > 0.0 && layout.portal_card_rect.h > 0.0,
        "Wayland portal info card must be rendered"
    );
    assert_eq!(
        layout.tab_windows_rect,
        Rect::default(),
        "Wayland portal card replaces Windows/Monitors tabs"
    );

    let actions = click_rect(&mut app, layout.submit_rect);
    let emitted = actions.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::StartScreenShare(cfg)) => Some(cfg.clone()),
        _ => None,
    });
    let cfg = emitted.expect("Wayland portal card should allow immediate StartScreenShare");
    assert_eq!(cfg.source_id, "wayland:portal");
    assert_eq!(cfg.source_kind, ScreenSourceKind::Portal);
    assert!(!app.screen_share_picker().is_open());
}

#[test]
fn picker_closes_on_call_end_and_escape_beats_fullscreen() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        true,
        vec![sample_window_source()],
        vec![sample_audio_stream()],
    ));
    let _ = render_once(&mut app, vp);

    // Enter Focus mode on the local screen tile, then enter Fullscreen.
    let screen_tile_rect = app
        .call_panel()
        .call_layout()
        .call_tile_rects
        .iter()
        .find(|(t, _)| matches!(t, rudis_ui::CallTile::ScreenShare { is_local: true, .. }))
        .map(|(_, r)| *r)
        .expect("local ScreenShare tile should exist");
    let _ = click_rect(&mut app, screen_tile_rect);
    let _ = render_once(&mut app, vp);
    let fs_btn = app
        .call_panel()
        .call_layout()
        .focus_fullscreen_btn_rect
        .expect("focus_fullscreen_btn_rect should be active");
    let _ = click_rect(&mut app, fs_btn);
    assert!(app.is_call_fullscreen());
    let _ = render_once(&mut app, vp);

    // Open picker Update modal while in Fullscreen.
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut().open_update(&snap);
    let _ = render_once(&mut app, vp);

    // Esc must close the picker first without exiting Fullscreen.
    let esc_actions = press_escape(&mut app);
    assert!(!app.screen_share_picker().is_open());
    assert!(
        app.is_call_fullscreen(),
        "Esc should close ScreenSharePickerModal before exiting Fullscreen"
    );
    assert!(
        !esc_actions
            .iter()
            .any(|a| matches!(a, UiAction::SetWindowFullscreen(false)))
    );

    // Reopen picker, then end call in snapshot -> picker must close automatically.
    app.screen_share_picker_mut().open_update(&snap);
    assert!(app.screen_share_picker().is_open());
    let mut ended = snap;
    ended.active_call = None;
    app.apply_snapshot(ended);
    assert!(
        !app.screen_share_picker().is_open(),
        "picker must close when active_call becomes None"
    );
}

#[test]
fn default_system_audio_excludes_self_policy_by_os_and_windows_build() {
    use rudis_ui::screen_share_picker::default_system_audio_excludes_self_for;

    assert!(!default_system_audio_excludes_self_for(true, None));
    assert!(!default_system_audio_excludes_self_for(true, Some(22621)));
    assert!(default_system_audio_excludes_self_for(false, None));
    assert!(!default_system_audio_excludes_self_for(false, Some(0)));
    assert!(!default_system_audio_excludes_self_for(false, Some(19045)));
    assert!(!default_system_audio_excludes_self_for(false, Some(20347)));
    assert!(default_system_audio_excludes_self_for(false, Some(20348)));
    assert!(default_system_audio_excludes_self_for(false, Some(22621)));
}

#[test]
fn picker_old_windows_19045_monitor_defaults_none_and_warns_on_manual_system() {
    use rudis_ui::screen_share_picker::default_system_audio_excludes_self_for;

    let excludes_self = default_system_audio_excludes_self_for(false, Some(19045));
    assert!(!excludes_self);

    let vp = Viewport::new(1920, 1080, 1.0);
    let mut app = UiApp::new();
    app.apply_snapshot(make_call_snapshot(
        false,
        vec![sample_window_source(), sample_monitor_source()],
        vec![sample_audio_stream()],
    ));
    let snap = app.snapshot().clone();
    app.screen_share_picker_mut()
        .set_system_audio_excludes_self(excludes_self);
    app.screen_share_picker_mut().open_start(&snap);
    let _ = render_once(&mut app, vp);

    let tab_monitors = app.screen_share_picker().layout().tab_monitors_rect;
    let _ = click_rect(&mut app, tab_monitors);
    let _ = render_once(&mut app, vp);

    let mon_rect = app
        .screen_share_picker()
        .layout()
        .source_rows
        .iter()
        .find(|(id, _)| id == "monitor:0")
        .map(|(_, r)| *r)
        .expect("monitor:0 row should be laid out");
    let _ = click_rect(&mut app, mon_rect);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::None,
        "Windows build 19045 must not auto-select System audio"
    );
    assert!(!app.screen_share_picker().echo_warning_visible());

    let dd_rect = app.screen_share_picker().layout().audio_dropdown_rect;
    let _ = click_rect(&mut app, dd_rect);
    let _ = render_once(&mut app, vp);

    let sys_item = app
        .screen_share_picker()
        .layout()
        .audio_menu_items
        .iter()
        .find(|item| item.kind == AudioMenuOption::System)
        .expect("System audio item must be in dropdown")
        .rect;
    let _ = click_rect(&mut app, sys_item);
    let _ = render_once(&mut app, vp);

    assert_eq!(
        app.screen_share_picker().audio_mode(),
        &ScreenAudioMode::System
    );
    assert!(app.screen_share_picker().echo_warning_visible());
    assert!(
        app.screen_share_picker().layout().echo_warning_rect.h > 0.0,
        "echo warning banner must be rendered when System audio is chosen on Windows < 20348"
    );
}

#[test]
fn picker_windows_20348_and_22621_monitor_defaults_system_without_echo_warning() {
    use rudis_ui::screen_share_picker::default_system_audio_excludes_self_for;

    for build in [20348_u32, 22621_u32] {
        let excludes_self = default_system_audio_excludes_self_for(false, Some(build));
        assert!(excludes_self, "Windows build {build} should exclude self");

        let vp = Viewport::new(1920, 1080, 1.0);
        let mut app = UiApp::new();
        app.apply_snapshot(make_call_snapshot(
            false,
            vec![sample_window_source(), sample_monitor_source()],
            vec![sample_audio_stream()],
        ));
        let snap = app.snapshot().clone();
        app.screen_share_picker_mut()
            .set_system_audio_excludes_self(excludes_self);
        app.screen_share_picker_mut().open_start(&snap);
        let _ = render_once(&mut app, vp);

        let tab_monitors = app.screen_share_picker().layout().tab_monitors_rect;
        let _ = click_rect(&mut app, tab_monitors);
        let _ = render_once(&mut app, vp);

        let mon_rect = app
            .screen_share_picker()
            .layout()
            .source_rows
            .iter()
            .find(|(id, _)| id == "monitor:0")
            .map(|(_, r)| *r)
            .expect("monitor:0 row should be laid out");
        let _ = click_rect(&mut app, mon_rect);
        let _ = render_once(&mut app, vp);

        assert_eq!(
            app.screen_share_picker().audio_mode(),
            &ScreenAudioMode::System,
            "Windows build {build} should auto-select System audio for monitor"
        );
        assert!(!app.screen_share_picker().echo_warning_visible());
        assert_eq!(app.screen_share_picker().layout().echo_warning_rect.h, 0.0);
    }
}

#[test]
fn picker_empty_sources_renders_status_banner_error_message() {
    let vp = Viewport::new(1920, 1080, 1.0);
    let err_col = [
        palette::ERROR.r,
        palette::ERROR.g,
        palette::ERROR.b,
        palette::ERROR.a,
    ];

    let render_case = |banner: Option<&str>| -> (usize, usize, usize) {
        let mut snap = make_call_snapshot(false, Vec::new(), Vec::new());
        snap.status_banner = banner.map(str::to_string);

        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        let snap_clone = app.snapshot().clone();
        app.screen_share_picker_mut().open_start(&snap_clone);
        let list = render_once(&mut app, vp);
        let list_rect = app.screen_share_picker().layout().source_list_rect;
        assert!(
            list_rect.w > 0.0 && list_rect.h > 0.0,
            "source_list_rect must be laid out"
        );

        let in_list = |q: &&rudis_draw::Quad| -> bool {
            q.rect[0] >= list_rect.x
                && q.rect[1] >= list_rect.y
                && q.rect[0] + q.rect[2] <= list_rect.right()
                && q.rect[1] + q.rect[3] <= list_rect.bottom()
        };

        let total_glyphs = list
            .quads()
            .iter()
            .filter(|q| q.kind() == QuadKind::Glyph && in_list(q))
            .count();
        let err_glyphs = list
            .quads()
            .iter()
            .filter(|q| q.kind() == QuadKind::Glyph && q.color == err_col && in_list(q))
            .count();
        let card_rect = app.screen_share_picker().layout().card_rect;
        let card_err_glyphs = list
            .quads()
            .iter()
            .filter(|q| {
                q.kind() == QuadKind::Glyph
                    && q.color == err_col
                    && q.rect[0] >= card_rect.x
                    && q.rect[1] >= card_rect.y
                    && q.rect[0] + q.rect[2] <= card_rect.right()
                    && q.rect[1] + q.rect[3] <= card_rect.bottom()
            })
            .count();
        (total_glyphs, err_glyphs, card_err_glyphs)
    };

    let (total_none, err_none, card_err_none) = render_case(None);
    let (total_err, err_with_banner, card_err_glyphs) =
        render_case(Some("Нет доступа к записи экрана (TCC)"));

    assert!(
        total_none > 0,
        "empty state should render fallback prompt glyphs"
    );
    assert_eq!(
        err_none, 0,
        "empty state without status_banner must not render error glyphs"
    );
    assert!(
        err_with_banner > 0,
        "empty state with status_banner must render error-colored glyphs inside source list"
    );
    assert!(
        total_err > total_none,
        "status_banner error message should add glyphs inside source list ({total_err} vs {total_none})"
    );
    assert_eq!(
        err_with_banner,
        card_err_glyphs.saturating_sub(card_err_none),
        "all error glyphs added by status_banner in picker card must stay within source_list_rect"
    );
}

#[test]
fn update_picker_blocked_while_local_screen_share_starting() {
    let mut snap = make_call_snapshot(true, vec![], vec![]);
    if let Some(local) = snap
        .active_call
        .as_mut()
        .and_then(|c| c.local_screen_share.as_mut())
    {
        local.starting = true;
    }

    let mut app = UiApp::new();
    app.screen_share_picker_mut().open_update(&snap);
    assert!(
        !app.screen_share_picker().is_open(),
        "open_update must be ignored while local_screen_share.starting is true"
    );
    assert!(
        !app.screen_share_picker().can_submit(&snap),
        "can_submit must be false while local_screen_share.starting is true"
    );
}
