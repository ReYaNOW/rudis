//! Visual headless PNG renders and interaction assertions for Roadmap Social & Guest Upgrade:
//! - Active voice sidebar sub-lists (group Joined/Left filtering, JoinCall, incoming DM AcceptCall)
//! - In-chat mentions (`@алиса`, `@я_тест` highlight), plain links, link preview cards, typing bar
//! - `@mention` composer autocomplete popup (`@` trigger, `Tab`/`Enter` insertion, `SendTyping`)
//! - Settings Profile guest upgrade form (confirm password mismatch error + Registered success banner)

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, TimeZone, Utc};
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, Rect};
use rudis_headless::render_ui_scene_png;
use rudis_proto::{
    CallKind, CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, ChatKind,
    ChatMemberDto, ChatMemberRole, LinkPreviewDto, MessageDto, UserDto, UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, KeyCode, Modifiers, MouseButtonKind, SettingsTab, UiAction, UiApp, UiInputEvent,
    Viewport, VoiceClickAction,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;

fn ts(hour: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 4, 15, hour, min, 0)
        .single()
        .expect("valid test timestamp")
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn click_at(app: &mut UiApp, x: f32, y: f32) -> Vec<UiAction> {
    let mut actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    });
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    }));
    actions
}

fn layout_once(app: &mut UiApp) {
    let mut text = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut text,
        &mut icons,
        Viewport::new(WIDTH, HEIGHT, SCALE),
    );
}

fn verify_png(path: &std::path::Path, rgba: &[u8]) {
    assert_eq!(rgba.len(), (WIDTH * HEIGHT * 4) as usize);
    let meta = std::fs::metadata(path).expect("PNG file metadata");
    assert!(
        meta.len() > 10_000,
        "{} unexpectedly small: {}",
        path.display(),
        meta.len()
    );
    let file = std::fs::File::open(path).expect("open rendered PNG");
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let reader = decoder.read_info().expect("decode PNG header");
    let info = reader.info();
    assert_eq!(info.width, WIDTH, "{} width", path.display());
    assert_eq!(info.height, HEIGHT, "{} height", path.display());
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
}

struct SocialIds {
    me_id: Uuid,
    alice_id: Uuid,
    bob_id: Uuid,
    carl_id: Uuid,
    dima_id: Uuid,
    group_id: Uuid,
    dm_alice_id: Uuid,
    group_call_id: Uuid,
    dm_call_id: Uuid,
}

impl SocialIds {
    fn fixed() -> Self {
        Self {
            me_id: Uuid::from_u128(0xA001),
            alice_id: Uuid::from_u128(0xA002),
            bob_id: Uuid::from_u128(0xA003),
            carl_id: Uuid::from_u128(0xA004),
            dima_id: Uuid::from_u128(0xA005),
            group_id: Uuid::from_u128(0xB001),
            dm_alice_id: Uuid::from_u128(0xB002),
            group_call_id: Uuid::from_u128(0xC001),
            dm_call_id: Uuid::from_u128(0xC002),
        }
    }
}

