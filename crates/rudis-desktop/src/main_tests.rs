use super::*;
use rudis_draw::{Rect, palette};

#[test]
fn cli_args_parse_defaults_and_smoke_exit_forms() {
    let default = parse_cli_args(["rudis-desktop".to_string()]).unwrap();
    assert_eq!(default.smoke_exit_ms, None);

    let separate = parse_cli_args([
        "rudis-desktop".to_string(),
        "--smoke-exit-ms".to_string(),
        "250".to_string(),
    ])
    .unwrap();
    assert_eq!(separate.smoke_exit_ms, Some(250));

    let inline =
        parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms=0".to_string()]).unwrap();
    assert_eq!(inline.smoke_exit_ms, Some(0));

    assert!(parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms".to_string()]).is_err());
    assert!(
        parse_cli_args([
            "rudis-desktop".to_string(),
            "--smoke-exit-ms=abc".to_string()
        ])
        .is_err()
    );
    assert!(parse_cli_args(["rudis-desktop".to_string(), "--unknown".to_string()]).is_err());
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
    assert_eq!(decide_close_action(true, true), CloseAction::MinimizeToTray);
    assert_eq!(decide_close_action(true, false), CloseAction::Exit);
    assert_eq!(decide_close_action(false, true), CloseAction::Exit);
    assert_eq!(decide_close_action(false, false), CloseAction::Exit);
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

    let small_path = dir.join("small.txt");
    std::fs::write(&small_path, b"hello").unwrap();
    let ok = read_picked_file_event(FilePickMode::File, &small_path, 16)
        .expect("file within limit should succeed");
    match ok {
        DesktopUserEvent::FilePicked {
            mode,
            filename,
            bytes,
            ..
        } => {
            assert_eq!(mode, FilePickMode::File);
            assert_eq!(filename, "small.txt");
            assert_eq!(bytes, b"hello");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let big_path = dir.join("big.bin");
    std::fs::write(&big_path, vec![0u8; 32]).unwrap();
    let err = read_picked_file_event(FilePickMode::File, &big_path, 16)
        .expect_err("oversized file must be rejected before reading");
    assert!(err.contains("слишком большой"), "unexpected error: {err}");

    let missing_path = dir.join("does-not-exist.bin");
    let missing_err = read_picked_file_event(FilePickMode::File, &missing_path, 16)
        .expect_err("missing file must return an error");
    assert!(
        missing_err.contains("Не удалось прочитать файл"),
        "unexpected error: {missing_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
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
