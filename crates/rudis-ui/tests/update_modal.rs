use rudis_core::DEFAULT_SERVER_URL;
use rudis_core::traits::VoiceMode;
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, CoreCommand, UpdateOfferView, UpdateUiState,
};
use rudis_draw::DrawList;
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    AuthScreenState, ElementState, KeyCode, Modifiers, MouseButtonKind, UiAction, UiApp, UiCursor,
    UiInputEvent, UpdateModalButtonKind, UpdateModalState, Viewport, truncate_path_middle,
};

fn sample_offer(mandatory: bool, can_switch_server: bool) -> UpdateOfferView {
    UpdateOfferView {
        current_version: "0.1.0".to_string(),
        latest_version: if mandatory {
            "1.0.0".to_string()
        } else {
            "0.2.0".to_string()
        },
        min_supported_version: mandatory.then(|| "1.0.0".to_string()),
        release_notes: Some("Исправлены ошибки звука и улучшена стабильность.".to_string()),
        size_bytes: 18_432_000,
        source_host: "rudis.wexy-dev.ru".to_string(),
        download_host: "rudis.wexy-dev.ru".to_string(),
        mandatory,
        can_switch_server,
    }
}

fn click_left(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

fn key_down(key: KeyCode) -> UiInputEvent {
    UiInputEvent::KeyDown {
        key,
        modifiers: Modifiers::default(),
        physical_key: None,
    }
}

fn begin_frame(list: &mut DrawList, ts: &mut TextSystem, icons: &mut IconRasterizer, vp: Viewport) {
    icons.set_scale(vp.scale);
    list.begin(vp.width_px, vp.height_px, vp.scale, None);
    ts.begin_frame(list);
}

#[test]
fn optional_modal_handles_update_later_esc_and_backdrop() {
    let mut modal = UpdateModalState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    let state = UpdateUiState::Available {
        info: sample_offer(false, false),
        dismissed: false,
    };
    assert!(UpdateModalState::is_visible(&state));

    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &state, vp);

    let update_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Update)
        .expect("optional modal must expose Update button");
    let later_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Later)
        .expect("optional modal must expose Later button");

    let actions = modal.handle_event(
        &click_left(
            update_rect.x + update_rect.w * 0.5,
            update_rect.y + update_rect.h * 0.5,
        ),
        &state,
        vp,
    );
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::StartUpdateDownload)]
    );

    let actions = modal.handle_event(
        &click_left(
            later_rect.x + later_rect.w * 0.5,
            later_rect.y + later_rect.h * 0.5,
        ),
        &state,
        vp,
    );
    assert_eq!(actions, vec![UiAction::Core(CoreCommand::DismissUpdate)]);

    let actions = modal.handle_event(&key_down(KeyCode::Escape), &state, vp);
    assert_eq!(actions, vec![UiAction::Core(CoreCommand::DismissUpdate)]);

    // Click outside card on dimmed backdrop dismisses optional modal.
    let actions = modal.handle_event(&click_left(8.0, 8.0), &state, vp);
    assert_eq!(actions, vec![UiAction::Core(CoreCommand::DismissUpdate)]);

    let dismissed = UpdateUiState::Available {
        info: sample_offer(false, false),
        dismissed: true,
    };
    assert!(!UpdateModalState::is_visible(&dismissed));
}

#[test]
fn mandatory_modal_blocks_esc_backdrop_and_exposes_quit_and_switch_server() {
    let mut modal = UpdateModalState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    // Mandatory without switch server.
    let state_no_switch = UpdateUiState::Available {
        info: sample_offer(true, false),
        dismissed: false,
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &state_no_switch, vp);
    assert!(
        modal
            .layout()
            .button_rect(UpdateModalButtonKind::SwitchServer)
            .is_none()
    );
    assert!(
        modal
            .layout()
            .button_rect(UpdateModalButtonKind::Later)
            .is_none()
    );

    // Mandatory with switch server.
    let state = UpdateUiState::Available {
        info: sample_offer(true, true),
        dismissed: false,
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &state, vp);

    // Esc and backdrop click must do nothing.
    assert!(
        modal
            .handle_event(&key_down(KeyCode::Escape), &state, vp)
            .is_empty()
    );
    assert!(
        modal
            .handle_event(&click_left(8.0, 8.0), &state, vp)
            .is_empty()
    );

    let update_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Update)
        .expect("mandatory modal must expose Update button");
    let switch_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::SwitchServer)
        .expect("mandatory modal with can_switch_server must expose SwitchServer button");
    let quit_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Quit)
        .expect("mandatory modal must expose Quit button");

    assert_eq!(
        modal.handle_event(
            &click_left(
                update_rect.x + update_rect.w * 0.5,
                update_rect.y + update_rect.h * 0.5
            ),
            &state,
            vp
        ),
        vec![UiAction::Core(CoreCommand::StartUpdateDownload)]
    );
    assert_eq!(
        modal.handle_event(
            &click_left(
                switch_rect.x + switch_rect.w * 0.5,
                switch_rect.y + switch_rect.h * 0.5
            ),
            &state,
            vp
        ),
        vec![UiAction::Core(CoreCommand::DismissUpdate)]
    );
    assert_eq!(
        modal.handle_event(
            &click_left(
                quit_rect.x + quit_rect.w * 0.5,
                quit_rect.y + quit_rect.h * 0.5
            ),
            &state,
            vp
        ),
        vec![UiAction::Quit]
    );
}

