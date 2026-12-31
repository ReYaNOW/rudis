use super::*;
use crate::hotkeys::PlatformModifierSet;

fn full_hotkeys_config() -> PlatformHotkeysConfig {
    PlatformHotkeysConfig {
        push_to_talk: Some(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::KeyV,
            modifiers: PlatformModifierSet::default(),
        }),
        toggle_mute: Some(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::KeyM,
            modifiers: PlatformModifierSet {
                ctrl: true,
                ..PlatformModifierSet::default()
            },
        }),
        toggle_deafen: Some(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::KeyD,
            modifiers: PlatformModifierSet {
                ctrl: true,
                shift: true,
                ..PlatformModifierSet::default()
            },
        }),
    }
}

#[test]
fn linux_evdev_keycode_mapping_layout_independent() {
    // Physical X11 keycodes: evdev = detail - 8 (independent of Russian/Latin layout).
    assert_eq!(
        x11_detail_to_key_input(47 + 8),
        Some(LinuxKeyInput::Key(PlatformHotkeyKey::KeyV))
    );
    assert_eq!(
        x11_detail_to_key_input(50 + 8),
        Some(LinuxKeyInput::Key(PlatformHotkeyKey::KeyM))
    );
    assert_eq!(
        x11_detail_to_key_input(29 + 8),
        Some(LinuxKeyInput::Modifier(ModifierKey::LeftCtrl))
    );
    assert_eq!(
        x11_detail_to_key_input(125 + 8),
        Some(LinuxKeyInput::Modifier(ModifierKey::LeftSuper))
    );
    assert_eq!(
        x11_detail_to_key_input(183 + 8),
        Some(LinuxKeyInput::Key(PlatformHotkeyKey::F13))
    );
    assert_eq!(
        x11_detail_to_key_input(194 + 8),
        Some(LinuxKeyInput::Key(PlatformHotkeyKey::F24))
    );

    // X11 XI2 side mouse buttons: 8 -> Mouse4, 9 -> Mouse5.
    assert_eq!(x11_button_to_hotkey_key(8), Some(PlatformHotkeyKey::Mouse4));
    assert_eq!(x11_button_to_hotkey_key(9), Some(PlatformHotkeyKey::Mouse5));
    assert_eq!(x11_button_to_hotkey_key(1), None);
    assert_eq!(x11_button_to_hotkey_key(0), None);
    assert_eq!(x11_button_to_hotkey_key(42), None);

    // Negative cases: detail < 8 underflow and unknown evdev code.
    assert_eq!(x11_detail_to_key_input(0), None);
    assert_eq!(x11_detail_to_key_input(7), None);
    assert_eq!(x11_detail_to_key_input(9999), None);
}

#[test]
fn linux_session_selector_prefers_wayland_then_x11_then_unavailable() {
    assert_eq!(
        select_linux_session(Some("wayland-0"), Some(":0")),
        LinuxSessionKind::WaylandPortal
    );
    assert_eq!(
        select_linux_session(Some("wayland-1"), None),
        LinuxSessionKind::WaylandPortal
    );
    assert_eq!(
        select_linux_session(None, Some(":0")),
        LinuxSessionKind::X11Xi2
    );
    assert_eq!(
        select_linux_session(Some("  "), Some(":1")),
        LinuxSessionKind::X11Xi2
    );
    assert_eq!(
        select_linux_session(Some(""), Some("  ")),
        LinuxSessionKind::Unavailable
    );
    assert_eq!(
        select_linux_session(None, None),
        LinuxSessionKind::Unavailable
    );
}

