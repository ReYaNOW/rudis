use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, QuadKind, palette};
use rudis_media::{DecodedRgba, encode_thumbhash};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberDto, ChatMemberRole, MessageDto,
    ReactionDto, UserDto, UserKind, UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, EmojiPickerTarget, HoverActionKind, InlineToken, KeyCode, MemberRowAction,
    MessageBlock, Modifiers, MouseButtonKind, UiAction, UiApp, UiInputEvent, VENDORED_EMOJIS,
    Viewport, can_delete_message, can_edit_message, can_kick_member, is_safe_http_url,
    parse_message_blocks,
};
use uuid::Uuid;

fn ts_now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 30, 0).unwrap()
}

fn make_user(id: Uuid, name: &str, is_admin: bool) -> UserDto {
    UserDto {
        id,
        username: Some(name.to_lowercase()),
        display_name: name.to_string(),
        kind: UserKind::Registered,
        is_admin,
        disabled_at: None,
        created_at: ts_now(),
        last_seen_at: Some(ts_now()),
    }
}

fn render_once(app: &mut UiApp) -> DrawList {
    let mut list = DrawList::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(1.0);
    app.render(
        &mut list,
        &mut ts,
        &mut icons,
        Viewport::new(1440, 900, 1.0),
    );
    list
}

fn click(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

#[test]
fn sidebar_chat_selection_and_unread_badges() {
    let me_id = Uuid::from_u128(1);
    let peer_id = Uuid::from_u128(2);
    let group_id = Uuid::from_u128(10);
    let dm_id = Uuid::from_u128(20);

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Сергей", true)),
        selected_chat_id: Some(group_id),
        chats: vec![
            ChatSummaryView {
                id: group_id,
                kind: ChatKind::Group,
                title: "Игровая и код".to_string(),
                raw_title: Some("Игровая и код".to_string()),
                peer_user_id: None,
                peer_online: false,
                member_count: 4,
                my_role: Some(ChatMemberRole::Owner),
                last_msg_seq: 10,
                last_read_seq: 8,
                unread_count: 2,
                muted_until: None,
                last_message_preview: Some("Кинул билд в чат".to_string()),
                last_message_at: Some(ts_now()),
                active_call_id: None,
            },
            ChatSummaryView {
                id: dm_id,
                kind: ChatKind::Dm,
                title: "Олег".to_string(),
                raw_title: None,
                peer_user_id: Some(peer_id),
                peer_online: true,
                member_count: 2,
                my_role: Some(ChatMemberRole::Member),
                last_msg_seq: 5,
                last_read_seq: 2,
                unread_count: 3,
                muted_until: None,
                last_message_preview: Some("Го проверять сборку?".to_string()),
                last_message_at: Some(ts_now()),
                active_call_id: None,
            },
        ],
        ..AppStateSnapshot::default()
    };
    snap.online_user_ids.insert(peer_id);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let list = render_once(&mut app);
    assert!(!list.quads().is_empty());

    let group_rect = app
        .sidebar()
        .layout()
        .chat_rows
        .iter()
        .find(|(id, _)| *id == group_id)
        .map(|(_, r)| *r)
        .expect("group row must be laid out in sidebar");
    let dm_rect = app
        .sidebar()
        .layout()
        .chat_rows
        .iter()
        .find(|(id, _)| *id == dm_id)
        .map(|(_, r)| *r)
        .expect("DM row must be laid out in sidebar");

    let accent = [
        palette::ACCENT.r,
        palette::ACCENT.g,
        palette::ACCENT.b,
        palette::ACCENT.a,
    ];
    let has_unread_badge = |draw_list: &DrawList, row: rudis_draw::Rect| {
        draw_list.quads().iter().any(|q| {
            q.kind() == QuadKind::Rounded
                && q.color == accent
                && q.rect[0] >= row.x
                && q.rect[0] + q.rect[2] <= row.right()
                && q.rect[1] >= row.y
                && q.rect[1] + q.rect[3] <= row.bottom()
                && (q.rect[3] - 18.0).abs() < 1.0
        })
    };
    assert!(
        has_unread_badge(&list, group_rect),
        "group row with unread_count=2 must render an unread badge pill"
    );
    assert!(
        has_unread_badge(&list, dm_rect),
        "DM row with unread_count=3 must render an unread badge pill"
    );

    let actions = app.handle_event(click(dm_rect.x + 20.0, dm_rect.y + 20.0));
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::SelectChat {
            chat_id: Some(dm_id)
        })),
        "clicking DM row must emit SelectChat(dm_id), got {actions:?}"
    );

    for chat in &mut snap.chats {
        chat.unread_count = 0;
    }
    app.apply_snapshot(snap);
    let cleared_list = render_once(&mut app);
    assert!(
        !has_unread_badge(&cleared_list, group_rect) && !has_unread_badge(&cleared_list, dm_rect),
        "rows with unread_count=0 must not render unread badge pills"
    );
}