#[test]
fn ui_app_preserves_focus_and_keyup_before_modal_and_blocks_underlying_input() {
    let mut app = UiApp::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(1280, 720, 1.0);

    // Authenticated state with active call and PTT configured on Space.
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        active_call: Some(rudis_core::ActiveCallState {
            call_id: uuid::Uuid::from_u128(1),
            chat_id: uuid::Uuid::from_u128(2),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: chrono::Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: vec![],
        }),
        ..AppStateSnapshot::default()
    };
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.ptt_key = "Space".to_string();
    app.apply_snapshot(snap.clone());
    app.render(&mut list, &mut ts, &mut icons, vp);

    // Press PTT key before modal appears.
    let down_actions = app.handle_event(key_down(KeyCode::Space));
    assert!(down_actions.contains(&UiAction::Core(CoreCommand::SetPttActive(true))));

    // Focus composer underneath, then show mandatory update modal.
    app.chat_feed_mut().composer.set_focused(true);
    assert!(app.is_any_text_input_focused());

    snap.update = UpdateUiState::Available {
        info: sample_offer(true, false),
        dismissed: false,
    };
    app.apply_snapshot(snap.clone());
    app.render(&mut list, &mut ts, &mut icons, vp);

    // Text input focus must report false while update modal is visible.
    assert!(!app.is_any_text_input_focused());

    // KeyUp for held PTT key must still release PTT before modal capture.
    let up_actions = app.handle_event(UiInputEvent::KeyUp {
        key: KeyCode::Space,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(up_actions.contains(&UiAction::Core(CoreCommand::SetPttActive(false))));

    // Re-arm PTT (without modal), re-show modal, then verify FocusChanged(false) releases it.
    snap.update = UpdateUiState::Idle;
    app.apply_snapshot(snap.clone());
    app.chat_feed_mut().composer.set_focused(false);
    let _ = app.handle_event(key_down(KeyCode::Space));
    snap.update = UpdateUiState::Available {
        info: sample_offer(true, false),
        dismissed: false,
    };
    app.apply_snapshot(snap);
    app.render(&mut list, &mut ts, &mut icons, vp);

    let blur_actions = app.handle_event(UiInputEvent::FocusChanged(false));
    assert!(!app.window_focused());
    assert!(blur_actions.contains(&UiAction::Core(CoreCommand::SetWindowFocused(false))));
    assert!(blur_actions.contains(&UiAction::Core(CoreCommand::SetPttActive(false))));

    // Typing text must NOT reach underlying composer while update modal is visible.
    app.chat_feed_mut().composer.set_focused(true);
    let _ = app.handle_event(UiInputEvent::Text("should-not-type".to_string()));
    assert!(app.chat_feed().composer.value().is_empty());

    // Cursor comes directly from UpdateModal: Pointer over modal button, Default over backdrop.
    let btn_rect = app
        .update_modal()
        .layout()
        .button_rect(UpdateModalButtonKind::Update)
        .expect("update button rect");
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: btn_rect.x + btn_rect.w * 0.5,
        y_dp: btn_rect.y + btn_rect.h * 0.5,
    });
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert_eq!(app.desired_cursor(), UiCursor::Pointer);

    // Move pointer over underlying sidebar search input behind the dimmed backdrop -> Default.
    let search_rect = app.sidebar().layout().search_rect;
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: search_rect.x + 12.0,
        y_dp: search_rect.y + 12.0,
    });
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert_eq!(app.desired_cursor(), UiCursor::Default);
}

