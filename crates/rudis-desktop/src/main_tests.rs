use super::*;
use rudis_core::ui_contract::{AuthPhase, UpdateOfferView, UpdateUiState};
use rudis_draw::{Rect, palette};

fn sample_offer(mandatory: bool) -> UpdateOfferView {
    UpdateOfferView {
        current_version: "0.1.0".to_string(),
        latest_version: "0.2.0".to_string(),
        min_supported_version: mandatory.then(|| "0.2.0".to_string()),
        release_notes: Some("Bug fixes".to_string()),
        size_bytes: 18 * 1024 * 1024,
        source_host: "rudis.wexy-dev.ru".to_string(),
        download_host: "rudis.wexy-dev.ru".to_string(),
        mandatory,
        can_switch_server: true,
    }
}

#[test]
fn cli_args_parse_defaults_and_smoke_exit_forms() {
    let default = parse_cli_args(["rudis-desktop"]).unwrap();
    assert_eq!(
        default,
        DesktopLaunchMode::Normal {
            config: DesktopConfig::default(),
            cleanup_update: None,
        }
    );

    let separate = parse_cli_args(["rudis-desktop", "--smoke-exit-ms", "250"]).unwrap();
    assert_eq!(
        separate,
        DesktopLaunchMode::Normal {
            config: DesktopConfig {
                smoke_exit_ms: Some(250),
                ..DesktopConfig::default()
            },
            cleanup_update: None,
        }
    );

    let inline = parse_cli_args(["rudis-desktop", "--smoke-exit-ms=0"]).unwrap();
    assert_eq!(
        inline,
        DesktopLaunchMode::Normal {
            config: DesktopConfig {
                smoke_exit_ms: Some(0),
                ..DesktopConfig::default()
            },
            cleanup_update: None,
        }
    );

    assert!(parse_cli_args(["rudis-desktop", "--smoke-exit-ms"]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--smoke-exit-ms=abc"]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--unknown"]).is_err());
}

#[test]
fn parse_cli_args_apply_update_and_apply_installer_modes() {
    let apply_update = parse_cli_args([
        "rudis-desktop",
        "--apply-update",
        "--wait-stdin",
        "--source-dir",
        "/tmp/stage-1",
        "--target-dir",
        "/opt/rudis",
        "--relaunch",
    ])
    .unwrap();
    assert_eq!(
        apply_update,
        DesktopLaunchMode::ApplyUpdate {
            source_dir: PathBuf::from("/tmp/stage-1"),
            target_dir: PathBuf::from("/opt/rudis"),
            wait_stdin: true,
            relaunch: true,
        }
    );

    let apply_installer = parse_cli_args([
        "rudis-desktop",
        "--apply-installer",
        "--wait-stdin",
        "--installer",
        "C:\\cache\\updates\\stage\\Rudis-Setup.exe",
        "--target-dir",
        "C:\\Program Files\\Rudis",
        "--relaunch",
    ])
    .unwrap();
    assert_eq!(
        apply_installer,
        DesktopLaunchMode::ApplyInstaller {
            installer: PathBuf::from("C:\\cache\\updates\\stage\\Rudis-Setup.exe"),
            target_dir: PathBuf::from("C:\\Program Files\\Rudis"),
            wait_stdin: true,
            relaunch: true,
        }
    );

    assert!(parse_cli_args(["rudis-desktop", "--apply-update"]).is_err());
    assert!(
        parse_cli_args([
            "rudis-desktop",
            "--apply-update",
            "--source-dir",
            "/tmp/stage-1",
        ])
        .is_err()
    );
    assert!(
        parse_cli_args([
            "rudis-desktop",
            "--apply-installer",
            "--target-dir",
            "/opt/rudis",
        ])
        .is_err()
    );
    assert!(
        parse_cli_args([
            "rudis-desktop",
            "--apply-update",
            "--apply-installer",
            "--source-dir",
            "/a",
            "--installer",
            "/b",
            "--target-dir",
            "/c",
        ])
        .is_err()
    );

    let err = parse_cli_args([
        "rudis-desktop",
        "--apply-update",
        "--source-dir",
        "/tmp/stage-1",
        "--target-dir",
        "/opt/rudis",
        "--relaunch",
    ])
    .unwrap_err();
    assert!(err.contains("--wait-stdin"), "unexpected error: {err}");

    let err = parse_cli_args([
        "rudis-desktop",
        "--apply-installer",
        "--installer",
        "C:\\cache\\updates\\stage\\Rudis-Setup.exe",
        "--target-dir",
        "C:\\Program Files\\Rudis",
        "--relaunch",
    ])
    .unwrap_err();
    assert!(err.contains("--wait-stdin"), "unexpected error: {err}");
}

