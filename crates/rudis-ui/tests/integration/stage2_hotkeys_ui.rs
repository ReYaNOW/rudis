//! Stage 2 Task 14 tests: `SettingsTab::Hotkeys`, capture failsafe (`ForcePttRelease`),
//! AudioVideo PTT synchronization, backend status card actions, and in-focus anti-double/fallback.

use chrono::Utc;
use rudis_core::traits::{
    GlobalHotkeyAction, GlobalHotkeyBackendStatus, GlobalHotkeysConfig, HotkeyBinding, HotkeyKey,
    ModifierSet, VoiceMode,
};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, ChatSummaryView, ClientSettingsView, CoreCommand,
    WsConnectionState,
};
use rudis_draw::{DrawList, Rect};
use rudis_proto::{CallKind, CallStatus, ChatKind, ChatMemberRole, UserDto, UserKind};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, KeyCode, Modifiers, MouseButtonKind, SettingsTab, UiAction, UiApp, UiInputEvent,
    Viewport,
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

fn base_snapshot() -> AppStateSnapshot {
    let now = Utc::now();
    let me_id = Uuid::from_u128(1);
    let group_id = Uuid::from_u128(10);
    AppStateSnapshot {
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
            id: group_id,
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
            last_message_at: None,
            active_call_id: None,
        }],
        selected_chat_id: Some(group_id),
        active_call: Some(ActiveCallState {
            call_id: Uuid::from_u128(99),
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
            participants: vec![],
        }),
        ..AppStateSnapshot::default()
    }
}

fn extract_updated_settings(actions: &[UiAction]) -> Option<&ClientSettingsView> {
    actions.iter().find_map(|a| match a {
        UiAction::Core(CoreCommand::UpdateClientSettings(settings)) => Some(settings.as_ref()),
        _ => None,
    })
}

#[test]
fn hotkeys_tab_captures_modifiers_and_mouse4_and_cancels_on_esc() {
    let mut snap = base_snapshot();
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });
    snap.settings.ptt_key = "V".to_string();

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);

    // 1. Start capture on ToggleMute -> immediately emits ForcePttRelease (Review Focus F4).
    let mute_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleMute)
        .expect("ToggleMute row must exist");
    let (bx, by) = rect_center(mute_row.bind_rect);
    let start_actions = click_at(&mut app, bx, by);
    assert!(
        start_actions.contains(&UiAction::Core(CoreCommand::ForcePttRelease)),
        "entering hotkey capture must immediately emit ForcePttRelease"
    );
    assert!(app.is_capturing_hotkey());

    // Capture Ctrl+Shift+M.
    let mods = Modifiers {
        ctrl: true,
        shift: true,
        alt: false,
        meta: false,
    };
    let capture_mute = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: mods,
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(!app.is_capturing_hotkey());
    let updated = extract_updated_settings(&capture_mute)
        .expect("capturing Ctrl+Shift+M must persist settings")
        .clone();
    assert_eq!(
        updated.hotkeys.as_ref().and_then(|h| h.toggle_mute.clone()),
        Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                alt: false,
                shift: true,
                super_key: false,
            },
        })
    );
    snap.settings = updated;
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 2. Start capture on PushToTalk and bind Mouse4 (MouseButtonKind::Back).
    let ptt_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::PushToTalk)
        .expect("PushToTalk row must exist");
    let (px, py) = rect_center(ptt_row.bind_rect);
    let ptt_start = click_at(&mut app, px, py);
    assert!(ptt_start.contains(&UiAction::Core(CoreCommand::ForcePttRelease)));
    assert!(app.is_capturing_hotkey());

    let capture_mouse4 = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Back,
        state: ElementState::Pressed,
        x_dp: px,
        y_dp: py,
        modifiers: Modifiers::default(),
    });
    assert!(!app.is_capturing_hotkey());
    let updated_ptt = extract_updated_settings(&capture_mouse4)
        .expect("capturing Mouse4 must persist settings")
        .clone();
    assert_eq!(
        updated_ptt
            .hotkeys
            .as_ref()
            .and_then(|h| h.push_to_talk.clone()),
        Some(HotkeyBinding {
            key: HotkeyKey::Mouse4,
            modifiers: ModifierSet::default(),
        })
    );
    assert_eq!(updated_ptt.ptt_key, "Mouse4");

    // 3. Start capture on ToggleDeafen and cancel with Esc -> no settings change, modal stays open.
    let deafen_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleDeafen)
        .expect("ToggleDeafen row must exist");
    let (dx, dy) = rect_center(deafen_row.bind_rect);
    let deafen_start = click_at(&mut app, dx, dy);
    assert!(deafen_start.contains(&UiAction::Core(CoreCommand::ForcePttRelease)));
    assert!(app.is_capturing_hotkey());

    let esc_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Escape,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(!app.is_capturing_hotkey());
    assert!(
        extract_updated_settings(&esc_actions).is_none(),
        "Esc must cancel capture without saving"
    );
    assert!(
        app.settings_modal().is_open(),
        "Esc while capturing must cancel capture, not close the Settings modal"
    );
}

