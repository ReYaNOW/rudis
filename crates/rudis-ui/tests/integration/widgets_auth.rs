use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand};
use rudis_draw::{DrawList, Rect};
use rudis_proto::ServerInfoDto;
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    AuthTab, ElementState, KeyCode, Modifiers, MouseButtonKind, ScrollArea, TextInput,
    TextInputOutcome, UiAction, UiApp, UiInputEvent, Viewport,
};

#[test]
fn text_input_selection_caret_baseline_rounded() {
    let mut ts = TextSystem::without_fallback();
    let mut list = DrawList::new();
    let mut input = TextInput::single_line("Введите текст");
    input.set_value("Привет Rudis 2026 🚀");
    input.set_focused(true);
    // Select across Cyrillic + ASCII boundaries.
    let start = "Привет ".len();
    let end = "Привет Rudis".len();
    input.set_selection(start, end);

    // Fractional HiDPI scale (1.333) and non-integer rect coordinates.
    let scale = 1.333f32;
    let rect = Rect::new(101.3, 203.7, 360.4, 40.2);

    list.begin(2560, 1440, scale, None);
    ts.begin_frame(&mut list);
    let rendered = input.render(&mut list, &mut ts, rect, scale);
    let queried = input.layout_geometry(&mut ts, rect, scale);

    // Both render() and layout_geometry() come from the exact same helper.
    assert_eq!(rendered.text_origin_px, queried.text_origin_px);
    assert_eq!(rendered.baseline_px, queried.baseline_px);
    assert_eq!(rendered.caret_rect_px, queried.caret_rect_px);
    assert_eq!(rendered.selection_rects_px, queried.selection_rects_px);

    // Every coordinate in physical pixels must be an exact whole integer.
    assert_eq!(rendered.text_origin_px.0.fract(), 0.0);
    assert_eq!(rendered.text_origin_px.1.fract(), 0.0);
    assert_eq!(rendered.baseline_px.fract(), 0.0);
    assert_eq!(rendered.caret_rect_px.x.fract(), 0.0);
    assert_eq!(rendered.caret_rect_px.y.fract(), 0.0);
    assert_eq!(rendered.caret_rect_px.w.fract(), 0.0);
    assert_eq!(rendered.caret_rect_px.h.fract(), 0.0);
    assert!(!rendered.selection_rects_px.is_empty());
    for sel in &rendered.selection_rects_px {
        assert_eq!(sel.x.fract(), 0.0);
        assert_eq!(sel.y.fract(), 0.0);
        assert_eq!(sel.w.fract(), 0.0);
        assert_eq!(sel.h.fract(), 0.0);
        // Selection and caret share the same rounded line frame vertically.
        assert_eq!(sel.y, rendered.caret_rect_px.y);
        assert_eq!(sel.h, rendered.caret_rect_px.h);
    }

    // ScrollArea must also ignore NaN/Inf and snap offsets to whole pixels.
    let mut scroll = ScrollArea::new();
    scroll.set_bounds(200.0, 900.0, scale);
    scroll.scroll_by(f32::NAN, scale);
    scroll.scroll_by(f32::INFINITY, scale);
    scroll.scroll_by(f32::NEG_INFINITY, scale);
    assert_eq!(scroll.offset_px(scale), 0.0);
    scroll.scroll_by(37.4, scale);
    assert!(scroll.is_animating());
    assert!(scroll.tick(0.016));
    assert_eq!(scroll.offset_px(scale).fract(), 0.0);
    assert!(scroll.offset_px(scale) > 0.0);
}

