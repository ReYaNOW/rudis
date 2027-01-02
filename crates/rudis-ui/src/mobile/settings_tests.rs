use chrono::Utc;
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ConnectionQuality, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, Rect};
use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, UserDto, UserKind};
use rudis_text::TextSystem;
use uuid::Uuid;

use crate::avatar_cache::AvatarTextureCache;
use crate::call_panel::VideoTexturePool;
use crate::mobile::gesture::{TouchAction, TouchInput};
use crate::mobile::ime::ImeFieldId;
use crate::mobile::stack::ScreenId;
use crate::mobile::{MobileFrameCtx, MobileOrientation, MobileOutput, MobileUi};

fn tap_rect(ui: &mut MobileUi, rect: Rect, scale: f32, t_ns: u64) {
    let x = (rect.x + rect.w * 0.5) * scale;
    let y = (rect.y + rect.h * 0.5) * scale;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x,
        y,
        time_nanos: t_ns,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x,
        y,
        time_nanos: t_ns + 20_000_000,
    });
}

fn make_settings_snapshot(kind: UserKind) -> AppStateSnapshot {
    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        server_url: "https://rudis.homesrv".to_owned(),
        me: Some(UserDto {
            id: Uuid::new_v4(),
            username: if kind == UserKind::Registered {
                Some("sh_technick".to_owned())
            } else {
                None
            },
            display_name: "Сергей".to_owned(),
            kind,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }),
        connection_quality: ConnectionQuality {
            rtt_ms: Some(18),
            ..ConnectionQuality::default()
        },
        media_cache_bytes: 42 * 1024 * 1024,
        ..AppStateSnapshot::default()
    }
}

fn render_frame(
    ui: &mut MobileUi,
    snapshot: &AppStateSnapshot,
    viewport_px: (u32, u32),
    t_ns: u64,
) -> MobileOutput {
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();
    ui.frame(MobileFrameCtx {
        snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px,
        scale: 2.0,
        frame_time_nanos: t_ns,
    })
}

#[test]
fn test_settings_o1_has_no_bottom_tab_bar_and_triggers_clear_media_cache_and_logout() {
    let snap = make_settings_snapshot(UserKind::Registered);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Settings);

    let out = render_frame(&mut ui, &snap, (824, 1830), 2_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    let layout = ui.settings().layout();
    assert!(
        !layout.has_bottom_tab_bar,
        "O1 Settings must have no bottom tab bar"
    );
    assert_eq!(layout.header_title, "Настройки");
    assert!(
        layout.cache_subtitle.contains("42 МБ"),
        "expected formatted media_cache_bytes, got: {}",
        layout.cache_subtitle
    );
    assert!(
        layout.guest_upgrade_card_rect.is_none(),
        "registered user must not see guest upgrade card"
    );

    // Tap «Очистить» -> CoreCommand::ClearMediaCache.
    let clear_rect = layout.clear_cache_button_rect;
    assert!(clear_rect.w > 0.0 && clear_rect.h > 0.0);
    tap_rect(&mut ui, clear_rect, 2.0, 10_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 40_000_000);
    assert!(
        out.commands.contains(&CoreCommand::ClearMediaCache),
        "expected ClearMediaCache, got: {:?}",
        out.commands
    );

    // Tap «Выйти из аккаунта» -> CoreCommand::Logout.
    let logout_rect = ui.settings().layout().logout_row_rect;
    assert!(logout_rect.w > 0.0 && logout_rect.h > 0.0);
    tap_rect(&mut ui, logout_rect, 2.0, 50_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 80_000_000);
    assert!(
        out.commands.contains(&CoreCommand::Logout),
        "expected Logout, got: {:?}",
        out.commands
    );
}

