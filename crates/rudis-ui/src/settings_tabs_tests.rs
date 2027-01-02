use super::*;

fn sample_audio_devices() -> Vec<MediaDevice> {
    vec![
        MediaDevice {
            id: "pulse:source:usb_mic".to_string(),
            name: "USB Mic".to_string(),
            is_default: true,
        },
        MediaDevice {
            id: "pulse:source:easyeffects".to_string(),
            name: "Easy Effects Source".to_string(),
            is_default: false,
        },
    ]
}

#[test]
fn resolve_audio_device_label_shows_unavailable_for_missing_explicit_id() {
    let devices = sample_audio_devices();
    assert_eq!(
        resolve_audio_device_label(&devices, Some("pulse:source:missing"), "Микрофон не найден"),
        UNAVAILABLE_DEVICE_LABEL
    );
    assert_eq!(
        resolve_audio_device_label(&[], Some("pulse:source:missing"), "Микрофон не найден"),
        UNAVAILABLE_DEVICE_LABEL
    );
    assert_eq!(
        resolve_audio_device_label(&devices, Some("pulse:source:usb_mic"), "Микрофон не найден"),
        "USB Mic"
    );
}

#[test]
fn resolve_audio_device_label_maps_none_and_legacy_aliases_to_system() {
    let devices = sample_audio_devices();
    assert_eq!(
        resolve_audio_device_label(&devices, None, "Микрофон не найден"),
        SYSTEM_DEVICE_LABEL
    );
    for legacy in ["default", "pipewire", "pulse"] {
        assert_eq!(
            resolve_audio_device_label(&devices, Some(legacy), "Микрофон не найден"),
            SYSTEM_DEVICE_LABEL
        );
    }
    assert_eq!(
        resolve_audio_device_label(&[], None, "Микрофон не найден"),
        "Микрофон не найден"
    );
}

#[test]
fn notifications_send_diag_log_button_emits_command_and_blocks_while_sending() {
    let mut modal = SettingsModalState::new();
    let btn = Rect::new(100.0, 200.0, 220.0, 32.0);
    modal.layout.send_diag_log_button = Some(btn);
    let click_x = btn.x + btn.w * 0.5;
    let click_y = btn.y + btn.h * 0.5;

    let mut snapshot = AppStateSnapshot::default();
    let mut actions = Vec::new();
    modal.handle_notifications_click(click_x, click_y, &snapshot, &mut actions);
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::SendDiagnosticLog {
            summary: None,
            log_excerpt: None,
        })]
    );

    snapshot.diagnostic_report_status = DiagnosticReportStatus::Sending;
    actions.clear();
    modal.handle_notifications_click(click_x, click_y, &snapshot, &mut actions);
    assert!(
        actions.is_empty(),
        "button click must be ignored while diagnostic log is already sending"
    );

    snapshot.diagnostic_report_status = DiagnosticReportStatus::Failed("timeout".to_owned());
    modal.handle_notifications_click(click_x, click_y, &snapshot, &mut actions);
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::SendDiagnosticLog {
            summary: None,
            log_excerpt: None,
        })]
    );
}

#[test]
fn admin_create_invite_double_click_emits_single_command_until_snapshot_updates() {
    use chrono::Utc;
    use rudis_core::ui_contract::AuthPhase;

    let mut modal = SettingsModalState::new();
    let btn = Rect::new(120.0, 260.0, 204.0, 32.0);
    modal.layout.admin_create_invite_rect = Some(btn);
    let click_x = btn.x + btn.w * 0.5;
    let click_y = btn.y + btn.h * 0.5;

    let mut snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(UserDto {
            id: Uuid::new_v4(),
            username: Some("admin".to_string()),
            display_name: "Admin".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }),
        ..AppStateSnapshot::default()
    };

    let expected_cmd = UiAction::Core(CoreCommand::AdminCreateInvite(CreateInviteRequest {
        max_uses: Some(1),
        expires_in_hours: Some(24),
    }));

    // Two consecutive clicks emit exactly one AdminCreateInvite.
    let mut actions = Vec::new();
    modal.handle_admin_click(click_x, click_y, &snapshot, &mut actions);
    modal.handle_admin_click(click_x, click_y, &snapshot, &mut actions);
    assert_eq!(actions, vec![expected_cmd.clone()]);
    assert!(modal.is_admin_create_invite_pending());

    // Unchanged snapshot keeps the button guarded.
    modal.sync_from_snapshot(&snapshot);
    actions.clear();
    modal.handle_admin_click(click_x, click_y, &snapshot, &mut actions);
    assert!(actions.is_empty());

    // Once the created invite lands in the snapshot, a new click is allowed.
    snapshot.last_created_invite_plaintext = Some("INVITE-1234".to_string());
    modal.sync_from_snapshot(&snapshot);
    assert!(!modal.is_admin_create_invite_pending());
    modal.handle_admin_click(click_x, click_y, &snapshot, &mut actions);
    assert_eq!(actions, vec![expected_cmd.clone()]);

    // A failure status banner also clears the pending guard so the admin can retry.
    snapshot.status_banner = Some("Failed to create invite: timeout".to_string());
    snapshot.status_banner_seq = 1;
    modal.sync_from_snapshot(&snapshot);
    assert!(!modal.is_admin_create_invite_pending());
    actions.clear();
    modal.handle_admin_click(click_x, click_y, &snapshot, &mut actions);
    assert_eq!(actions, vec![expected_cmd]);
}

#[test]
fn notifications_tab_shows_and_toggles_minimize_to_tray() {
    let snapshot = AppStateSnapshot::default();
    let mut modal = SettingsModalState::new();
    let _ = modal.open_on_tab(
        crate::settings_modal::SettingsTab::NotificationsTray,
        &snapshot,
    );

    let mut ts = TextSystem::without_fallback();
    let vp = crate::Viewport::new(1280, 720, 1.0);
    modal.compute_layout(&snapshot, &mut ts, vp);

    let tray_rect = modal
        .layout
        .toggle_tray_rect
        .expect("minimize-to-tray toggle must be laid out and rendered");
    assert!(modal.layout.toggle_notifications_rect.is_some());
    assert!(modal.layout.toggle_sounds_rect.is_some());
    assert!(modal.layout.toggle_autoscroll_rect.is_some());
    assert!(modal.layout.toggle_telemetry_rect.is_some());
    assert!(modal.layout.toggle_gif_metadata_rect.is_some());

    let mut actions = Vec::new();
    modal.handle_notifications_click(
        tray_rect.x + tray_rect.w * 0.5,
        tray_rect.y + tray_rect.h * 0.5,
        &snapshot,
        &mut actions,
    );
    let mut expected = snapshot.settings.clone();
    expected.minimize_to_tray = !expected.minimize_to_tray;
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
            expected
        )))]
    );
}