#[test]
fn parse_cli_args_cleanup_update_and_smoke_exit_ms() {
    let cleanup_with_smoke = parse_cli_args([
        "rudis-desktop",
        "--cleanup-update",
        "/tmp/cache/updates/stage-1",
        "--smoke-exit-ms",
        "500",
    ])
    .unwrap();
    assert_eq!(
        cleanup_with_smoke,
        DesktopLaunchMode::Normal {
            config: DesktopConfig {
                smoke_exit_ms: Some(500),
                ..DesktopConfig::default()
            },
            cleanup_update: Some(PathBuf::from("/tmp/cache/updates/stage-1")),
        }
    );

    let inline_cleanup = parse_cli_args([
        "rudis-desktop",
        "--cleanup-update=/tmp/cache/updates/stage-2",
    ])
    .unwrap();
    assert_eq!(
        inline_cleanup,
        DesktopLaunchMode::Normal {
            config: DesktopConfig::default(),
            cleanup_update: Some(PathBuf::from("/tmp/cache/updates/stage-2")),
        }
    );

    assert!(parse_cli_args(["rudis-desktop", "--cleanup-update"]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--cleanup-update="]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--wait-stdin"]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--relaunch"]).is_err());
    assert!(parse_cli_args(["rudis-desktop", "--unknown-flag"]).is_err());
}

#[test]
fn control_flow_policy_waits_when_idle_and_wait_until_when_active() {
    let now = Instant::now();

    // Pure idle returns ControlFlow::Wait (~0% idle CPU).
    assert_eq!(
        compute_control_flow(now, ControlFlowInputs::default()),
        ControlFlow::Wait
    );

    // Active video schedules WaitUntil at VIDEO_FRAME_INTERVAL.
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                active_video: true,
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::WaitUntil(now + VIDEO_FRAME_INTERVAL)
    );

    // Active call schedules WaitUntil at CALL_TICK_INTERVAL.
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                active_call: true,
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::WaitUntil(now + CALL_TICK_INTERVAL)
    );

    // Cursor blink schedules WaitUntil at CURSOR_BLINK_INTERVAL.
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                cursor_blink_active: true,
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::WaitUntil(now + CURSOR_BLINK_INTERVAL)
    );

    // Stored next_*_tick deadlines take precedence over now + INTERVAL.
    let saved_tick = now + Duration::from_millis(7);
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                active_call: true,
                next_call_tick: Some(saved_tick),
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::WaitUntil(saved_tick)
    );

    // Active smooth animation uses ControlFlow::Poll to avoid Windows 15.6ms timer jitter.
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                poll_animation: true,
                next_timer: Some(now + Duration::from_millis(50)),
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::Poll
    );

    // Explicit timer / smoke deadline chooses the earliest deadline.
    let soon = now + Duration::from_millis(5);
    assert_eq!(
        compute_control_flow(
            now,
            ControlFlowInputs {
                active_video: true,
                active_call: true,
                cursor_blink_active: true,
                next_timer: Some(now + Duration::from_millis(250)),
                smoke_deadline: Some(soon),
                ..ControlFlowInputs::default()
            }
        ),
        ControlFlow::WaitUntil(soon)
    );
}

