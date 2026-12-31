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