#[test]
fn feed_markdown_code_block_and_http_only_links() {
    // Negative URL safety checks.
    assert!(is_safe_http_url("https://chat.example.com/path?a=1"));
    assert!(is_safe_http_url("http://localhost:8080/health"));
    assert!(!is_safe_http_url("file:///etc/passwd"));
    assert!(!is_safe_http_url("smb://host/share"));
    assert!(!is_safe_http_url("javascript:alert(1)"));
    assert!(!is_safe_http_url("ms-msdt:foo"));

    let body = concat!(
        "Проверь **жирный**, `inline_code`, https://chat.example.com ",
        "и опасные file:///etc/passwd smb://host/share javascript:alert(1) ms-msdt:foo\n",
        "```yaml\nrtc:\n  udp_port: 7882\n```"
    );
    let blocks = parse_message_blocks(body);
    assert_eq!(blocks.len(), 2);

    let MessageBlock::Text(tokens) = &blocks[0] else {
        panic!("expected text block first");
    };
    assert!(tokens.contains(&InlineToken::Bold("жирный".to_string())));
    assert!(tokens.contains(&InlineToken::InlineCode("inline_code".to_string())));

    let links: Vec<&str> = tokens
        .iter()
        .filter_map(|t| match t {
            InlineToken::Link(u) => Some(u.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(links, vec!["https://chat.example.com"]);

    let MessageBlock::CodeBlock { lang, code } = &blocks[1] else {
        panic!("expected fenced code block second");
    };
    assert_eq!(lang.as_deref(), Some("yaml"));
    assert!(code.contains("udp_port: 7882"));

    // Verify rendered feed only produces link hit-boxes for http/https URLs.
    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(10);
    let msg_id = Uuid::from_u128(100);
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей", false)),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Тест".to_string(),
            raw_title: Some("Тест".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 1,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        messages: vec![MessageDto {
            id: msg_id,
            chat_id,
            seq: 1,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(101),
            reply_to_id: None,
            body: body.to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        }],
        ..AppStateSnapshot::default()
    });
    render_once(&mut app);

    let hits = &app.chat_feed().layout().link_hits;
    assert_eq!(hits.len(), 1, "only the single https link may be clickable");
    assert_eq!(hits[0].1, "https://chat.example.com");

    let (rect, _) = hits[0].clone();
    let actions = app.handle_event(click(rect.x + 8.0, rect.y + 8.0));
    assert_eq!(
        actions,
        vec![UiAction::OpenUrl("https://chat.example.com".to_string())]
    );
}

#[test]
fn feed_rbac_hides_foreign_edit_and_non_owner_kick() {
    let me_id = Uuid::from_u128(1);
    let other_id = Uuid::from_u128(2);
    let chat_id = Uuid::from_u128(10);
    let foreign_msg_id = Uuid::from_u128(200);
    let me = make_user(me_id, "Макс", false);

    let chat = ChatSummaryView {
        id: chat_id,
        kind: ChatKind::Group,
        title: "Команда".to_string(),
        raw_title: Some("Команда".to_string()),
        peer_user_id: None,
        peer_online: false,
        member_count: 2,
        my_role: Some(ChatMemberRole::Member), // Non-owner!
        last_msg_seq: 1,
        last_read_seq: 1,
        unread_count: 0,
        muted_until: None,
        last_message_preview: None,
        last_message_at: None,
        active_call_id: None,
    };

    let foreign_msg = MessageDto {
        id: foreign_msg_id,
        chat_id,
        seq: 1,
        sender_id: other_id,
        client_msg_id: Uuid::from_u128(201),
        reply_to_id: None,
        body: "Чужое сообщение".to_string(),
        attachments: vec![],
        reactions: vec![],
        created_at: ts_now(),
        edited_at: None,
        deleted_at: None,
    };

    // Direct RBAC predicate assertions.
    assert!(!can_edit_message(Some(&me), chat.my_role, &foreign_msg));
    assert!(!can_delete_message(Some(&me), chat.my_role, &foreign_msg));
    assert!(!can_kick_member(&chat, me_id, other_id));

    let mut members = HashMap::new();
    members.insert(
        chat_id,
        vec![
            ChatMemberDto {
                user_id: other_id,
                username: Some("owner".to_string()),
                display_name: "Олег".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: ts_now(),
                last_seen_at: Some(ts_now()),
            },
            ChatMemberDto {
                user_id: me_id,
                username: Some("maks".to_string()),
                display_name: "Макс".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts_now(),
                last_seen_at: Some(ts_now()),
            },
        ],
    );

    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        selected_chat_id: Some(chat_id),
        chats: vec![chat],
        chat_members: members,
        messages: vec![foreign_msg],
        ..AppStateSnapshot::default()
    });
    app.chat_feed_mut()
        .set_hovered_message(Some(foreign_msg_id));
    render_once(&mut app);

    let hover_kinds: Vec<HoverActionKind> = app
        .chat_feed()
        .layout()
        .hover_actions
        .iter()
        .map(|h| h.kind)
        .collect();
    assert!(!hover_kinds.contains(&HoverActionKind::Edit));
    assert!(!hover_kinds.contains(&HoverActionKind::Delete));
    assert!(hover_kinds.contains(&HoverActionKind::React));
    assert!(hover_kinds.contains(&HoverActionKind::Reply));

    // Non-owner must not see Kick action for other members, nor group rename/add buttons.
    let panel = app.members_search().panel_layout();
    assert!(panel.rename_group_rect.is_none());
    assert!(panel.add_member_rect.is_none());
    assert!(
        !panel
            .member_actions
            .iter()
            .any(|(a, _)| matches!(a, MemberRowAction::Kick(_))),
        "non-owner must not have Kick actions"
    );
    assert!(
        panel
            .member_actions
            .iter()
            .any(|(a, _)| *a == MemberRowAction::Leave(me_id)),
        "member should still have Leave action for themselves"
    );
}