#[test]
fn hotkeys_tab_detects_duplicate_bindings_and_allows_clear() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: None,
    });
    snap.settings.ptt_key = "V".to_string();

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);

    // 1. Attempt to bind ToggleDeafen to Ctrl+M (already assigned to ToggleMute) -> rejected with warning.
    let deafen_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleDeafen)
        .expect("ToggleDeafen row");
    let (dx, dy) = rect_center(deafen_row.bind_rect);
    let _ = click_at(&mut app, dx, dy);
    let dup_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(
        extract_updated_settings(&dup_actions).is_none(),
        "duplicate binding must not be persisted"
    );
    assert!(
        app.settings_modal().hotkey_duplicate_warning.is_some(),
        "duplicate binding must display warning"
    );
    assert!(!app.is_capturing_hotkey());

    // 2. Clear ToggleMute -> persists toggle_mute: None.
    let _ = render_once(&mut app);
    let mute_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleMute)
        .expect("ToggleMute row");
    let (cx, cy) = rect_center(mute_row.clear_rect);
    let clear_actions = click_at(&mut app, cx, cy);
    let cleared = extract_updated_settings(&clear_actions)
        .expect("clearing ToggleMute must persist settings")
        .clone();
    assert_eq!(
        cleared
            .hotkeys
            .as_ref()
            .and_then(|h| h.toggle_mute.as_ref()),
        None
    );
    snap.settings = cleared;
    app.apply_snapshot(snap.clone());

    // 3. Synchronize PTT capture from AudioVideo tab -> updates hotkeys.push_to_talk and ptt_key.
    let _ = app
        .settings_modal_mut()
        .select_tab(SettingsTab::AudioVideo, &snap);
    let _ = render_once(&mut app);
    let av_ptt_rect = app
        .settings_modal()
        .layout()
        .ptt_capture_rect
        .expect("AudioVideo PTT capture button must exist");
    let (ax, ay) = rect_center(av_ptt_rect);
    let av_start = click_at(&mut app, ax, ay);
    assert!(av_start.contains(&UiAction::Core(CoreCommand::ForcePttRelease)));
    assert!(app.is_capturing_hotkey());

    let av_capture = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Forward,
        state: ElementState::Pressed,
        x_dp: ax,
        y_dp: ay,
        modifiers: Modifiers::default(),
    });
    let synced = extract_updated_settings(&av_capture)
        .expect("AudioVideo PTT capture must persist settings")
        .clone();
    assert_eq!(
        synced.hotkeys.as_ref().and_then(|h| h.push_to_talk.clone()),
        Some(HotkeyBinding {
            key: HotkeyKey::Mouse5,
            modifiers: ModifierSet::default(),
        })
    );
    assert_eq!(synced.ptt_key, "Mouse5");
    snap.settings = synced;
    app.apply_snapshot(snap.clone());

    // 4. Clearing PushToTalk on Hotkeys tab sets both hotkeys.push_to_talk = None and ptt_key = "".
    let _ = app
        .settings_modal_mut()
        .select_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);
    let ptt_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::PushToTalk)
        .expect("PushToTalk row");
    let (pcx, pcy) = rect_center(ptt_row.clear_rect);
    let clear_ptt = click_at(&mut app, pcx, pcy);
    let cleared_ptt =
        extract_updated_settings(&clear_ptt).expect("clearing PushToTalk must persist settings");
    assert_eq!(
        cleared_ptt
            .hotkeys
            .as_ref()
            .and_then(|h| h.push_to_talk.as_ref()),
        None
    );
    assert_eq!(cleared_ptt.ptt_key, "");
}

