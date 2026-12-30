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