#[test]
fn feed_image_thumbhash_and_file_card_actions() {
    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(10);
    let img_att_id = Uuid::from_u128(301);
    let file_att_id = Uuid::from_u128(302);

    // Valid 4x4 RGBA -> ThumbHash bytes.
    let px = [80u8, 120, 210, 255].repeat(4 * 4);
    let hash = encode_thumbhash(&px, 4, 4).expect("encode thumbhash");

    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей", false)),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: "Олег".to_string(),
            raw_title: None,
            peer_user_id: Some(Uuid::from_u128(2)),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        messages: vec![MessageDto {
            id: Uuid::from_u128(300),
            chat_id,
            seq: 1,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(305),
            reply_to_id: None,
            body: "Скрин и архив логов".to_string(),
            attachments: vec![
                AttachmentDto {
                    id: img_att_id,
                    chat_id,
                    uploader_id: me_id,
                    kind: AttachmentKind::Image,
                    original_filename: "screen.webp".to_string(),
                    mime_type: "image/webp".to_string(),
                    size_bytes: 184 * 1024,
                    width: Some(1280),
                    height: Some(720),
                    thumbhash: Some(hash),
                    created_at: ts_now(),
                },
                AttachmentDto {
                    id: file_att_id,
                    chat_id,
                    uploader_id: me_id,
                    kind: AttachmentKind::File,
                    original_filename: "macos-smoke-logs.zip".to_string(),
                    mime_type: "application/zip".to_string(),
                    size_bytes: 4_404_019,
                    width: None,
                    height: None,
                    thumbhash: None,
                    created_at: ts_now(),
                },
            ],
            reactions: vec![],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        }],
        ..AppStateSnapshot::default()
    });

    let list = render_once(&mut app);
    // ThumbHash texture must have been uploaded.
    assert!(!list.texture_pixels().is_empty());

    // Clicking image preview without decoded_images requests preview and opens viewer.
    let img_rect = app.chat_feed().layout().image_hits[0].1;
    let img_actions = app.handle_event(click(img_rect.x + 20.0, img_rect.y + 20.0));
    assert!(
        img_actions.contains(&UiAction::Core(CoreCommand::RequestImagePreview {
            attachment_id: img_att_id,
        }))
    );
    assert_eq!(app.chat_feed().image_viewer_attachment, Some(img_att_id));

    // Close viewer, then click file card -> SaveFile.
    app.chat_feed_mut().close_overlays();
    let mut snap = app.snapshot().clone();
    snap.decoded_images.insert(
        img_att_id,
        Arc::new(DecodedRgba {
            w: 4,
            h: 4,
            has_alpha: false,
            rgba: px,
        }),
    );
    app.apply_snapshot(snap);
    render_once(&mut app);

    let file_rect = app.chat_feed().layout().file_hits[0].2;
    let file_actions = app.handle_event(click(file_rect.x + 20.0, file_rect.y + 20.0));
    assert_eq!(
        file_actions,
        vec![UiAction::SaveFile {
            suggested_name: "macos-smoke-logs.zip".to_string(),
            attachment_id: file_att_id,
        }]
    );
}