#[test]
fn hotkeys_tab_status_card_actions_portal_and_permission() {
    // 1. WaylandPortal -> clicking action button emits UiAction::ConfigureSystemHotkeys.
    let mut snap = base_snapshot();
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::WaylandPortal {
        bound_actions: vec![],
        needs_configuration: true,
    };
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);

    let portal_btn = app
        .settings_modal()
        .layout()
        .hotkeys
        .status_action_rect
        .expect("WaylandPortal must expose ConfigureSystemHotkeys button");
    let (px, py) = rect_center(portal_btn);
    let portal_actions = click_at(&mut app, px, py);
    assert!(portal_actions.contains(&UiAction::ConfigureSystemHotkeys));

    // 2. PermissionRequired -> clicking action button emits UiAction::RequestHotkeyPermission.
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::PermissionRequired {
        reason: "Требуется доступ к мониторингу ввода".to_string(),
    };
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    let perm_btn = app
        .settings_modal()
        .layout()
        .hotkeys
        .status_action_rect
        .expect("PermissionRequired must expose RequestHotkeyPermission button");
    let (rx, ry) = rect_center(perm_btn);
    let perm_actions = click_at(&mut app, rx, ry);
    assert!(perm_actions.contains(&UiAction::RequestHotkeyPermission));

    // 3. Active and Unavailable have no status action button.
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Active {
        backend: "X11 XI2".to_string(),
        bound_actions: vec![GlobalHotkeyAction::PushToTalk],
    };
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);
    assert!(
        app.settings_modal()
            .layout()
            .hotkeys
            .status_action_rect
            .is_none()
    );

    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);
    assert!(
        app.settings_modal()
            .layout()
            .hotkeys
            .status_action_rect
            .is_none()
    );
}

#[test]
fn in_focus_hotkeys_skips_actions_bound_globally_anti_double() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: Some(HotkeyBinding {
            key: HotkeyKey::KeyD,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
    });
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Active {
        backend: "X11 XI2".to_string(),
        bound_actions: vec![
            GlobalHotkeyAction::PushToTalk,
            GlobalHotkeyAction::ToggleMute,
        ],
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // PushToTalk is bound globally -> skipped in-focus.
    let ptt_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert!(
        ptt_down.is_empty(),
        "globally bound PTT must be skipped in-focus to avoid double fire"
    );

    // ToggleMute is bound globally -> skipped in-focus.
    let mute_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(
        mute_down.is_empty(),
        "globally bound ToggleMute must be skipped in-focus to avoid double fire"
    );

    // ToggleDeafen is NOT in bound_actions -> handled in-focus!
    let deafen_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Other(0),
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyD),
    });
    assert_eq!(
        deafen_down,
        vec![UiAction::Core(CoreCommand::SetDeafened(true))]
    );

    // On WaylandPortal with only PushToTalk bound, ToggleMute still works in-focus.
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::WaylandPortal {
        bound_actions: vec![GlobalHotkeyAction::PushToTalk],
        needs_configuration: false,
    };
    app.apply_snapshot(snap);
    let mute_portal_fallback = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert_eq!(
        mute_portal_fallback,
        vec![UiAction::Core(CoreCommand::SetMuted(true))]
    );
}