fn social_snapshot(ids: &SocialIds, user_kind: UserKind) -> AppStateSnapshot {
    let preview_url = "https://www.rust-lang.org/learn".to_string();

    let mut chat_members = HashMap::new();
    chat_members.insert(
        ids.group_id,
        vec![
            ChatMemberDto {
                user_id: ids.me_id,
                username: if user_kind == UserKind::Registered {
                    Some("я_тест".to_string())
                } else {
                    None
                },
                display_name: "Я Тест".to_string(),
                kind: user_kind,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: ts(9, 0),
                last_seen_at: Some(ts(18, 45)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: ids.alice_id,
                username: Some("алиса".to_string()),
                display_name: "Алиса".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts(9, 5),
                last_seen_at: Some(ts(18, 44)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: ids.bob_id,
                username: Some("боб".to_string()),
                display_name: "Боб".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts(9, 10),
                last_seen_at: Some(ts(18, 43)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: ids.carl_id,
                username: Some("карл".to_string()),
                display_name: "Карл".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts(9, 15),
                last_seen_at: Some(ts(18, 42)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: ids.dima_id,
                username: Some("дима".to_string()),
                display_name: "Дима".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: false,
                joined_at: ts(9, 20),
                last_seen_at: Some(ts(17, 10)),
                avatar_hash: None,
            },
        ],
    );
    chat_members.insert(
        ids.dm_alice_id,
        vec![
            ChatMemberDto {
                user_id: ids.me_id,
                username: if user_kind == UserKind::Registered {
                    Some("я_тест".to_string())
                } else {
                    None
                },
                display_name: "Я Тест".to_string(),
                kind: user_kind,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts(9, 0),
                last_seen_at: Some(ts(18, 45)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: ids.alice_id,
                username: Some("алиса".to_string()),
                display_name: "Алиса".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts(9, 5),
                last_seen_at: Some(ts(18, 44)),
                avatar_hash: None,
            },
        ],
    );

    let chats = vec![
        ChatSummaryView {
            id: ids.group_id,
            kind: ChatKind::Group,
            title: "Команда Rudis".to_string(),
            raw_title: Some("Команда Rudis".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 5,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 4,
            last_read_seq: 4,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Алиса: @я_тест глянь превью".to_string()),
            last_message_at: Some(ts(18, 44)),
            active_call_id: Some(ids.group_call_id),
        },
        ChatSummaryView {
            id: ids.dm_alice_id,
            kind: ChatKind::Dm,
            title: "Алиса".to_string(),
            raw_title: None,
            peer_user_id: Some(ids.alice_id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 2,
            last_read_seq: 1,
            unread_count: 1,
            muted_until: None,
            last_message_preview: Some("Входящий голосовой звонок".to_string()),
            last_message_at: Some(ts(18, 45)),
            active_call_id: Some(ids.dm_call_id),
        },
    ];

    let mut active_calls_by_chat = HashMap::new();
    active_calls_by_chat.insert(
        ids.group_id,
        CallSummaryDto {
            id: ids.group_call_id,
            chat_id: ids.group_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: ids.alice_id,
            started_at: ts(18, 30),
            participants: vec![
                CallParticipantDto {
                    user_id: ids.alice_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(ts(18, 30)),
                },
                CallParticipantDto {
                    user_id: ids.bob_id,
                    state: CallParticipantState::Joined,
                    muted: true,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(ts(18, 32)),
                },
                CallParticipantDto {
                    user_id: ids.carl_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    joined_at: Some(ts(18, 35)),
                },
                // Left participant must NOT be rendered in the sidebar voice list.
                CallParticipantDto {
                    user_id: ids.dima_id,
                    state: CallParticipantState::Left,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(ts(18, 31)),
                },
            ],
        },
    );
    active_calls_by_chat.insert(
        ids.dm_alice_id,
        CallSummaryDto {
            id: ids.dm_call_id,
            chat_id: ids.dm_alice_id,
            kind: CallKind::Dm,
            status: CallStatus::Ringing,
            started_by: ids.alice_id,
            started_at: ts(18, 45),
            participants: vec![CallParticipantDto {
                user_id: ids.alice_id,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(ts(18, 45)),
            }],
        },
    );

    let messages = vec![
        MessageDto {
            id: Uuid::from_u128(0xD001),
            chat_id: ids.group_id,
            seq: 1,
            sender_id: ids.carl_id,
            client_msg_id: Uuid::from_u128(0xE001),
            reply_to_id: None,
            body: "Всем привет! Подняли вечерний созвон в группе, заходите как будете готовы."
                .to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts(18, 36),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: Uuid::from_u128(0xD002),
            chat_id: ids.group_id,
            seq: 2,
            sender_id: ids.bob_id,
            client_msg_id: Uuid::from_u128(0xE002),
            reply_to_id: None,
            body: "Привет @алиса, обновил заметки по релизу: https://docs.rs/rudis/latest — глянь перед созвоном."
                .to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts(18, 39),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: Uuid::from_u128(0xD003),
            chat_id: ids.group_id,
            seq: 3,
            sender_id: ids.alice_id,
            client_msg_id: Uuid::from_u128(0xE003),
            reply_to_id: None,
            body: "@я_тест проверь, пожалуйста, подсветку упоминаний и переход в войс из сайдбара."
                .to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts(18, 41),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: Uuid::from_u128(0xD004),
            chat_id: ids.group_id,
            seq: 4,
            sender_id: ids.alice_id,
            client_msg_id: Uuid::from_u128(0xE004),
            reply_to_id: None,
            body: format!("Полезная подборка материалов по Rust: {preview_url}"),
            attachments: vec![],
            reactions: vec![],
            created_at: ts(18, 44),
            edited_at: None,
            deleted_at: None,
        },
    ];

    let mut link_previews = HashMap::new();
    link_previews.insert(
        preview_url.clone(),
        LinkPreviewDto {
            url: preview_url,
            site_name: Some("rust-lang.org".to_string()),
            title: Some("Learn Rust — официальные руководства и книга".to_string()),
            description: Some(
                "Стартовая страница для изучения Rust: The Book, Rust by Example и практические упражнения."
                    .to_string(),
            ),
        },
    );

    let mut typing_users = HashMap::new();
    typing_users.insert(ids.group_id, vec!["Алиса".to_string(), "Боб".to_string()]);

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: ids.me_id,
            username: if user_kind == UserKind::Registered {
                Some("я_тест".to_string())
            } else {
                None
            },
            display_name: "Я Тест".to_string(),
            kind: user_kind,
            is_admin: false,
            disabled_at: None,
            created_at: ts(8, 0),
            last_seen_at: Some(ts(18, 45)),
            avatar_hash: None,
        }),
        chats,
        selected_chat_id: Some(ids.group_id),
        chat_members,
        messages,
        link_previews,
        active_calls_by_chat,
        online_user_ids: HashSet::from([ids.me_id, ids.alice_id, ids.bob_id, ids.carl_id]),
        typing_users,
        ..AppStateSnapshot::default()
    }
}

#[test]
fn headless_social_and_guest_upgrade_scenes_qhd() {
    let out_dir = PathBuf::from("/tmp/rudis-social-png");
    std::fs::create_dir_all(&out_dir).expect("create /tmp/rudis-social-png");

    let ids = SocialIds::fixed();
    let snap_registered = social_snapshot(&ids, UserKind::Registered);

    // 1. Main screen: voice sidebar (3 Joined + 1 filtered Left, incoming DM Ringing),
    //    social feed (plain, @алиса + link, @я_тест highlight, link preview card), typing bar.
    let mut app_main = UiApp::new();
    app_main.apply_snapshot(snap_registered.clone());
    let path_01 = out_dir.join("01-voice-sidebar-social.png");
    let rgba_01 = render_ui_scene_png(&path_01, WIDTH, HEIGHT, SCALE, &mut app_main)
        .expect("render 01-voice-sidebar-social.png");
    verify_png(&path_01, &rgba_01);

    // Automated assertion 1: group voice sub-list has exactly 3 rows (Left participant filtered out),
    // and clicking a participant emits CoreCommand::JoinCall.
    let voice_rows = app_main.sidebar().layout().voice_rows.clone();
    let group_voice_rows: Vec<_> = voice_rows
        .iter()
        .filter(|h| h.chat_id == ids.group_id)
        .collect();
    assert_eq!(
        group_voice_rows.len(),
        3,
        "only 3 Joined participants should appear in group voice sub-list (Left must be excluded)"
    );
    assert_eq!(group_voice_rows[0].action, VoiceClickAction::JoinCall);
    let (gx, gy) = rect_center(group_voice_rows[0].rect);
    let join_actions = click_at(&mut app_main, gx, gy);
    assert!(
        join_actions.contains(&UiAction::Core(CoreCommand::JoinCall {
            call_id: ids.group_call_id,
            with_video: false,
        })),
        "clicking group voice participant must emit JoinCall, got {join_actions:?}"
    );

    // Automated assertion 2: clicking incoming ringing DM voice row emits CoreCommand::AcceptCall.
    let dm_voice_rows: Vec<_> = voice_rows
        .iter()
        .filter(|h| h.chat_id == ids.dm_alice_id)
        .collect();
    assert_eq!(
        dm_voice_rows.len(),
        1,
        "incoming ringing DM call must render 1 voice row"
    );
    assert_eq!(dm_voice_rows[0].action, VoiceClickAction::AcceptCall);
    let (dx, dy) = rect_center(dm_voice_rows[0].rect);
    let accept_actions = click_at(&mut app_main, dx, dy);
    assert!(
        accept_actions.contains(&UiAction::Core(CoreCommand::AcceptCall {
            call_id: ids.dm_call_id,
            with_video: false,
        })),
        "clicking incoming DM voice row must emit AcceptCall, got {accept_actions:?}"
    );

    // 2. Mentions autocomplete popup scene: focus composer, type `@`, verify SendTyping + popup,
    //    render 02-mentions-popup.png, then verify Tab/Enter insertion.
    let mut app_mentions = UiApp::new();
    app_mentions.apply_snapshot(snap_registered.clone());
    layout_once(&mut app_mentions);
    let composer_rect = app_mentions.chat_feed().layout().composer_input_rect;
    let (cx, cy) = rect_center(composer_rect);
    let _ = click_at(&mut app_mentions, cx, cy);

    let typing_actions = app_mentions.handle_event(UiInputEvent::Text("@".to_string()));
    assert!(
        typing_actions.contains(&UiAction::Core(CoreCommand::SendTyping {
            chat_id: ids.group_id,
        })),
        "typing in composer must emit CoreCommand::SendTyping, got {typing_actions:?}"
    );
    assert!(
        app_mentions.chat_feed().mention_popup.is_open(),
        "typing '@' must open mention autocomplete popup"
    );
    assert!(
        app_mentions.chat_feed().mention_popup.candidates.len() >= 3,
        "mention popup must list multiple chat candidates"
    );

    let path_02 = out_dir.join("02-mentions-popup.png");
    let rgba_02 = render_ui_scene_png(&path_02, WIDTH, HEIGHT, SCALE, &mut app_mentions)
        .expect("render 02-mentions-popup.png");
    verify_png(&path_02, &rgba_02);

    // Automated assertion 3: pressing Tab inserts the selected mention and closes the popup.
    let tab_actions = app_mentions.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Tab,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(
        tab_actions.contains(&UiAction::Core(CoreCommand::SendTyping {
            chat_id: ids.group_id,
        })),
        "inserting mention with Tab should keep SendTyping active"
    );
    assert!(!app_mentions.chat_feed().mention_popup.is_open());
    let after_tab = app_mentions.chat_feed().composer.value().to_string();
    assert!(
        after_tab.starts_with('@') && after_tab.ends_with(' ') && after_tab.len() > 2,
        "Tab must insert a @mention followed by space, got {after_tab:?}"
    );

    // Also verify Enter inserts a mention when triggered again.
    let _ = app_mentions.handle_event(UiInputEvent::Text("@б".to_string()));
    assert!(app_mentions.chat_feed().mention_popup.is_open());
    let _ = app_mentions.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Enter,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert!(!app_mentions.chat_feed().mention_popup.is_open());
    assert!(
        app_mentions.chat_feed().composer.value().contains("@боб "),
        "Enter must insert '@боб ', got {:?}",
        app_mentions.chat_feed().composer.value()
    );

    // 3. Settings Profile modal for Guest with confirm password mismatch validation error.
    let snap_guest = social_snapshot(&ids, UserKind::Guest);
    let mut app_settings = UiApp::new();
    app_settings.apply_snapshot(snap_guest.clone());
    let _ = app_settings
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap_guest);
    layout_once(&mut app_settings);

    app_settings
        .settings_modal_mut()
        .upgrade_username
        .set_value("ya_test_user");
    app_settings
        .settings_modal_mut()
        .upgrade_password
        .set_value("strongpass123");
    app_settings
        .settings_modal_mut()
        .upgrade_confirm_password
        .set_value("mismatch999");
    app_settings
        .settings_modal_mut()
        .upgrade_display_name
        .set_value("Я Тест");
    let submit_rect = app_settings
        .settings_modal()
        .layout()
        .upgrade_submit_rect
        .expect("guest upgrade submit rect");
    let (sx, sy) = rect_center(submit_rect);
    let mismatch_actions = click_at(&mut app_settings, sx, sy);
    assert!(mismatch_actions.is_empty());
    assert_eq!(
        app_settings.settings_modal().upgrade_error.as_deref(),
        Some("Пароли не совпадают")
    );

    let path_03 = out_dir.join("03-guest-upgrade-settings.png");
    let rgba_03 = render_ui_scene_png(&path_03, WIDTH, HEIGHT, SCALE, &mut app_settings)
        .expect("render 03-guest-upgrade-settings.png");
    verify_png(&path_03, &rgba_03);

    // 4. Same Settings Profile tab immediately after Guest -> Registered transition:
    //    green "Аккаунт зарегистрирован" banner, no upgrade card, no "ГОСТЬ" badge.
    app_settings.apply_snapshot(snap_registered);
    assert_eq!(
        app_settings.settings_modal().upgrade_success.as_deref(),
        Some("Аккаунт зарегистрирован")
    );
    let path_04 = out_dir.join("04-guest-upgraded-settings.png");
    let rgba_04 = render_ui_scene_png(&path_04, WIDTH, HEIGHT, SCALE, &mut app_settings)
        .expect("render 04-guest-upgraded-settings.png");
    verify_png(&path_04, &rgba_04);
    assert!(
        app_settings
            .settings_modal()
            .layout()
            .upgrade_submit_rect
            .is_none()
    );

    // All 4 PNGs must be visually distinct.
    let bufs = [&rgba_01, &rgba_02, &rgba_03, &rgba_04];
    for i in 0..bufs.len() {
        for j in (i + 1)..bufs.len() {
            assert_ne!(bufs[i], bufs[j], "scenes {i} and {j} must differ visually");
        }
    }
}