#[test]
fn test_settings_guest_shows_upgrade_account_card() {
    let mut snap = make_settings_snapshot(UserKind::Guest);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Settings);

    let _ = render_frame(&mut ui, &snap, (824, 1830), 2_000_000);
    let layout = ui.settings().layout();
    let card_rect = layout
        .guest_upgrade_card_rect
        .expect("guest user must see guest upgrade card");
    assert!(
        layout.guest_upgrade_title.is_some(),
        "guest upgrade card must have a title"
    );
    assert!(!layout.guest_upgrade_form_open);

    // 1. Tapping the card opens the inline upgrade form and exposes IME fields.
    tap_rect(&mut ui, card_rect, 2.0, 10_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 40_000_000);
    assert!(ui.settings().layout().guest_upgrade_form_open);
    assert!(
        out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::SettingsUpgradeUsername && f.focused),
        "expected focused SettingsUpgradeUsername IME field, got: {:?}",
        out.ime_fields
    );
    assert!(
        out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::SettingsUpgradePassword),
        "expected SettingsUpgradePassword IME field, got: {:?}",
        out.ime_fields
    );

    // 2. Submitting empty fields sets validation error and emits no UpgradeGuest.
    let submit_rect = ui
        .settings()
        .layout()
        .guest_upgrade_submit_rect
        .expect("submit button rect must exist");
    tap_rect(&mut ui, submit_rect, 2.0, 50_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 80_000_000);
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::UpgradeGuest { .. })),
        "empty form must not emit UpgradeGuest"
    );
    assert!(
        ui.settings().layout().guest_upgrade_error.is_some(),
        "empty form must display validation error"
    );

    // 3. Filling valid username & password and tapping «Сохранить» emits UpgradeGuest.
    ui.on_ime_text(ImeFieldId::SettingsUpgradeUsername, "sergey_42".to_owned());
    ui.on_ime_text(
        ImeFieldId::SettingsUpgradePassword,
        "secret12345".to_owned(),
    );
    let _ = render_frame(&mut ui, &snap, (824, 1830), 90_000_000);
    let submit_rect = ui
        .settings()
        .layout()
        .guest_upgrade_submit_rect
        .expect("submit button rect must exist");
    tap_rect(&mut ui, submit_rect, 2.0, 100_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 130_000_000);
    assert!(
        out.commands.contains(&CoreCommand::UpgradeGuest {
            username: "sergey_42".to_owned(),
            password: "secret12345".to_owned(),
            display_name: None,
        }),
        "expected CoreCommand::UpgradeGuest, got: {:?}",
        out.commands
    );
    assert!(!ui.settings().layout().guest_upgrade_form_open);
    assert!(out.ime_fields.is_empty());
    assert!(ui.ime_text(ImeFieldId::SettingsUpgradeUsername).is_empty());
    assert!(ui.ime_text(ImeFieldId::SettingsUpgradePassword).is_empty());

    // 4. Opening form and popping Settings via Back resets form and IME state.
    let card_rect = ui
        .settings()
        .layout()
        .guest_upgrade_card_rect
        .expect("card rect must exist");
    tap_rect(&mut ui, card_rect, 2.0, 140_000_000);
    let _ = render_frame(&mut ui, &snap, (824, 1830), 170_000_000);
    ui.on_ime_text(ImeFieldId::SettingsUpgradeUsername, "draft_user".to_owned());
    let _ = ui.on_back();
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert!(ui.ime_text(ImeFieldId::SettingsUpgradeUsername).is_empty());
    assert_eq!(ui.ime().focused_field(), None);

    // 5. Re-entering Settings, opening form, then transitioning user to Registered clears form + IME.
    ui.stack_mut().push_screen(ScreenId::Settings);
    let _ = render_frame(&mut ui, &snap, (824, 1830), 180_000_000);
    let card_rect = ui
        .settings()
        .layout()
        .guest_upgrade_card_rect
        .expect("card rect must exist");
    tap_rect(&mut ui, card_rect, 2.0, 190_000_000);
    let _ = render_frame(&mut ui, &snap, (824, 1830), 220_000_000);
    ui.on_ime_text(ImeFieldId::SettingsUpgradePassword, "draftpass".to_owned());
    if let Some(me) = snap.me.as_mut() {
        me.kind = UserKind::Registered;
        me.username = Some("sergey_42".to_owned());
    }
    let out = render_frame(&mut ui, &snap, (824, 1830), 230_000_000);
    assert!(ui.settings().layout().guest_upgrade_card_rect.is_none());
    assert!(!ui.settings().layout().guest_upgrade_form_open);
    assert!(out.ime_fields.is_empty());
    assert!(ui.ime_text(ImeFieldId::SettingsUpgradePassword).is_empty());
    assert_eq!(ui.ime().focused_field(), None);
}