#[test]
fn downloading_cancels_and_verifying_installing_blocks_actions() {
    let mut modal = UpdateModalState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    let downloading = UpdateUiState::Downloading {
        info: sample_offer(false, false),
        downloaded_bytes: 6_400_000,
        total_bytes: 18_432_000,
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &downloading, vp);
    assert!(modal.layout().progress_bar_rect.is_some());
    let cancel_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::CancelDownload)
        .expect("Downloading must expose Cancel button");
    assert_eq!(
        modal.handle_event(
            &click_left(
                cancel_rect.x + cancel_rect.w * 0.5,
                cancel_rect.y + cancel_rect.h * 0.5
            ),
            &downloading,
            vp
        ),
        vec![UiAction::Core(CoreCommand::CancelUpdateDownload)]
    );

    for busy_state in [
        UpdateUiState::Verifying {
            info: sample_offer(false, false),
        },
        UpdateUiState::Installing {
            info: sample_offer(false, false),
        },
        UpdateUiState::ReadyToRestart {
            info: sample_offer(false, false),
        },
    ] {
        begin_frame(&mut list, &mut ts, &mut icons, vp);
        modal.render(&mut list, &mut ts, &mut icons, &busy_state, vp);
        assert!(
            modal
                .handle_event(&key_down(KeyCode::Escape), &busy_state, vp)
                .is_empty()
        );
        assert!(
            modal
                .handle_event(&click_left(8.0, 8.0), &busy_state, vp)
                .is_empty()
        );
        if let Some(busy_rect) = modal.layout().button_rect(UpdateModalButtonKind::Busy) {
            let cx = busy_rect.x + busy_rect.w * 0.5;
            let cy = busy_rect.y + busy_rect.h * 0.5;
            assert!(
                modal
                    .handle_event(&click_left(cx, cy), &busy_state, vp)
                    .is_empty()
            );
            assert_eq!(
                modal.desired_cursor(&busy_state, Some((cx, cy))),
                UiCursor::Default
            );
        }
    }
}

#[test]
fn failed_and_manual_action_and_mandatory_unsupported_actions_and_path_truncation() {
    let mut modal = UpdateModalState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(1280, 720, 1.0);

    // Failed state -> Retry button emits RetryUpdate.
    let failed = UpdateUiState::Failed {
        info: sample_offer(false, false),
        message: "Контрольная сумма SHA-256 не совпала.".to_string(),
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &failed, vp);
    assert!(modal.layout().error_banner_rect.is_some());
    let retry_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Retry)
        .expect("Failed must expose Retry button");
    assert_eq!(
        modal.handle_event(
            &click_left(
                retry_rect.x + retry_rect.w * 0.5,
                retry_rect.y + retry_rect.h * 0.5
            ),
            &failed,
            vp
        ),
        vec![UiAction::Core(CoreCommand::RetryUpdate)]
    );

    // ManualActionRequired -> RevealPath button emits UiAction::RevealPath(path).
    let long_path = "/home/developer/very-deep-cache-directory/rudis/updates/run-9876543210/Rudis-0.2.0-linux-x86_64-portable.zip";
    let manual = UpdateUiState::ManualActionRequired {
        info: sample_offer(false, false),
        message: "Нет прав на запись в каталог установки. Установите архив вручную.".to_string(),
        archive_path: Some(long_path.to_string()),
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &manual, vp);
    assert!(modal.layout().path_box_rect.is_some());
    let reveal_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::RevealPath)
        .expect("ManualActionRequired with archive_path must expose RevealPath button");
    assert_eq!(
        modal.handle_event(
            &click_left(
                reveal_rect.x + reveal_rect.w * 0.5,
                reveal_rect.y + reveal_rect.h * 0.5
            ),
            &manual,
            vp
        ),
        vec![UiAction::RevealPath(long_path.to_string())]
    );

    // MandatoryUnsupported -> blocks Esc/backdrop, exposes SwitchServer (when enabled) and Quit.
    let unsupported = UpdateUiState::MandatoryUnsupported {
        current_version: "0.1.0".to_string(),
        latest_version: "1.0.0".to_string(),
        min_supported_version: Some("1.0.0".to_string()),
        release_notes: Some("Необходим ручной переезд на 1.0.0.".to_string()),
        source_host: "custom.example.com".to_string(),
        can_switch_server: true,
    };
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &unsupported, vp);
    assert!(
        modal
            .handle_event(&key_down(KeyCode::Escape), &unsupported, vp)
            .is_empty()
    );
    let switch_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::SwitchServer)
        .expect("MandatoryUnsupported with can_switch_server must expose SwitchServer");
    let quit_rect = modal
        .layout()
        .button_rect(UpdateModalButtonKind::Quit)
        .expect("MandatoryUnsupported must expose Quit");
    assert_eq!(
        modal.handle_event(
            &click_left(
                switch_rect.x + switch_rect.w * 0.5,
                switch_rect.y + switch_rect.h * 0.5
            ),
            &unsupported,
            vp
        ),
        vec![UiAction::Core(CoreCommand::DismissUpdate)]
    );
    assert_eq!(
        modal.handle_event(
            &click_left(
                quit_rect.x + quit_rect.w * 0.5,
                quit_rect.y + quit_rect.h * 0.5
            ),
            &unsupported,
            vp
        ),
        vec![UiAction::Quit]
    );

    // Middle truncation preserves prefix, ellipsis, and suffix within max_chars.
    let truncated = truncate_path_middle(long_path, 44);
    assert!(truncated.chars().count() <= 44);
    assert!(truncated.contains("..."));
    assert!(truncated.starts_with("/home/"));
    assert!(truncated.ends_with(".zip"));
    assert_eq!(truncate_path_middle("/short/a.zip", 44), "/short/a.zip");
}