#[test]
fn emoji_picker_inserts_reaction_and_uses_vendored_set() {
    // Every emoji in the picker must be in the vendored BitmapEmojiRaster atlas.
    let raster = BitmapEmojiRaster::bundled_only();
    assert_eq!(VENDORED_EMOJIS.len(), 64);
    for emoji in VENDORED_EMOJIS {
        assert!(
            raster.has_bundled(emoji),
            "picker emoji {emoji} missing from vendored atlas"
        );
    }

    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(10);
    let msg_id = Uuid::from_u128(400);

    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей", false)),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Общий".to_string(),
            raw_title: Some("Общий".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 1,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        messages: vec![MessageDto {
            id: msg_id,
            chat_id,
            seq: 1,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(401),
            reply_to_id: None,
            body: "Привет!".to_string(),
            attachments: vec![],
            reactions: vec![ReactionDto {
                emoji: "👍".to_string(),
                user_ids: vec![me_id],
            }],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        }],
        ..AppStateSnapshot::default()
    });

    app.chat_feed_mut()
        .open_emoji_picker(EmojiPickerTarget::Reaction {
            chat_id,
            message_id: msg_id,
        });
    render_once(&mut app);

    let (fire_emoji, fire_rect) = app
        .chat_feed()
        .layout()
        .emoji_cells
        .iter()
        .copied()
        .find(|(e, _)| *e == "🔥")
        .expect("🔥 must be present in emoji picker grid");

    let actions = app.handle_event(click(fire_rect.x + 10.0, fire_rect.y + 10.0));
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::ToggleReaction {
            chat_id,
            message_id: msg_id,
            emoji: fire_emoji.to_string(),
        })]
    );
    assert!(app.chat_feed().emoji_picker.is_none());
}

#[test]
fn search_modal_jumps_to_around_seq() {
    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(10);
    let hit_msg = MessageDto {
        id: Uuid::from_u128(500),
        chat_id,
        seq: 42,
        sender_id: me_id,
        client_msg_id: Uuid::from_u128(501),
        reply_to_id: None,
        body: "Проверь livekit.yaml и порт 7882".to_string(),
        attachments: vec![],
        reactions: vec![],
        created_at: ts_now(),
        edited_at: None,
        deleted_at: None,
    };

    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей", true)),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Игровая и код".to_string(),
            raw_title: Some("Игровая и код".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 1,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 50,
            last_read_seq: 50,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        search_results: vec![hit_msg],
        online_user_ids: HashSet::from([me_id]),
        ..AppStateSnapshot::default()
    });

    app.members_search_mut().open_search();
    render_once(&mut app);

    let (res_chat, res_seq, row_rect) = app.members_search().modal_layout().search_result_rows[0];
    assert_eq!(res_chat, chat_id);
    assert_eq!(res_seq, 42);

    let actions = app.handle_event(click(row_rect.x + 20.0, row_rect.y + 20.0));
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::JumpAroundSeq {
            chat_id,
            seq: 42,
        })]
    );
    assert!(!app.members_search().has_open_modal());
}