#[test]
fn test_settings_toggles_emit_update_client_settings_and_zero_viewport_no_panic() {
    let snap = make_settings_snapshot(UserKind::Registered);
    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Settings);

    // Zero viewport must not panic.
    let out = render_frame(&mut ui, &snap, (0, 0), 2_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Normal render + toggle AI noise suppression.
    let _ = render_frame(&mut ui, &snap, (824, 1830), 3_000_000);
    let ns_rect = ui.settings().layout().ai_noise_row_rect;
    assert!(ns_rect.w > 0.0 && ns_rect.h > 0.0);
    tap_rect(&mut ui, ns_rect, 2.0, 10_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 40_000_000);
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            CoreCommand::UpdateClientSettings(s) if !s.ai_noise_suppression
        )),
        "expected UpdateClientSettings with ai_noise_suppression=false, got: {:?}",
        out.commands
    );

    // Back button pops Settings -> Chats.
    let back_rect = ui.settings().layout().back_rect;
    tap_rect(&mut ui, back_rect, 2.0, 50_000_000);
    let _ = render_frame(&mut ui, &snap, (824, 1830), 80_000_000);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
}

#[test]
fn mobile_settings_network_mode_selector_emits_command() {
    let mut snap = make_settings_snapshot(UserKind::Registered);
    snap.network_mode_pref = NetworkModePreference::Auto;
    snap.effective_network_mode = EffectiveNetworkMode::Normal;

    let mut ui = MobileUi::new();
    let _ = render_frame(&mut ui, &snap, (824, 1830), 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Settings);
    let _ = render_frame(&mut ui, &snap, (824, 1830), 2_000_000);

    let layout = ui.settings().layout().clone();
    assert!(layout.network_mode_auto_rect.w > 0.0 && layout.network_mode_auto_rect.h > 0.0);
    assert!(layout.network_mode_normal_rect.w > 0.0 && layout.network_mode_normal_rect.h > 0.0);
    assert!(layout.network_mode_lowbw_rect.w > 0.0 && layout.network_mode_lowbw_rect.h > 0.0);
    assert!(
        layout.network_mode_status.is_empty(),
        "Normal mode must not show Survival status noise, got: {}",
        layout.network_mode_status
    );

    // Tap «12–15 КБ/с» -> CoreCommand::SetNetworkModePreference(LowBandwidth).
    tap_rect(&mut ui, layout.network_mode_lowbw_rect, 2.0, 10_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 40_000_000);
    assert!(
        out.commands
            .contains(&CoreCommand::SetNetworkModePreference(
                NetworkModePreference::LowBandwidth
            )),
        "expected LowBandwidth command, got: {:?}",
        out.commands
    );

    // Tap «Обычный» -> CoreCommand::SetNetworkModePreference(Normal).
    tap_rect(&mut ui, layout.network_mode_normal_rect, 2.0, 50_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 80_000_000);
    assert!(
        out.commands
            .contains(&CoreCommand::SetNetworkModePreference(
                NetworkModePreference::Normal
            )),
        "expected Normal command, got: {:?}",
        out.commands
    );

    // Tap «Авто» -> CoreCommand::SetNetworkModePreference(Auto).
    tap_rect(&mut ui, layout.network_mode_auto_rect, 2.0, 90_000_000);
    let out = render_frame(&mut ui, &snap, (824, 1830), 120_000_000);
    assert!(
        out.commands
            .contains(&CoreCommand::SetNetworkModePreference(
                NetworkModePreference::Auto
            )),
        "expected Auto command, got: {:?}",
        out.commands
    );

    // When effective mode transitions to Survival, status indicator is shown.
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    let _ = render_frame(&mut ui, &snap, (824, 1830), 130_000_000);
    assert!(
        ui.settings()
            .layout()
            .network_mode_status
            .contains("12–15 КБ/с"),
        "Survival mode should show active status label"
    );
}
