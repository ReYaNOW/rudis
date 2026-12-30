use rudis_platform::notify::{CapturedNotification, DesktopNotifier};
use rudis_platform::sound::SoundPlayer;
use rudis_platform::tray::TrayHandle;
use rudis_platform::{ExternalRequest, ExternalRequestLog, open_url};
use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn open_url_allows_http_and_https_only() {
    let mut log = ExternalRequestLog::new(true);

    open_url(log.sink(), "http://example.com/path?a=1").expect("http must be allowed");
    assert_eq!(
        log.take(),
        Some(ExternalRequest::OpenUrl(
            "http://example.com/path?a=1".to_string()
        ))
    );

    open_url(log.sink(), "https://rudis.example/chat").expect("https must be allowed");
    assert_eq!(
        log.take(),
        Some(ExternalRequest::OpenUrl(
            "https://rudis.example/chat".to_string()
        ))
    );
}

#[test]
fn open_url_rejects_file_smb_and_custom_schemes() {
    let mut log = ExternalRequestLog::new(true);

    let rejected = [
        "file:///etc/passwd",
        "smb://host/share",
        "ms-msdt:foo",
        "javascript:alert(1)",
        "mailto:user@example.com",
        "",
        "not a url",
    ];

    for url in rejected {
        let err = open_url(log.sink(), url).expect_err("non-http(s) URL must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "url={url:?}");
        assert_eq!(
            log.take(),
            None,
            "rejected url={url:?} must not reach ExternalRequestLog"
        );
    }
}

#[test]
fn tray_degrades_gracefully_in_headless() {
    let tray = TrayHandle::headless("Rudis");
    assert!(!tray.is_active());
    assert_eq!(tray.poll_command(), None);
    tray.set_tooltip("Rudis");
    tray.set_unread_badge(5);
    tray.set_unread_badge(0);
}

#[test]
fn notifier_captures_in_headless_mode() {
    let notifier = DesktopNotifier::headless("Rudis");
    assert!(notifier.is_intercepted());

    notifier
        .notify("New message", "Hello from Rudis")
        .expect("headless notify must succeed");

    let captured = notifier.take_captured();
    assert_eq!(
        captured,
        vec![CapturedNotification {
            title: "New message".to_string(),
            body: "Hello from Rudis".to_string(),
        }]
    );
    assert!(notifier.captured().is_empty());
}

#[test]
fn sound_player_noop_in_headless_and_cancel_flag_stops_ringtone() {
    let player = SoundPlayer::headless();
    assert!(player.is_headless());

    player.play_message_sound();

    let cancel = player.start_ringtone();
    assert!(!cancel.load(Ordering::Acquire));
    assert!(player.is_ringtone_active());

    player.stop_ringtone();
    assert!(cancel.load(Ordering::Acquire));
    assert!(!player.is_ringtone_active());
}

#[test]
fn sound_player_handles_missing_audio_device_without_panic() {
    let player = SoundPlayer::new();
    player.play_message_sound();

    let cancel = player.start_ringtone();
    assert!(!cancel.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(30));

    player.stop_ringtone();
    assert!(cancel.load(Ordering::Acquire));
    assert!(!player.is_ringtone_active());
}