#[test]
fn text_input_ime_and_multiline_keys() {
    let mut ts = TextSystem::without_fallback();
    let rect = Rect::new(20.0, 20.0, 320.0, 100.0);
    let scale = 1.333f32;
    let mut input = TextInput::multiline("Сообщение");
    input.set_focused(true);

    // Type Cyrillic + emoji text.
    let out = input.handle_event(
        &UiInputEvent::Text("Привет 👋".to_string()),
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Changed);
    assert_eq!(input.value(), "Привет 👋");

    // IME preedit updates composition without mutating committed value yet.
    let out = input.handle_event(
        &UiInputEvent::ImePreedit {
            text: "мир".to_string(),
            cursor: Some((0, "мир".len())),
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Consumed);
    assert_eq!(input.preedit_text(), Some("мир"));
    assert_eq!(input.value(), "Привет 👋");

    let geom = input.layout_geometry(&mut ts, rect, scale);
    assert!(geom.preedit_underline_px.is_some());

    // IME commit inserts text and clears preedit.
    let out = input.handle_event(
        &UiInputEvent::ImeCommit(" мир".to_string()),
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Changed);
    assert_eq!(input.preedit_text(), None);
    assert_eq!(input.value(), "Привет 👋 мир");

    // Shift+Enter inserts a newline in multiline mode.
    let out = input.handle_event(
        &UiInputEvent::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            physical_key: None,
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Changed);
    assert_eq!(input.value(), "Привет 👋 мир\n");

    // Plain Enter submits without inserting another newline.
    let out = input.handle_event(
        &UiInputEvent::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::default(),
            physical_key: None,
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Submitted);

    // Ctrl+A + Ctrl+C copies, Ctrl+V requests paste, ClipboardText inserts.
    let out = input.handle_event(
        &UiInputEvent::KeyDown {
            key: KeyCode::A,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            physical_key: None,
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Consumed);

    let out = input.handle_event(
        &UiInputEvent::KeyDown {
            key: KeyCode::C,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            physical_key: None,
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(
        out,
        TextInputOutcome::CopyToClipboard("Привет 👋 мир\n".to_string())
    );

    let out = input.handle_event(
        &UiInputEvent::KeyDown {
            key: KeyCode::V,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            physical_key: None,
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::RequestPaste);

    let out = input.handle_event(
        &UiInputEvent::ClipboardText("Замена".to_string()),
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Changed);
    assert_eq!(input.value(), "Замена");

    // Click and drag outside bounds unfocuses safely without panic.
    let out = input.handle_event(
        &UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: 9999.0,
            y_dp: -50.0,
            modifiers: Modifiers::default(),
        },
        rect,
        &mut ts,
        scale,
    );
    assert_eq!(out, TextInputOutcome::Ignored);
    assert!(!input.is_focused());
}

#[test]
fn auth_tabs_switch_guest_login_register() {
    let mut app = UiApp::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    app.render(&mut list, &mut ts, &mut icons, vp);
    assert_eq!(app.auth_screen().active_tab, AuthTab::Guest);

    // Click "Войти" tab.
    let login_rect = app.auth_screen().layout().tab_rects[1].1;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: login_rect.x + login_rect.w * 0.5,
        y_dp: login_rect.y + login_rect.h * 0.5,
        modifiers: Modifiers::default(),
    });
    assert_eq!(app.auth_screen().active_tab, AuthTab::Login);
    assert!(app.auth_screen().layout().username_rect.is_some());
    assert!(app.auth_screen().layout().password_rect.is_some());
    assert!(app.auth_screen().layout().invite_code_rect.is_none());

    // Click "Регистрация" tab (using updated layout rects after Login switch).
    let register_rect = app.auth_screen().layout().tab_rects[2].1;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: register_rect.x + register_rect.w * 0.5,
        y_dp: register_rect.y + register_rect.h * 0.5,
        modifiers: Modifiers::default(),
    });
    assert_eq!(app.auth_screen().active_tab, AuthTab::Register);
    assert!(app.auth_screen().layout().username_rect.is_some());
    assert!(app.auth_screen().layout().display_name_rect.is_some());
    assert!(app.auth_screen().layout().password_rect.is_some());
    assert!(app.auth_screen().layout().invite_code_rect.is_some());

    // Click back to "Гость" tab (using updated layout rects after Register switch).
    let guest_rect = app.auth_screen().layout().tab_rects[0].1;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: guest_rect.x + guest_rect.w * 0.5,
        y_dp: guest_rect.y + guest_rect.h * 0.5,
        modifiers: Modifiers::default(),
    });
    assert_eq!(app.auth_screen().active_tab, AuthTab::Guest);
    assert!(app.auth_screen().layout().display_name_rect.is_some());
    assert!(app.auth_screen().layout().password_rect.is_none());
}