#[test]
fn in_focus_hotkeys_handles_all_three_actions_when_backend_unavailable() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::Mouse4,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: Some(HotkeyBinding {
            key: HotkeyKey::Mouse5,
            modifiers: ModifierSet {
                shift: true,
                ..ModifierSet::default()
            },
        }),
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. PushToTalk on Mouse4 (subset modifiers: even with Shift held, Mouse4 activates PTT).
    let ptt_press = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Back,
        state: ElementState::Pressed,
        x_dp: 200.0,
        y_dp: 200.0,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    });
    assert_eq!(
        ptt_press,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );
    let ptt_release = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Back,
        state: ElementState::Released,
        x_dp: 200.0,
        y_dp: 200.0,
        modifiers: Modifiers::default(),
    });
    assert_eq!(
        ptt_release,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))]
    );

    // 2. ToggleMute on Ctrl+M (exact modifiers; repeat ignored until KeyUp).
    let mute_press = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert_eq!(
        mute_press,
        vec![UiAction::Core(CoreCommand::SetMuted(true))]
    );
    let mute_repeat = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(mute_repeat.is_empty());
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });

    // 3. ToggleDeafen on Shift+Mouse5 (exact modifiers: plain Mouse5 does not fire).
    let wrong_mods = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Forward,
        state: ElementState::Pressed,
        x_dp: 200.0,
        y_dp: 200.0,
        modifiers: Modifiers::default(),
    });
    assert!(wrong_mods.is_empty());
    let deafen_press = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Forward,
        state: ElementState::Pressed,
        x_dp: 200.0,
        y_dp: 200.0,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    });
    assert_eq!(
        deafen_press,
        vec![UiAction::Core(CoreCommand::SetDeafened(true))]
    );

    // 4. All bindings cleared (None): PTT does not fire, local `M` fallback still toggles mute.
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: None,
        toggle_mute: None,
        toggle_deafen: None,
    });
    snap.settings.ptt_key.clear();
    app.apply_snapshot(snap);

    let no_ptt = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert!(
        no_ptt.is_empty(),
        "explicit push_to_talk: None must not fire"
    );

    let local_m = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert_eq!(
        local_m,
        vec![UiAction::Core(CoreCommand::SetMuted(true))],
        "local M fallback must remain active when toggle_mute is None"
    );
}

#[test]
fn in_focus_hotkeys_text_input_suppresses_pressed_but_delivers_ptt_release() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                shift: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: None,
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. Focus chat composer -> single printable KeyV Pressed is suppressed.
    app.chat_feed_mut().composer.set_focused(true);
    assert!(app.is_any_text_input_focused());
    let suppressed_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert!(
        !suppressed_v.contains(&UiAction::Core(CoreCommand::SetPttActive(true))),
        "unmodified printable PTT press must be suppressed while typing in text input"
    );

    // Modified shortcut (Ctrl+Shift+M) is NOT suppressed even in a text input.
    let modified_mute = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert_eq!(
        modified_mute,
        vec![UiAction::Core(CoreCommand::SetMuted(true))]
    );

    // 2. Unfocus composer, press KeyV (PTT active), then focus composer while still holding KeyV,
    // then release KeyV -> Released(PushToTalk) MUST still be delivered (Review Focus F4).
    app.chat_feed_mut().composer.set_focused(false);
    let ptt_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        ptt_down,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );

    app.chat_feed_mut().composer.set_focused(true);
    assert!(app.is_any_text_input_focused());
    let ptt_up = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        ptt_up,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))],
        "PTT KeyUp must be delivered even when a text input is focused"
    );
}