#[test]
fn group_modals_recheck_owner_rbac_on_submit_and_selection() {
    let me_id = Uuid::from_u128(1);
    let candidate_id = Uuid::from_u128(2);
    let group_id = Uuid::from_u128(10);

    let make_group = |role: Option<ChatMemberRole>| ChatSummaryView {
        id: group_id,
        kind: ChatKind::Group,
        title: "Команда".to_string(),
        raw_title: Some("Команда".to_string()),
        peer_user_id: None,
        peer_online: false,
        member_count: 2,
        my_role: role,
        last_msg_seq: 1,
        last_read_seq: 1,
        unread_count: 0,
        muted_until: None,
        last_message_preview: None,
        last_message_at: None,
        active_call_id: None,
    };

    let candidate = UserSummaryDto {
        id: candidate_id,
        username: Some("olga".to_string()),
        display_name: "Ольга".to_string(),
        kind: UserKind::Registered,
        online: true,
        last_seen_at: Some(ts_now()),
    };

    let owner_snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей", false)),
        selected_chat_id: Some(group_id),
        chats: vec![make_group(Some(ChatMemberRole::Owner))],
        directory_users: vec![candidate.clone()],
        ..AppStateSnapshot::default()
    };
    let demoted_snap = AppStateSnapshot {
        chats: vec![make_group(Some(ChatMemberRole::Member))],
        ..owner_snap.clone()
    };
    let removed_snap = AppStateSnapshot {
        chats: Vec::new(),
        selected_chat_id: None,
        ..owner_snap.clone()
    };

    let mut app = UiApp::new();

    // 1. RenameGroup opened as Owner, then demoted to Member before clicking submit.
    app.apply_snapshot(owner_snap.clone());
    app.members_search_mut()
        .open_rename_group(group_id, "Команда");
    app.members_search_mut()
        .title_input
        .set_value("Новое название");
    render_once(&mut app);
    let submit_rect = app
        .members_search()
        .modal_layout()
        .submit_rect
        .expect("rename modal must have submit button");

    app.apply_snapshot(demoted_snap.clone());
    let actions = app.handle_event(click(submit_rect.x + 10.0, submit_rect.y + 10.0));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::RenameGroup { .. }))),
        "RenameGroup must not be emitted after losing Owner role, got {actions:?}"
    );
    assert!(!app.members_search().has_open_modal());

    // 2. RenameGroup opened as Owner, then removed from group before Enter submit.
    app.apply_snapshot(owner_snap.clone());
    app.members_search_mut()
        .open_rename_group(group_id, "Команда");
    app.members_search_mut()
        .title_input
        .set_value("Другое название");
    render_once(&mut app);

    app.apply_snapshot(removed_snap.clone());
    let actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Enter,
        modifiers: Modifiers::default(),
    });
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::RenameGroup { .. }))),
        "RenameGroup must not be emitted after removal from group, got {actions:?}"
    );
    assert!(!app.members_search().has_open_modal());

    // 3. AddMember opened as Owner, then demoted to Member before clicking a candidate row.
    app.apply_snapshot(owner_snap.clone());
    app.members_search_mut().open_add_member(group_id);
    render_once(&mut app);
    let candidate_rect = app
        .members_search()
        .modal_layout()
        .user_rows
        .iter()
        .find(|(uid, _)| *uid == candidate_id)
        .map(|(_, r)| *r)
        .expect("candidate row must be laid out in AddMember modal");

    app.apply_snapshot(demoted_snap);
    let actions = app.handle_event(click(candidate_rect.x + 10.0, candidate_rect.y + 10.0));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AddMember { .. }))),
        "AddMember must not be emitted after losing Owner role, got {actions:?}"
    );
    assert!(!app.members_search().has_open_modal());

    // 4. AddMember opened as Owner, then removed from group before Enter submit.
    app.apply_snapshot(owner_snap);
    app.members_search_mut().open_add_member(group_id);
    render_once(&mut app);

    app.apply_snapshot(removed_snap);
    let actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Enter,
        modifiers: Modifiers::default(),
    });
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AddMember { .. }))),
        "AddMember must not be emitted after removal from group, got {actions:?}"
    );
    assert!(!app.members_search().has_open_modal());
}