#[test]
fn close_requested_exits_when_tray_unavailable_even_if_minimize_enabled() {
    let idle = UpdateUiState::Idle;
    assert_eq!(
        decide_close_action(true, true, AuthPhase::Authenticated, &idle),
        CloseAction::MinimizeToTray
    );
    assert_eq!(
        decide_close_action(true, false, AuthPhase::Authenticated, &idle),
        CloseAction::Exit
    );
    assert_eq!(
        decide_close_action(false, true, AuthPhase::Authenticated, &idle),
        CloseAction::Exit
    );
    assert_eq!(
        decide_close_action(false, false, AuthPhase::Authenticated, &idle),
        CloseAction::Exit
    );
}

#[test]
fn close_policy_blocks_during_verifying_and_installing() {
    let verifying = UpdateUiState::Verifying {
        info: sample_offer(false),
    };
    let installing = UpdateUiState::Installing {
        info: sample_offer(true),
    };
    let downloading = UpdateUiState::Downloading {
        info: sample_offer(false),
        downloaded_bytes: 512,
        total_bytes: 1024,
    };
    let ready = UpdateUiState::ReadyToRestart {
        info: sample_offer(true),
    };
    let failed = UpdateUiState::Failed {
        info: sample_offer(false),
        message: "checksum mismatch".to_string(),
    };

    for state in [&verifying, &installing] {
        assert_eq!(
            decide_close_action(true, true, AuthPhase::Authenticated, state),
            CloseAction::Ignore
        );
        assert_eq!(
            decide_close_action(false, false, AuthPhase::LoggedOut, state),
            CloseAction::Ignore
        );
        assert!(should_ignore_tray_quit(state));
    }

    for state in [&UpdateUiState::Idle, &downloading, &ready, &failed] {
        assert!(!should_ignore_tray_quit(state));
    }
}

#[test]
fn close_policy_exits_without_tray_on_mandatory_logged_out_and_respects_minimize_to_tray() {
    let mandatory_available = UpdateUiState::Available {
        info: sample_offer(true),
        dismissed: false,
    };
    let mandatory_unsupported = UpdateUiState::MandatoryUnsupported {
        current_version: "0.1.0".to_string(),
        latest_version: "0.2.0".to_string(),
        min_supported_version: Some("0.2.0".to_string()),
        release_notes: None,
        source_host: "rudis.wexy-dev.ru".to_string(),
        can_switch_server: true,
    };
    let optional_available = UpdateUiState::Available {
        info: sample_offer(false),
        dismissed: false,
    };

    assert_eq!(
        decide_close_action(true, true, AuthPhase::LoggedOut, &mandatory_available),
        CloseAction::Exit
    );
    assert_eq!(
        decide_close_action(true, true, AuthPhase::LoggedOut, &mandatory_unsupported),
        CloseAction::Exit
    );
    assert_eq!(
        decide_close_action(true, true, AuthPhase::Authenticated, &optional_available),
        CloseAction::MinimizeToTray
    );
    assert_eq!(
        decide_close_action(false, true, AuthPhase::Authenticated, &optional_available),
        CloseAction::Exit
    );
}

#[test]
fn call_exit_transition_reclaims_draw_list_buffers() {
    let mut list = DrawList::new();
    list.begin(1280, 720, 1.0, Some(palette::BG));
    for i in 0..256 {
        list.rect(Rect::new(i as f32, 0.0, 4.0, 4.0), palette::ACCENT);
    }
    let mut was_in_call = false;
    assert!(!handle_call_exit_reclamation(
        &mut was_in_call,
        true,
        &mut list
    ));
    assert!(was_in_call);

    assert!(!handle_call_exit_reclamation(
        &mut was_in_call,
        true,
        &mut list
    ));
    assert!(handle_call_exit_reclamation(
        &mut was_in_call,
        false,
        &mut list
    ));
    assert!(!was_in_call);
    assert!(!handle_call_exit_reclamation(
        &mut was_in_call,
        false,
        &mut list
    ));
}