#[test]
fn auth_server_info_hides_invite_when_not_required() {
    let mut app = UiApp::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    // Before /server/info arrives, invite field is shown on Guest & Register.
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert!(app.auth_screen().invite_field_visible(app.snapshot()));
    assert!(app.auth_screen().layout().invite_code_rect.is_some());

    // Typing a valid server URL triggers ProbeServerInfo.
    app.auth_screen_mut().server_url.set_value("");
    let url_rect = app.auth_screen().layout().server_url_rect;
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: url_rect.x + 12.0,
        y_dp: url_rect.y + 12.0,
        modifiers: Modifiers::default(),
    });
    let actions = app.handle_event(UiInputEvent::Text("https://chat.example.com".to_string()));
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::ProbeServerInfo {
            server_url: "https://chat.example.com".to_string(),
        }))
    );

    // Apply server_info with require_invite_code = false -> invite field hides.
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.example.com".to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Open Server".to_string(),
            require_invite_code: false,
            allow_guest_join: true,
            max_attachment_bytes: 50 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert!(!app.auth_screen().invite_field_visible(app.snapshot()));
    assert!(app.auth_screen().layout().invite_code_rect.is_none());

    // Also hidden on Register when require_invite_code = false.
    app.auth_screen_mut().set_tab(AuthTab::Register);
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert!(!app.auth_screen().invite_field_visible(app.snapshot()));
    assert!(app.auth_screen().layout().invite_code_rect.is_none());

    // When require_invite_code = true -> invite field reappears.
    let mut snap = app.snapshot().clone();
    if let Some(info) = snap.server_info.as_mut() {
        info.require_invite_code = true;
    }
    app.apply_snapshot(snap);
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert!(app.auth_screen().invite_field_visible(app.snapshot()));
    assert!(app.auth_screen().layout().invite_code_rect.is_some());
}

#[test]
fn auth_displays_error_and_keyring_warning() {
    let mut app = UiApp::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    // Negative validation: submitting with empty URL sets a visible local error.
    app.auth_screen_mut().server_url.set_value("");
    let snap = app.snapshot().clone();
    assert!(
        app.auth_screen_mut()
            .validate_and_build_submit(&snap)
            .is_none()
    );
    assert!(
        app.auth_screen()
            .visible_error_text(app.snapshot())
            .is_some()
    );

    // Apply server auth_error + keyring_unavailable warning simultaneously.
    app.auth_screen_mut().local_error = None;
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.example.com".to_string(),
        auth_error: Some("Неверный логин или пароль".to_string()),
        secret_store_warning: Some(
            "Системное хранилище секретов недоступно — сессия не сохранится после перезапуска"
                .to_string(),
        ),
        ..AppStateSnapshot::default()
    });
    app.render(&mut list, &mut ts, &mut icons, vp);

    assert_eq!(
        app.auth_screen().visible_error_text(app.snapshot()),
        Some("Неверный логин или пароль")
    );
    assert_eq!(
        app.auth_screen().visible_keyring_warning(app.snapshot()),
        Some("Системное хранилище секретов недоступно — сессия не сохранится после перезапуска")
    );

    let layout = app.auth_screen().layout();
    let err_rect = layout
        .error_banner_rect
        .expect("error banner rect must be laid out");
    let key_rect = layout
        .keyring_banner_rect
        .expect("keyring warning banner rect must be laid out");
    assert!(err_rect.w > 100.0 && err_rect.h >= 38.0);
    assert!(key_rect.w > 100.0 && key_rect.h >= 38.0);
    // Banners do not overlap each other or the submit button.
    assert!(key_rect.bottom() <= err_rect.y);
    assert!(err_rect.bottom() <= layout.submit_button_rect.y);
}