#[test]
fn wayland_portal_trigger_formatting_and_v1_v2_rebind_state() {
    assert_eq!(
        format_xdg_preferred_trigger(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::KeyV,
            modifiers: PlatformModifierSet::default(),
        }),
        Some("v".to_string())
    );
    assert_eq!(
        format_xdg_preferred_trigger(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::KeyM,
            modifiers: PlatformModifierSet {
                ctrl: true,
                shift: true,
                ..PlatformModifierSet::default()
            },
        }),
        Some("CTRL+SHIFT+m".to_string())
    );
    assert_eq!(
        format_xdg_preferred_trigger(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::F13,
            modifiers: PlatformModifierSet {
                alt: true,
                super_key: true,
                ..PlatformModifierSet::default()
            },
        }),
        Some("ALT+LOGO+F13".to_string())
    );
    assert_eq!(
        format_xdg_preferred_trigger(PlatformHotkeyBinding {
            key: PlatformHotkeyKey::Mouse4,
            modifiers: PlatformModifierSet::default(),
        }),
        None
    );

    // Negative cases: empty/malformed shortcut IDs and empty triggers are ignored.
    assert_eq!(parse_xdg_shortcut_id(""), None);
    assert_eq!(parse_xdg_shortcut_id("unknown_action"), None);
    assert_eq!(
        parse_bound_actions_from_portal([
            ("push_to_talk", "Ctrl+V"),
            ("toggle_mute", "   "),
            ("", "Ctrl+M"),
            ("bogus", "Ctrl+D"),
            ("toggle_deafen", "Ctrl+Shift+D"),
        ]),
        vec![
            PlatformHotkeyAction::PushToTalk,
            PlatformHotkeyAction::ToggleDeafen,
        ]
    );

    // Portal v2 lifecycle: initial ListShortcuts empty -> BindInCurrentSession -> ConfigureShortcutsV2.
    let mut v2 = WaylandPortalState::new(2, full_hotkeys_config());
    assert_eq!(
        v2.plan_configure_action(),
        PortalConfigureOp::BindInCurrentSession
    );
    assert_eq!(
        v2.on_list_shortcuts([]),
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: Vec::new(),
            needs_configuration: true,
        }
    );
    assert_eq!(
        v2.plan_configure_action(),
        PortalConfigureOp::BindInCurrentSession
    );
    assert_eq!(
        v2.on_bind_shortcuts([("push_to_talk", "V")]),
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::PushToTalk],
            needs_configuration: false,
        }
    );
    assert_eq!(
        v2.plan_configure_action(),
        PortalConfigureOp::ConfigureShortcutsV2
    );

    // Portal v1 lifecycle: after first bind -> RecreateSessionAndBind.
    let mut v1 = WaylandPortalState::new(1, full_hotkeys_config());
    assert_eq!(
        v1.plan_configure_action(),
        PortalConfigureOp::BindInCurrentSession
    );
    let _ = v1.on_list_shortcuts([("push_to_talk", "V")]);
    assert_eq!(
        v1.plan_configure_action(),
        PortalConfigureOp::RecreateSessionAndBind
    );

    // Recreating a v1 session while PTT is active emits ForcePttRelease.
    assert_eq!(
        v1.on_activated(WAYLAND_SHORTCUT_ID_PTT),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk
        )]
    );
    assert_eq!(
        v1.on_session_recreating(),
        vec![PlatformHotkeyEvent::ForcePttRelease]
    );
    assert!(v1.on_session_recreating().is_empty());

    // Removing Push-to-Talk in ShortcutsChanged while PTT is active emits ForcePttRelease.
    assert_eq!(
        v1.on_activated(WAYLAND_SHORTCUT_ID_PTT),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk
        )]
    );
    let (status_still_bound, events_still_bound) =
        v1.on_shortcuts_changed([(WAYLAND_SHORTCUT_ID_PTT, "V")]);
    assert_eq!(
        status_still_bound,
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::PushToTalk],
            needs_configuration: false,
        }
    );
    assert!(events_still_bound.is_empty());

    let (status_removed, events_removed) =
        v1.on_shortcuts_changed([(WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M")]);
    assert_eq!(
        status_removed,
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::ToggleMute],
            needs_configuration: false,
        }
    );
    assert_eq!(events_removed, vec![PlatformHotkeyEvent::ForcePttRelease]);

    // Failsafe F4: pausing or losing portal connection while PTT is active emits ForcePttRelease.
    assert_eq!(
        v2.on_activated(WAYLAND_SHORTCUT_ID_PTT),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk
        )]
    );
    assert_eq!(
        v2.on_set_paused(true),
        vec![PlatformHotkeyEvent::ForcePttRelease]
    );
    assert!(v2.on_set_paused(false).is_empty());
    assert_eq!(
        v2.on_activated(WAYLAND_SHORTCUT_ID_PTT),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk
        )]
    );
    assert_eq!(
        v2.on_connection_lost(),
        vec![
            PlatformHotkeyEvent::ForcePttRelease,
            PlatformHotkeyEvent::StatusChanged(PlatformHotkeyBackendStatus::Unavailable),
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wayland_shared_pause_and_connection_lost_no_duplicates_or_leaked_events() {
    // Case A: connection lost emits exactly one ForcePttRelease and one Unavailable status.
    let shared = Arc::new(Mutex::new(WaylandShared {
        status: PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::PushToTalk],
            needs_configuration: false,
        },
        events: Vec::new(),
        config: full_hotkeys_config(),
        ptt_active: true,
        paused: false,
    }));
    let mut state = WaylandPortalState::new(2, full_hotkeys_config());
    let _ = state.on_bind_shortcuts([(WAYLAND_SHORTCUT_ID_PTT, "V")]);
    let _ = state.on_activated(WAYLAND_SHORTCUT_ID_PTT);

    let events = state.on_connection_lost();
    push_wayland_events(&shared, events);
    // Even if mark_wayland_unavailable runs afterwards, status/PTT are already settled.
    mark_wayland_unavailable(&shared);

    let guard = shared.lock().unwrap();
    assert_eq!(guard.status, PlatformHotkeyBackendStatus::Unavailable);
    assert!(!guard.ptt_active);
    assert_eq!(
        guard.events,
        vec![
            PlatformHotkeyEvent::ForcePttRelease,
            PlatformHotkeyEvent::StatusChanged(PlatformHotkeyBackendStatus::Unavailable),
        ]
    );
    drop(guard);

    // Case B: set_paused(true) drops racing Activated events and does not duplicate ForcePttRelease.
    let shared = Arc::new(Mutex::new(WaylandShared {
        status: PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![
                PlatformHotkeyAction::PushToTalk,
                PlatformHotkeyAction::ToggleMute,
            ],
            needs_configuration: false,
        },
        events: Vec::new(),
        config: full_hotkeys_config(),
        ptt_active: true,
        paused: false,
    }));
    let mut state = WaylandPortalState::new(2, full_hotkeys_config());
    let _ = state.on_bind_shortcuts([
        (WAYLAND_SHORTCUT_ID_PTT, "V"),
        (WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M"),
    ]);
    let _ = state.on_activated(WAYLAND_SHORTCUT_ID_PTT);

    apply_wayland_set_paused(&shared, true);

    let racing_mute = state.on_activated(WAYLAND_SHORTCUT_ID_MUTE);
    push_wayland_events(&shared, racing_mute);
    let racing_deactivated = state.on_deactivated(WAYLAND_SHORTCUT_ID_PTT);
    push_wayland_events(&shared, racing_deactivated);
    let pause_events = state.on_set_paused(true);
    push_wayland_events(&shared, pause_events);

    let guard = shared.lock().unwrap();
    assert!(!guard.ptt_active);
    assert_eq!(guard.events, vec![PlatformHotkeyEvent::ForcePttRelease]);
}