#[test]
fn settings_tab_hotkeys_persists_canonical_hotkey_key_not_winit_other() {
    let mut snap = base_snapshot();
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);

    let ptt_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::PushToTalk)
        .expect("PushToTalk row");
    let (bx, by) = rect_center(ptt_row.bind_rect);
    let _ = click_at(&mut app, bx, by);
    assert!(app.is_capturing_hotkey());

    // 1. KeyDown with KeyCode::Other(999) and physical_key: None must be ignored (never persisted as Key(999)).
    let ignored = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Other(999),
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(
        extract_updated_settings(&ignored).is_none(),
        "unknown KeyCode::Other without physical_key must not be persisted"
    );
    assert!(
        app.is_capturing_hotkey(),
        "capture must remain active after unknown/modifier-only keydown"
    );

    // 2. KeyDown with canonical physical_key: Some(HotkeyKey::F8) + Ctrl persists HotkeyKey::F8.
    let captured = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Other(999),
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::F8),
    });
    assert!(!app.is_capturing_hotkey());
    let updated =
        extract_updated_settings(&captured).expect("canonical physical_key must persist settings");
    assert_eq!(
        updated
            .hotkeys
            .as_ref()
            .and_then(|h| h.push_to_talk.clone()),
        Some(HotkeyBinding {
            key: HotkeyKey::F8,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        })
    );
    assert_eq!(updated.ptt_key, "Ctrl+F8");
    assert!(!updated.ptt_key.contains("Key("));
}

#[test]
fn hotkey_capture_cancels_on_focus_lost() {
    let mut snap = base_snapshot();
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });
    snap.settings.ptt_key = "V".to_string();

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Hotkeys, &snap);
    let _ = render_once(&mut app);

    // 1. Start capture on ToggleMute via SettingsModal.
    let mute_row = *app
        .settings_modal()
        .layout()
        .hotkeys
        .row(GlobalHotkeyAction::ToggleMute)
        .expect("ToggleMute row must exist");
    let (bx, by) = rect_center(mute_row.bind_rect);
    let _ = click_at(&mut app, bx, by);
    assert!(app.is_capturing_hotkey());

    // 2. Window loses focus -> capture must be cancelled immediately.
    let _ = app.handle_event(UiInputEvent::FocusChanged(false));
    assert!(
        !app.is_capturing_hotkey(),
        "FocusChanged(false) must cancel active hotkey capture"
    );

    // 3. Window regains focus and user presses a key -> must NOT overwrite binding.
    let _ = app.handle_event(UiInputEvent::FocusChanged(true));
    let after_refocus = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(
        extract_updated_settings(&after_refocus).is_none(),
        "key press after focus loss and regain must not overwrite binding"
    );

    // 4. Direct SettingsModalState::handle_event(FocusChanged(false)) also cancels capture.
    let _ = click_at(&mut app, bx, by);
    assert!(app.is_capturing_hotkey());
    let mut ts = TextSystem::without_fallback();
    let _ = app.settings_modal_mut().handle_event(
        &UiInputEvent::FocusChanged(false),
        &snap,
        &mut ts,
        test_viewport(),
    );
    assert!(
        !app.settings_modal().is_capturing_hotkey(),
        "SettingsModalState::handle_event(FocusChanged(false)) must cancel hotkey capture"
    );
}

#[test]
fn in_focus_hotkeys_exact_match_takes_precedence_over_subset_ptt() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet {
                alt: true,
                ..ModifierSet::default()
            },
        }),
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. Outside text input: Ctrl+V matches exact ToggleMute instead of subset PTT=V.
    let ctrl_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        ctrl_v,
        vec![UiAction::Core(CoreCommand::SetMuted(true))],
        "exact ToggleMute (Ctrl+V) must take precedence over subset PTT (V)"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });

    // Alt+V matches exact ToggleDeafen instead of subset PTT=V.
    let alt_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers {
            alt: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        alt_v,
        vec![UiAction::Core(CoreCommand::SetDeafened(true))],
        "exact ToggleDeafen (Alt+V) must take precedence over subset PTT (V)"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers {
            alt: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });

    // Plain V (and Shift+V, which does not match exact Mute/Deafen) still triggers subset PTT.
    let shift_v = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        shift_v,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))],
        "unmatched modifier combo (Shift+V) must still trigger subset PTT (V)"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });

    // 2. Inside text input: Ctrl+V still triggers ToggleMute (not blocked by suppressed PTT=V).
    app.chat_feed_mut().composer.set_focused(true);
    assert!(app.is_any_text_input_focused());

    let ctrl_v_in_text = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        ctrl_v_in_text,
        vec![UiAction::Core(CoreCommand::SetMuted(true))],
        "exact modified ToggleMute (Ctrl+V) must still fire in text input even when PTT=V is suppressed"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });

    // Plain V in text input remains suppressed.
    let plain_v_in_text = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert!(
        !plain_v_in_text.contains(&UiAction::Core(CoreCommand::SetPttActive(true))),
        "unmodified printable PTT (V) must stay suppressed in text input"
    );
}