#[test]
fn auth_screen_prefills_default_server_and_tracks_user_edited_flag() {
    let mut auth = AuthScreenState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(2560, 1440, 1.333);

    assert_eq!(auth.server_url.value(), DEFAULT_SERVER_URL);
    assert_eq!(auth.server_url.placeholder(), "https://rudis.wexy-dev.ru");
    assert!(!auth.user_edited_server_url);

    let snap = AppStateSnapshot::default();
    begin_frame(&mut list, &mut ts, &mut icons, vp);
    auth.render(&mut list, &mut ts, &mut icons, &snap, vp);

    // User manually edits server_url -> user_edited_server_url becomes true.
    let url_rect = auth.layout().server_url_rect;
    let _ = auth.handle_event(
        &click_left(url_rect.x + 12.0, url_rect.y + 12.0),
        &snap,
        &mut ts,
        vp,
    );
    let _ = auth.handle_event(
        &UiInputEvent::Text("/custom".to_string()),
        &snap,
        &mut ts,
        vp,
    );
    assert!(auth.user_edited_server_url);
    let edited_value = auth.server_url.value().to_string();

    // Snapshot update while still LoggedOut must NOT overwrite the user-edited URL.
    auth.sync_from_snapshot(&AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://other.example.com".to_string(),
        ..AppStateSnapshot::default()
    });
    assert_eq!(auth.server_url.value(), edited_value);

    // Transition to Authenticated, then back to LoggedOut: resets flag BEFORE sync check
    // and immediately picks up snapshot.server_url in the logout frame.
    auth.sync_from_snapshot(&AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        server_url: "https://session.example.com".to_string(),
        ..AppStateSnapshot::default()
    });
    auth.sync_from_snapshot(&AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://session.example.com".to_string(),
        ..AppStateSnapshot::default()
    });
    assert!(!auth.user_edited_server_url);
    assert_eq!(auth.server_url.value(), "https://session.example.com");
}

#[test]
fn release_notes_wheel_scroll_clamps_bounds() {
    let mut modal = UpdateModalState::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    let vp = Viewport::new(1280, 720, 1.0);

    let mut offer = sample_offer(false, false);
    offer.release_notes = Some(
        (1..=40)
            .map(|i| format!("Пункт изменений #{i}: улучшена стабильность звука и видео."))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let state = UpdateUiState::Available {
        info: offer,
        dismissed: false,
    };

    begin_frame(&mut list, &mut ts, &mut icons, vp);
    modal.render(&mut list, &mut ts, &mut icons, &state, vp);
    let notes_rect = modal
        .layout()
        .notes_viewport_rect
        .expect("long release notes must create a scrollable viewport");
    let max_scroll = modal.notes_scroll().max_scroll_dp();
    assert!(
        max_scroll > 50.0,
        "expected overflowing release notes, got max_scroll={max_scroll}"
    );

    let cx = notes_rect.x + notes_rect.w * 0.5;
    let cy = notes_rect.y + notes_rect.h * 0.5;

    // Negative scroll at top clamps to 0.
    let _ = modal.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: -120.0,
            x_dp: cx,
            y_dp: cy,
        },
        &state,
        vp,
    );
    assert!(!modal.has_active_animations());
    assert_eq!(modal.notes_scroll().offset_dp(vp.scale), 0.0);

    // Positive scroll activates smooth scroll and advances within bounds on tick.
    let _ = modal.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 48.0,
            x_dp: cx,
            y_dp: cy,
        },
        &state,
        vp,
    );
    assert!(modal.has_active_animations());
    assert!(modal.tick_animations(0.016));
    let mid = modal.notes_scroll().offset_dp(vp.scale);
    assert!(mid > 0.0 && mid <= max_scroll);

    // Huge positive scroll clamps cleanly to max_scroll once settled.
    let _ = modal.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 100_000.0,
            x_dp: cx,
            y_dp: cy,
        },
        &state,
        vp,
    );
    modal.settle_animations();
    assert!(!modal.has_active_animations());
    let bottom = modal.notes_scroll().offset_dp(vp.scale);
    assert!((bottom - max_scroll).abs() <= 1.0);
}