#[test]
fn hidden_to_tray_idle_uses_control_flow_wait_without_polling() {
    let now = Instant::now();
    let idle_hidden = control_flow_inputs_for_state(true, None, None, None, None);
    assert_eq!(compute_control_flow(now, idle_hidden), ControlFlow::Wait);

    let hidden_with_inactive_render = control_flow_inputs_for_state(
        true,
        Some(now + VIDEO_FRAME_INTERVAL),
        Some(now + CALL_TICK_INTERVAL),
        Some(now + CURSOR_BLINK_INTERVAL),
        None,
    );
    assert_eq!(
        compute_control_flow(now, hidden_with_inactive_render),
        ControlFlow::Wait
    );
}

#[test]
fn mouse_wheel_scroll_delta_inverts_y_to_positive_down() {
    // Wheel down in winit is negative Y -> positive delta_y_dp in rudis-ui.
    assert_eq!(SCROLL_LINE_STEP_DP, 104.0);
    let (dx, dy) = translate_scroll_delta(MouseScrollDelta::LineDelta(1.0, -2.0), 1.0);
    assert_eq!(dx, SCROLL_LINE_STEP_DP);
    assert_eq!(dy, 2.0 * SCROLL_LINE_STEP_DP);

    // Wheel up in winit is positive Y -> negative delta_y_dp in rudis-ui.
    let (px, py) = translate_scroll_delta(
        MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(10.0, 20.0)),
        2.0,
    );
    assert_eq!(px, 5.0);
    assert_eq!(py, -10.0);
}