#[test]
fn in_focus_ptt_ignored_outside_call_and_clears_latch_on_call_end() {
    let mut in_call = base_snapshot();
    in_call.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    in_call.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    in_call.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyC,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });

    let mut no_call = in_call.clone();
    no_call.active_call = None;

    let mut app = UiApp::new();
    app.apply_snapshot(no_call.clone());
    let _ = render_once(&mut app);

    // 1. Outside a call with PTT=KeyC, Ctrl+C must NOT be intercepted by in-focus PTT.
    let ctrl_c_event = UiInputEvent::KeyDown {
        key: KeyCode::C,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyC),
    };
    let mut direct_state = rudis_ui::InFocusHotkeysState::default();
    let mut direct_actions = Vec::new();
    let intercepted = rudis_ui::dispatch_in_focus_hotkeys(
        &mut direct_state,
        &ctrl_c_event,
        &no_call,
        true,
        false,
        false,
        &mut direct_actions,
    );
    assert!(
        !intercepted,
        "Ctrl+C must not be intercepted by in-focus PTT when no call is active"
    );
    assert!(direct_actions.is_empty());

    let app_ctrl_c = app.handle_event(ctrl_c_event);
    assert!(
        !app_ctrl_c.contains(&UiAction::Core(CoreCommand::SetPttActive(true))),
        "SetPttActive(true) must not be emitted outside a call"
    );

    // 2. Holding PTT during a call and then leaving the call clears ptt_held in apply_snapshot.
    app.apply_snapshot(in_call.clone());
    let ptt_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::C,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyC),
    });
    assert_eq!(
        ptt_down,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );

    app.apply_snapshot(no_call);
    let key_up_after_call_end = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::C,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyC),
    });
    assert!(
        key_up_after_call_end.is_empty(),
        "ptt_held must be cleared when active_call becomes None"
    );

    app.apply_snapshot(in_call);
    let ptt_down_next_call = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::C,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyC),
    });
    assert_eq!(
        ptt_down_next_call,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))],
        "PTT must trigger cleanly in a subsequent call without getting stuck"
    );
}

#[test]
fn in_focus_ptt_releases_on_modifiers_changed_when_modifier_dropped() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. Hold Ctrl+V in-focus -> emits SetPttActive(true).
    let ptt_down = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert_eq!(
        ptt_down,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );

    // Extra modifier added while Ctrl remains held -> PTT stays active.
    let extra_mod = app.handle_event(UiInputEvent::ModifiersChanged(Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::default()
    }));
    assert!(
        extra_mod.is_empty(),
        "adding an extra modifier while Ctrl is still held must not release PTT"
    );

    // Dropping Ctrl via ModifiersChanged -> immediately emits SetPttActive(false).
    let mod_dropped = app.handle_event(UiInputEvent::ModifiersChanged(Modifiers::default()));
    assert_eq!(
        mod_dropped,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))],
        "releasing required PTT modifier must immediately emit SetPttActive(false)"
    );

    // Subsequent KeyUp(V) does not emit a duplicate release.
    let key_up = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::V,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::KeyV),
    });
    assert!(key_up.is_empty());

    // 2. Same behavior for modifier + Mouse4 binding (Ctrl+Mouse4).
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::Mouse4,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_mute: None,
        toggle_deafen: None,
    });
    app.apply_snapshot(snap);

    let mouse_ptt_down = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Back,
        state: ElementState::Pressed,
        x_dp: 200.0,
        y_dp: 200.0,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    });
    assert_eq!(
        mouse_ptt_down,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );

    let mouse_mod_dropped = app.handle_event(UiInputEvent::ModifiersChanged(Modifiers::default()));
    assert_eq!(
        mouse_mod_dropped,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))]
    );
}