#[test]
fn auth_clears_password_and_invite_on_login_and_logout() {
    let mut app = UiApp::new();
    app.auth_screen_mut().set_tab(AuthTab::Register);
    app.auth_screen_mut()
        .password
        .set_value("super-secret-password");
    app.auth_screen_mut().invite_code.set_value("RUDIS-INV-123");
    app.auth_screen_mut().local_error = Some("stale error".to_string());
    app.auth_screen_mut().probe_in_flight = true;

    // Transition to Authenticated clears password, invite_code, and transient error state.
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        server_url: "https://chat.example.com".to_string(),
        ..AppStateSnapshot::default()
    });
    assert!(app.auth_screen().password.value().is_empty());
    assert!(app.auth_screen().invite_code.value().is_empty());
    assert!(app.auth_screen().local_error.is_none());
    assert!(!app.auth_screen().probe_in_flight);

    // Even if fields were populated while authenticated, returning to LoggedOut clears them.
    app.auth_screen_mut().password.set_value("stale-pass");
    app.auth_screen_mut().invite_code.set_value("STALE-INV");
    app.auth_screen_mut().local_error = Some("old error".to_string());
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.example.com".to_string(),
        ..AppStateSnapshot::default()
    });
    assert!(app.auth_screen().password.value().is_empty());
    assert!(app.auth_screen().invite_code.value().is_empty());
    assert!(app.auth_screen().local_error.is_none());
}

#[test]
fn scroll_area_smooth_wheel_thumb_drag_and_track_click() {
    let scale = 1.333_f32;
    let vp = Rect::new(0.0, 40.0, 320.0, 400.0);
    let mut area = ScrollArea::new();
    area.set_bounds(vp.h, 2400.0, scale);
    assert!(!area.is_animating());

    // Smooth wheel scroll animates toward target and settles with 0 idle ticks.
    area.scroll_by(180.0, scale);
    assert!(area.is_animating());
    let mut steps = 0;
    while area.is_animating() && steps < 300 {
        area.tick(1.0 / 120.0);
        steps += 1;
    }
    assert!(!area.is_animating(), "scroll must settle cleanly");
    assert_eq!(area.offset(), 180.0);
    assert!(!area.tick(1.0 / 120.0));

    // Thumb drag preserves grab offset and moves smoothly even when x leaves the lane.
    let geom = area.geometry(vp, scale).expect("overflowing scrollbar");
    let thumb_mid_y = geom.thumb_rect.y + geom.thumb_rect.h * 0.5;
    let lane_x = vp.right() - 4.0;
    assert!(area.handle_mouse_down(lane_x, thumb_mid_y, vp, scale));
    assert!(area.is_dragging());
    assert!(
        !area.is_animating(),
        "dragging must not trigger wheel animation"
    );
    let before_drag = area.offset();

    // Dragging downward far to the left of the lane still moves the scroll offset.
    assert!(area.handle_mouse_move(vp.x - 50.0, thumb_mid_y + 120.0, vp, scale));
    assert!(area.offset() > before_drag + 200.0);

    // Mouse up releases the drag.
    assert!(area.handle_mouse_up());
    assert!(!area.is_dragging());
    assert!(!area.handle_mouse_up());

    // Track click above thumb jumps upward and starts drag.
    let after_drag = area.offset();
    assert!(area.handle_mouse_down(lane_x, vp.y + 10.0, vp, scale));
    assert!(area.is_dragging());
    assert!(area.offset() < after_drag);
    assert!(area.handle_mouse_up());
}