#[test]
fn read_picked_file_event_enforces_size_limit_and_reports_errors() {
    let dir = std::env::temp_dir().join(format!("rudis-pick-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let chat_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();

    let small_path = dir.join("small.txt");
    std::fs::write(&small_path, b"hello").unwrap();
    let ok = read_picked_file_event(
        FilePickMode::File,
        &small_path,
        16,
        Some(chat_id),
        Some(user_id),
    )
    .expect("file within limit should succeed");
    match ok {
        DesktopUserEvent::FilePicked {
            expected_user_id,
            target_chat_id,
            mode,
            filename,
            bytes,
            ..
        } => {
            assert_eq!(expected_user_id, Some(user_id));
            assert_eq!(target_chat_id, Some(chat_id));
            assert_eq!(mode, FilePickMode::File);
            assert_eq!(filename, "small.txt");
            assert_eq!(bytes, b"hello");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let dir_err =
        read_picked_file_event(FilePickMode::File, &dir, 16, Some(chat_id), Some(user_id))
            .expect_err("directory must be rejected");
    assert!(
        !dir_err.is_empty(),
        "directory rejection must return a non-empty error message"
    );

    let big_path = dir.join("big.bin");
    std::fs::write(&big_path, vec![0u8; 32]).unwrap();
    let err = read_picked_file_event(
        FilePickMode::File,
        &big_path,
        16,
        Some(chat_id),
        Some(user_id),
    )
    .expect_err("oversized file must be rejected before reading");
    assert!(err.contains("слишком большой"), "unexpected error: {err}");
    assert!(err.contains("32 Б"), "unexpected error: {err}");
    assert!(err.contains("16 Б"), "unexpected error: {err}");
    assert!(!err.contains("байт"), "unexpected raw bytes suffix: {err}");

    let missing_path = dir.join("does-not-exist.bin");
    let missing_err = read_picked_file_event(
        FilePickMode::File,
        &missing_path,
        16,
        Some(chat_id),
        Some(user_id),
    )
    .expect_err("missing file must return an error");
    assert!(
        missing_err.contains("Не удалось прочитать файл"),
        "unexpected error: {missing_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn is_expected_authenticated_user_rejects_logout_and_account_switch() {
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();

    assert!(is_expected_authenticated_user(
        AuthPhase::Authenticated,
        Some(user_a),
        Some(user_a),
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::LoggedOut,
        Some(user_a),
        Some(user_a),
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::Authenticating,
        Some(user_a),
        Some(user_a),
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::Authenticated,
        None,
        Some(user_a),
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::Authenticated,
        Some(user_b),
        Some(user_a),
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::Authenticated,
        Some(user_a),
        None,
    ));
    assert!(!is_expected_authenticated_user(
        AuthPhase::Authenticated,
        None,
        None,
    ));
}

#[test]
fn encode_clipboard_image_event_rejects_oversized_pixel_count_before_png_encoding() {
    let chat_id = Uuid::new_v4();
    // 10_000 x 6_000 = 60_000_000 > MAX_UPLOAD_IMAGE_PIXELS (50_000_000).
    // Empty RGBA buffer proves rejection happens before PNG encoding.
    let err = crate::clipboard_worker::encode_clipboard_image_event(
        10_000,
        6_000,
        &[],
        DEFAULT_MAX_ATTACHMENT_BYTES,
        Some(chat_id),
        Some(Uuid::new_v4()),
    )
    .expect_err("image above MAX_UPLOAD_IMAGE_PIXELS must fail before PNG encoding");
    assert!(
        err.contains("слишком большое"),
        "unexpected error for oversized clipboard image: {err}"
    );
}

#[test]
fn ui_zoom_steps_and_reset_to_default() {
    assert!((apply_zoom_step(1.25, UiZoomAction::Reset) - DEFAULT_UI_ZOOM).abs() < 1e-6);
    assert!((DEFAULT_UI_ZOOM - 1.07).abs() < 1e-6);
    let zoomed_in = apply_zoom_step(DEFAULT_UI_ZOOM, UiZoomAction::ZoomIn);
    assert!((zoomed_in - 1.12).abs() < 1e-6);
    let back = apply_zoom_step(zoomed_in, UiZoomAction::ZoomOut);
    assert!((back - DEFAULT_UI_ZOOM).abs() < 1e-6);
    let zoomed_out = apply_zoom_step(DEFAULT_UI_ZOOM, UiZoomAction::ZoomOut);
    assert!((zoomed_out - 1.02).abs() < 1e-6);
    assert!((apply_zoom_step(MAX_UI_ZOOM, UiZoomAction::ZoomIn) - MAX_UI_ZOOM).abs() < 1e-6);
    assert!((apply_zoom_step(MIN_UI_ZOOM, UiZoomAction::ZoomOut) - MIN_UI_ZOOM).abs() < 1e-6);
}

#[test]
fn file_pick_mode_for_path_classifies_images_case_insensitively() {
    for name in ["a.png", "B.JPG", "c.jpeg", "d.WeBp", "e.gif"] {
        assert_eq!(
            crate::clipboard_worker::file_pick_mode_for_path(Path::new(name)),
            FilePickMode::Image,
            "{name} should be Image"
        );
    }
    for name in [
        "f.BMP",
        "photo.bmp",
        "doc.pdf",
        "archive.zip",
        "README",
        "notes.txt",
    ] {
        assert_eq!(
            crate::clipboard_worker::file_pick_mode_for_path(Path::new(name)),
            FilePickMode::File,
            "{name} should be File"
        );
    }
}

#[test]
fn read_picked_file_event_caps_image_uploads_at_max_image_upload_bytes() {
    use rudis_proto::validation::MAX_IMAGE_UPLOAD_BYTES;

    let hundred_mib = 100 * 1024 * 1024;
    assert_eq!(
        crate::clipboard_worker::effective_upload_limit(FilePickMode::Image, hundred_mib),
        MAX_IMAGE_UPLOAD_BYTES
    );
    assert_eq!(
        crate::clipboard_worker::effective_upload_limit(FilePickMode::File, hundred_mib),
        hundred_mib
    );

    let dir = std::env::temp_dir().join(format!("rudis-img-limit-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let big_img = dir.join("huge.png");
    let file = std::fs::File::create(&big_img).unwrap();
    file.set_len(MAX_IMAGE_UPLOAD_BYTES + 1).unwrap();
    drop(file);

    let chat_id = Uuid::new_v4();
    let err = read_picked_file_event(
        FilePickMode::Image,
        &big_img,
        hundred_mib,
        Some(chat_id),
        Some(Uuid::new_v4()),
    )
    .expect_err(
        "image above MAX_IMAGE_UPLOAD_BYTES must be rejected even when server limit is 100 MiB",
    );
    assert!(
        err.contains("слишком большой"),
        "unexpected error for oversized image: {err}"
    );
    assert!(
        err.contains("МБ") && !err.contains("байт"),
        "oversized image error should use human units: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_picked_file_event_formats_large_file_sizes_in_human_units() {
    let dir = std::env::temp_dir().join(format!("rudis-human-size-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let big_file = dir.join("archive.zip");
    let file = std::fs::File::create(&big_file).unwrap();
    file.set_len(144_542_436).unwrap();
    drop(file);

    let chat_id = Uuid::new_v4();
    let err = read_picked_file_event(
        FilePickMode::File,
        &big_file,
        DEFAULT_MAX_ATTACHMENT_BYTES,
        Some(chat_id),
        Some(Uuid::new_v4()),
    )
    .expect_err("137.8 MiB file must exceed 100 MiB limit");
    assert!(err.contains("слишком большой"), "unexpected error: {err}");
    assert!(err.contains("137.8 МБ"), "expected human file size: {err}");
    assert!(err.contains("100 МБ"), "expected human server limit: {err}");
    assert!(
        !err.contains("144542436") && !err.contains("104857600") && !err.contains("байт"),
        "error must not contain raw byte counts: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn encode_clipboard_image_event_formats_size_limit_error_in_human_units() {
    let chat_id = Uuid::new_v4();
    let rgba = [255u8; 16];
    let err = crate::clipboard_worker::encode_clipboard_image_event(
        2,
        2,
        &rgba,
        10,
        Some(chat_id),
        Some(Uuid::new_v4()),
    )
    .expect_err("encoded 2x2 PNG must exceed 10-byte limit");
    assert!(
        err.contains("Изображение из буфера слишком большое"),
        "unexpected error: {err}"
    );
    assert!(err.contains("10 Б"), "expected human limit: {err}");
    assert!(!err.contains("байт"), "unexpected raw bytes suffix: {err}");
}

#[test]
fn tray_hide_strategy_drops_window_on_wayland_and_hides_elsewhere() {
    assert_eq!(tray_hide_strategy(true), TrayHideStrategy::DropWindow);
    assert_eq!(tray_hide_strategy(false), TrayHideStrategy::HideWindow);
}

#[test]
fn resumed_does_not_recreate_window_while_hidden_to_tray() {
    // Cold start: no runtime and not hidden -> create window.
    assert!(should_create_window_on_resume(false, false));
    // Already running with a live window -> do not recreate.
    assert!(!should_create_window_on_resume(true, false));
    // Wayland hidden to tray (window dropped) -> stay hidden on resumed.
    assert!(!should_create_window_on_resume(false, true));
    // X11/Windows/macOS hidden to tray (window invisible) -> do not recreate.
    assert!(!should_create_window_on_resume(true, true));
}

#[test]
fn tray_restore_recreates_dropped_window_or_reveals_existing() {
    assert_eq!(
        decide_tray_restore_action(false),
        TrayRestoreAction::RecreateWindow
    );
    assert_eq!(
        decide_tray_restore_action(true),
        TrayRestoreAction::RevealExisting
    );
}

#[test]
fn copy_attachment_to_dest_saves_cached_file_to_destination() {
    let dir = std::env::temp_dir().join(format!("rudis-save-copy-ok-{}", Uuid::new_v4()));
    let storage_root = dir.join("storage");
    let dest_path = dir.join("exported").join("photo.bin");
    let storage = PlatformStateStorage::new(storage_root);

    storage
        .write_file("attachments/att-1.bin", b"payload-bytes")
        .unwrap();
    copy_attachment_to_dest(&storage, "attachments/att-1.bin", &dest_path).unwrap();

    assert_eq!(std::fs::read(&dest_path).unwrap(), b"payload-bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn copy_attachment_to_dest_errors_when_source_missing_or_unreadable() {
    let dir = std::env::temp_dir().join(format!("rudis-save-copy-src-err-{}", Uuid::new_v4()));
    let storage_root = dir.join("storage");
    let storage = PlatformStateStorage::new(storage_root.clone());

    let dest_missing = dir.join("missing.bin");
    let missing_err =
        copy_attachment_to_dest(&storage, "attachments/does-not-exist.bin", &dest_missing)
            .expect_err("missing cached file must return Err");
    assert!(
        missing_err.contains("отсутствует"),
        "unexpected missing source error: {missing_err}"
    );
    assert!(
        !dest_missing.exists(),
        "destination must not be created when source is missing"
    );

    let dir_entry = storage_root.join("attachments").join("is-dir");
    std::fs::create_dir_all(&dir_entry).unwrap();
    let dest_read_err = dir.join("read-err.bin");
    let read_err = copy_attachment_to_dest(&storage, "attachments/is-dir", &dest_read_err)
        .expect_err("reading a directory from storage must return Err");
    assert!(
        read_err.contains("Не удалось прочитать вложение"),
        "unexpected storage read error: {read_err}"
    );
    assert!(
        !dest_read_err.exists(),
        "destination must not be created on storage read error"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn copy_attachment_to_dest_errors_when_destination_is_not_writable_file() {
    let dir = std::env::temp_dir().join(format!("rudis-save-copy-dst-err-{}", Uuid::new_v4()));
    let storage_root = dir.join("storage");
    let storage = PlatformStateStorage::new(storage_root);
    storage
        .write_file("attachments/att-2.bin", b"data")
        .unwrap();

    let dest_dir = dir.join("existing-dir");
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dir_err = copy_attachment_to_dest(&storage, "attachments/att-2.bin", &dest_dir)
        .expect_err("writing onto an existing directory must return Err");
    assert!(
        dir_err.contains("Не удалось сохранить вложение"),
        "unexpected directory destination error: {dir_err}"
    );
    assert!(dest_dir.is_dir(), "existing directory must remain intact");

    let blocker_file = dir.join("not-a-dir");
    std::fs::write(&blocker_file, b"file").unwrap();
    let invalid_dest = blocker_file.join("out.bin");
    let parent_err = copy_attachment_to_dest(&storage, "attachments/att-2.bin", &invalid_dest)
        .expect_err("writing under a regular file parent must return Err");
    assert!(
        parent_err.contains("Не удалось сохранить вложение"),
        "unexpected invalid parent destination error: {parent_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn classify_file_drop_covers_all_acceptance_and_chat_combinations() {
    let chat_id = Uuid::new_v4();
    let cases = [
        (false, None, FileDropDecision::Ignore),
        (false, Some(chat_id), FileDropDecision::Ignore),
        (
            true,
            None,
            FileDropDecision::RejectNoActiveChat(DROP_NO_ACTIVE_CHAT_ERROR),
        ),
        (true, Some(chat_id), FileDropDecision::Accept(chat_id)),
    ];

    for (can_accept, active_chat_id, expected) in cases {
        assert_eq!(
            classify_file_drop(can_accept, active_chat_id),
            expected,
            "unexpected decision for can_accept={can_accept}, active_chat_id={active_chat_id:?}"
        );
    }
}

#[test]
fn window_close_action_always_exits_except_during_update_lock() {
    let verifying = UpdateUiState::Verifying {
        info: sample_offer(false),
    };
    let installing = UpdateUiState::Installing {
        info: sample_offer(true),
    };
    let downloading = UpdateUiState::Downloading {
        info: sample_offer(false),
        downloaded_bytes: 512,
        total_bytes: 1024,
    };
    let ready = UpdateUiState::ReadyToRestart {
        info: sample_offer(true),
    };
    let failed = UpdateUiState::Failed {
        info: sample_offer(false),
        message: "checksum mismatch".to_string(),
    };
    let available = UpdateUiState::Available {
        info: sample_offer(false),
        dismissed: false,
    };

    for locked in [&verifying, &installing] {
        assert_eq!(decide_window_close_action(locked), CloseAction::Ignore);
    }
    for unlocked in [
        &UpdateUiState::Idle,
        &downloading,
        &ready,
        &failed,
        &available,
    ] {
        assert_eq!(decide_window_close_action(unlocked), CloseAction::Exit);
    }
}

#[test]
fn client_settings_default_disables_minimize_to_tray() {
    assert!(!rudis_core::ui_contract::ClientSettingsView::default().minimize_to_tray);
}

#[test]
fn dispatch_hotkey_command_reports_closed_channel_for_ptt_release_and_hotkeys() {
    let (tx, rx) = mpsc::channel();
    assert!(dispatch_hotkey_command(
        CoreCommand::ForcePttRelease,
        |cmd| { tx.send(cmd).is_ok() }
    ));
    assert!(matches!(rx.try_recv(), Ok(CoreCommand::ForcePttRelease)));

    drop(rx);
    assert!(!dispatch_hotkey_command(
        CoreCommand::ForcePttRelease,
        |cmd| { tx.send(cmd).is_ok() }
    ));
    assert!(!dispatch_hotkey_command(
        CoreCommand::SetPttActive(false),
        |cmd| tx.send(cmd).is_ok()
    ));
    assert!(!dispatch_hotkey_command(
        CoreCommand::SetMuted(true),
        |cmd| { tx.send(cmd).is_ok() }
    ));
}

#[test]
fn pending_saves_are_cleared_on_logout_and_account_switch() {
    use rudis_core::ui_contract::AttachmentLoadState;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use uuid::Uuid;

    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let dest_a = PathBuf::from("/tmp/account-a-save.bin");

    // 1. Account A queues a save, then logs out (current_user_id = None): pending save must drop.
    let mut pending = HashMap::new();
    assert_eq!(
        register_pending_save(&mut pending, att_id, Some(user_a), dest_a.clone(), None),
        SaveRegistrationOutcome::NeedDownload
    );
    assert_eq!(pending.len(), 1);

    let mut ready_states = HashMap::new();
    ready_states.insert(
        att_id,
        AttachmentLoadState::Ready {
            local_path: Some("cache/account-b/file.bin".to_string()),
        },
    );
    assert!(
        collect_completed_attachment_saves(&mut pending, None, &ready_states).is_empty(),
        "logout must not complete any pending attachment save"
    );
    assert!(
        pending.is_empty(),
        "logout must clear all pending attachment saves"
    );

    // 2. Account A queues a save, then session switches directly to Account B:
    //    Account B's Ready attachment with the same ID must never copy to Account A's destination.
    assert_eq!(
        register_pending_save(&mut pending, att_id, Some(user_a), dest_a, None),
        SaveRegistrationOutcome::NeedDownload
    );
    assert!(
        collect_completed_attachment_saves(&mut pending, Some(user_b), &ready_states).is_empty(),
        "account switch must drop previous user's pending save"
    );
    assert!(
        pending.is_empty(),
        "previous user's pending save must be removed on account switch"
    );
}