#[test]
fn f1_respects_user_hotkey_binding_and_shift_and_closes_call_overlays() {
    let mut snap = base_snapshot();
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: None,
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::F1,
            modifiers: ModifierSet::default(),
        }),
        toggle_deafen: None,
    });
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(505),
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
        participants: Vec::new(),
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // 1. When F1 is bound in hotkeys, pressing F1 dispatches the hotkey and does NOT open Settings.
    let bound_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::F1,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::F1),
    });
    assert!(
        !app.settings_modal().is_open(),
        "F1 bound in hotkeys must not open Settings"
    );
    assert!(
        bound_actions.contains(&UiAction::Core(CoreCommand::SetMuted(true))),
        "F1 bound to toggle_mute must dispatch SetMuted(true), got {bound_actions:?}"
    );
    let _ = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::F1,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::F1),
    });

    // Even outside a call (when in-focus hotkey does not fire), bound F1 must not open Settings.
    snap.active_call = None;
    app.apply_snapshot(snap.clone());
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::F1,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::F1),
    });
    assert!(
        !app.settings_modal().is_open(),
        "F1 bound in hotkeys must not open Settings outside a call"
    );

    // 2. Unbind F1: Shift+F1 must NOT open Settings.
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: None,
        toggle_mute: None,
        toggle_deafen: None,
    });
    app.apply_snapshot(snap);
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::F1,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::F1),
    });
    assert!(
        !app.settings_modal().is_open(),
        "Shift+F1 must not open Settings"
    );

    // 3. Free F1 without modifiers opens Settings and closes open call_panel overlays.
    app.call_panel_mut()
        .open_context_menu(Uuid::from_u128(1), (200.0, 200.0));
    assert!(app.call_panel().has_open_overlay());
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::F1,
        modifiers: Modifiers::default(),
        physical_key: Some(HotkeyKey::F1),
    });
    assert!(
        app.settings_modal().is_open(),
        "unbound F1 without modifiers must open Settings"
    );
    assert!(
        !app.call_panel().has_open_overlay(),
        "opening Settings via F1 must dismiss open call_panel overlays"
    );
}

#[test]
fn audio_tab_displays_ptt_duplicate_warning_without_overlap() {
    let mut snap = base_snapshot();
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.hotkeys = Some(GlobalHotkeysConfig {
        push_to_talk: Some(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        }),
        toggle_mute: Some(HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet {
                ctrl: true,
                ..ModifierSet::default()
            },
        }),
        toggle_deafen: None,
    });

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    let _ = render_once(&mut app);
    let mic_y_before = app
        .settings_modal()
        .layout()
        .mic_test_rect
        .expect("mic_test_rect before warning")
        .y;

    // Click PTT capture button and press Ctrl+M (already bound to ToggleMute) -> sets warning.
    let ptt_btn = app
        .settings_modal()
        .layout()
        .ptt_capture_rect
        .expect("ptt_capture_rect");
    let (px, py) = rect_center(ptt_btn);
    let _ = click_at(&mut app, px, py);
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::M,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        physical_key: Some(HotkeyKey::KeyM),
    });
    assert!(
        app.settings_modal().hotkey_duplicate_warning.is_some(),
        "duplicate PTT capture on AudioVideo tab must set hotkey_duplicate_warning"
    );

    let _ = render_once(&mut app);
    let mic_y_after = app
        .settings_modal()
        .layout()
        .mic_test_rect
        .expect("mic_test_rect after warning")
        .y;
    assert!(
        mic_y_after > mic_y_before + 30.0,
        "mic_test_rect must shift down to make room for duplicate warning banner ({mic_y_before} -> {mic_y_after})"
    );
}