#[test]
fn wayland_portal_filters_cleared_bindings_and_releases_active_ptt() {
    let mut state = WaylandPortalState::new(2, full_hotkeys_config());
    let _ = state.on_bind_shortcuts([
        (WAYLAND_SHORTCUT_ID_PTT, "V"),
        (WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M"),
        (WAYLAND_SHORTCUT_ID_DEAFEN, "Ctrl+Shift+D"),
    ]);

    assert_eq!(
        state.on_activated(WAYLAND_SHORTCUT_ID_PTT),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk
        )]
    );

    // Clearing push_to_talk while PTT is active emits ForcePttRelease.
    let cleared_ptt_cfg = PlatformHotkeysConfig {
        push_to_talk: None,
        ..full_hotkeys_config()
    };
    assert_eq!(
        state.on_update_config(cleared_ptt_cfg.clone()),
        vec![PlatformHotkeyEvent::ForcePttRelease]
    );
    // Repeated config update with push_to_talk still None does not duplicate ForcePttRelease.
    assert!(state.on_update_config(cleared_ptt_cfg).is_empty());

    // Portal events for the cleared PTT binding are ignored.
    assert!(state.on_activated(WAYLAND_SHORTCUT_ID_PTT).is_empty());
    assert!(state.on_deactivated(WAYLAND_SHORTCUT_ID_PTT).is_empty());

    // ToggleMute still works until it is also cleared.
    assert_eq!(
        state.on_activated(WAYLAND_SHORTCUT_ID_MUTE),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute
        )]
    );
    let only_deafen_cfg = PlatformHotkeysConfig {
        push_to_talk: None,
        toggle_mute: None,
        toggle_deafen: full_hotkeys_config().toggle_deafen,
    };
    assert!(state.on_update_config(only_deafen_cfg).is_empty());
    assert!(state.on_activated(WAYLAND_SHORTCUT_ID_MUTE).is_empty());
    assert!(state.on_deactivated(WAYLAND_SHORTCUT_ID_MUTE).is_empty());
    assert_eq!(
        state.on_activated(WAYLAND_SHORTCUT_ID_DEAFEN),
        vec![PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen
        )]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wayland_shared_update_config_drops_racing_cleared_events_without_duplicate_release() {
    let shared = Arc::new(Mutex::new(WaylandShared {
        status: PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![
                PlatformHotkeyAction::PushToTalk,
                PlatformHotkeyAction::ToggleMute,
            ],
            needs_configuration: false,
        },
        events: Vec::new(),
        config: full_hotkeys_config(),
        ptt_active: true,
        paused: false,
    }));
    let mut state = WaylandPortalState::new(2, full_hotkeys_config());
    let _ = state.on_bind_shortcuts([
        (WAYLAND_SHORTCUT_ID_PTT, "V"),
        (WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M"),
    ]);
    let _ = state.on_activated(WAYLAND_SHORTCUT_ID_PTT);

    // UI thread clears PTT and Mute before the portal loop processes UpdateConfig.
    let cleared_cfg = PlatformHotkeysConfig::default();
    apply_wayland_update_config(&shared, cleared_cfg.clone());

    // Racing portal events arriving before UpdateConfig are dropped by WaylandShared.
    let racing_mute = state.on_activated(WAYLAND_SHORTCUT_ID_MUTE);
    push_wayland_events(&shared, racing_mute);
    let racing_deactivated = state.on_deactivated(WAYLAND_SHORTCUT_ID_PTT);
    push_wayland_events(&shared, racing_deactivated);
    let update_events = state.on_update_config(cleared_cfg);
    push_wayland_events(&shared, update_events);

    let guard = shared.lock().unwrap();
    assert!(!guard.ptt_active);
    assert_eq!(guard.events, vec![PlatformHotkeyEvent::ForcePttRelease]);
}
