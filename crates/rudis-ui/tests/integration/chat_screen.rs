use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, IncomingCallState, WsConnectionState,
};
use rudis_draw::{DrawCmd, DrawList, QuadKind, palette};
use rudis_media::{DecodedFrame, DecodedRgba, encode_thumbhash};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberDto, ChatMemberRole, MessageDto,
    ReactionDto, UserDto, UserKind, UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, EmojiPickerTarget, HoverActionKind, InlineToken, KeyCode, MemberRowAction,
    MessageBlock, Modifiers, MouseButtonKind, UiAction, UiApp, UiInputEvent, VENDORED_EMOJIS,
    Viewport, can_delete_message, can_edit_message, can_kick_member, is_message_grouped,
    is_safe_http_url, parse_message_blocks,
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
        avatar_hash: None,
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
                avatar_hash: None,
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
                avatar_hash: None,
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
                    sha256: None,
                    source_gif_key: None,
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
                    sha256: None,
                    source_gif_key: None,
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
            user_initiated: true,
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
            frames: Vec::new(),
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
    assert_eq!(actions.len(), 2);
    assert_eq!(
        actions[0],
        UiAction::Core(CoreCommand::ToggleReaction {
            chat_id,
            message_id: msg_id,
            emoji: fire_emoji.to_string(),
        })
    );
    assert!(
        matches!(
            &actions[1],
            UiAction::Core(CoreCommand::UpdateClientSettings(s))
                if s.recent_emojis.first().map(String::as_str) == Some(fire_emoji)
        ),
        "expected UpdateClientSettings with recent emoji, got {:?}",
        actions[1]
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
    let mut snapshot = AppStateSnapshot {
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
        online_user_ids: HashSet::from([me_id]),
        ..AppStateSnapshot::default()
    };
    app.apply_snapshot(snapshot.clone());

    app.members_search_mut().open_search();
    let _ = app.handle_event(UiInputEvent::Text("livekit".to_string()));
    let search_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::Enter,
        modifiers: Modifiers::default(),
        physical_key: None,
    });
    assert_eq!(
        search_actions,
        vec![UiAction::Core(CoreCommand::SearchMessages {
            chat_id,
            query: "livekit".to_string(),
        })]
    );
    snapshot.search_results = vec![hit_msg];
    app.apply_snapshot(snapshot);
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
        avatar_hash: None,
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
        physical_key: None,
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
        physical_key: None,
    });
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::AddMember { .. }))),
        "AddMember must not be emitted after removal from group, got {actions:?}"
    );
    assert!(!app.members_search().has_open_modal());
}

#[test]
fn chat_scrollbar_drag_scrolls_without_clicking_message_and_loads_older() {
    let me = make_user(Uuid::new_v4(), "Алексей", false);
    let peer = make_user(Uuid::new_v4(), "Мария", false);
    let chat_id = Uuid::new_v4();
    let messages: Vec<MessageDto> = (1..=40)
        .map(|seq| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id: peer.id,
            client_msg_id: Uuid::new_v4(),
            body: format!("Сообщение #{seq} с длинным текстом https://example.com/{seq}"),
            reply_to_id: None,
            edited_at: None,
            deleted_at: None,
            created_at: ts_now(),
            attachments: Vec::new(),
            reactions: Vec::new(),
        })
        .collect();

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me.clone()),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 40,
            last_read_seq: 40,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Сообщение #40".to_string()),
            last_message_at: Some(ts_now()),
            active_call_id: None,
        }],
        selected_chat_id: Some(chat_id),
        messages,
        has_older_messages: true,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    render_once(&mut app);

    let vp = app.chat_feed().layout().feed_viewport_rect;
    let lane_x = vp.right() - 4.0;
    let geom = app
        .chat_feed()
        .scroll
        .geometry(vp, 1.0)
        .expect("overflowing chat feed must have scrollbar geometry");

    // Hover over scrollbar lane -> Pointer cursor.
    app.handle_event(UiInputEvent::MouseMove {
        x_dp: lane_x,
        y_dp: geom.thumb_rect.y + 10.0,
    });
    render_once(&mut app);
    assert_eq!(app.desired_cursor(), rudis_ui::UiCursor::Pointer);

    // Press in track below thumb -> jumps scroll down without clicking message content.
    let press_actions = app.handle_event(click(lane_x, vp.bottom() - 20.0));
    assert!(
        press_actions.is_empty(),
        "scrollbar click must not click through to message content, got {press_actions:?}"
    );
    assert!(app.chat_feed().scroll.is_dragging());
    assert!(app.chat_feed().scroll.offset_dp(1.0) > 100.0);

    // Drag up to the very top even with x far left of the lane -> emits LoadOlderMessages.
    let drag_actions = app.handle_event(UiInputEvent::MouseMove {
        x_dp: vp.x - 100.0,
        y_dp: vp.y,
    });
    assert_eq!(app.chat_feed().scroll.offset_dp(1.0), 0.0);
    assert!(
        drag_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { chat_id: id }) if *id == chat_id)),
        "dragging chat scrollbar to top must emit LoadOlderMessages"
    );

    // Release mouse -> drag ends cleanly and animations are idle (0 CPU).
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: vp.x - 100.0,
        y_dp: vp.y,
        modifiers: Modifiers::default(),
    });
    assert!(!app.chat_feed().scroll.is_dragging());
    assert!(!app.has_active_animations());
}

#[test]
fn consecutive_messages_group_under_five_minutes_and_break_on_author_time_or_reply() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();
    let t0 = ts_now();

    let mk_msg =
        |seq: i64, sender_id: Uuid, offset_secs: i64, reply_to_id: Option<Uuid>| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id,
            client_msg_id: Uuid::new_v4(),
            body: format!("Короткое сообщение #{seq}"),
            reply_to_id,
            edited_at: None,
            deleted_at: None,
            created_at: t0 + chrono::Duration::seconds(offset_secs),
            attachments: Vec::new(),
            reactions: Vec::new(),
        };

    let m1 = mk_msg(1, peer.id, 0, None);
    let m2_grouped = mk_msg(2, peer.id, 120, None);
    let m2_boundary_in = mk_msg(10, peer.id, 299, None);
    let m2_boundary_out = mk_msg(11, peer.id, 300, None);
    let m3_reply = mk_msg(3, peer.id, 150, Some(m1.id));
    let m4_late = mk_msg(4, peer.id, 150 + 301, None);
    let m5_other = mk_msg(5, me.id, 150 + 320, None);

    assert!(!is_message_grouped(None, &m1));
    assert!(is_message_grouped(Some(&m1), &m2_grouped));
    assert!(
        is_message_grouped(Some(&m1), &m2_boundary_in),
        "299s delta must still group"
    );
    assert!(
        !is_message_grouped(Some(&m1), &m2_boundary_out),
        "exact 300s delta must not group"
    );
    assert!(!is_message_grouped(Some(&m2_grouped), &m3_reply));
    assert!(!is_message_grouped(Some(&m3_reply), &m4_late));
    assert!(!is_message_grouped(Some(&m4_late), &m5_other));

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me.clone()),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 5,
            last_read_seq: 5,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some(m5_other.body.clone()),
            last_message_at: Some(m5_other.created_at),
            active_call_id: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: vec![
            m1.clone(),
            m2_grouped.clone(),
            m3_reply.clone(),
            m4_late.clone(),
            m5_other.clone(),
        ],
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    // First render measures actual heights and populates the height cache;
    // second render positions rows using those exact cached heights.
    render_once(&mut app);
    render_once(&mut app);

    let rows = &app.chat_feed().layout().message_rows;
    assert_eq!(rows.len(), 5, "all 5 messages should be visible");

    let r1 = rows.iter().find(|(id, _)| *id == m1.id).unwrap().1;
    let r2 = rows.iter().find(|(id, _)| *id == m2_grouped.id).unwrap().1;
    let r3 = rows.iter().find(|(id, _)| *id == m3_reply.id).unwrap().1;
    let r4 = rows.iter().find(|(id, _)| *id == m4_late.id).unwrap().1;
    let r5 = rows.iter().find(|(id, _)| *id == m5_other.id).unwrap().1;

    assert!(
        r2.h < r1.h - 15.0,
        "grouped message height ({}) should be noticeably smaller than ungrouped ({})",
        r2.h,
        r1.h
    );
    assert!(
        r4.h > r2.h + 15.0 && r5.h > r2.h + 15.0 && r3.h > r2.h + 15.0,
        "reply, >5m gap, and new author messages must not be grouped"
    );

    let gap_grouped = r2.y - r1.bottom();
    let gap_new_group = r4.y - r3.bottom();
    let gap_other_author = r5.y - r4.bottom();
    assert!(
        (gap_grouped - 3.0).abs() <= 1.5,
        "expected ~3dp gap before grouped message, got {gap_grouped}"
    );
    assert!(
        (gap_new_group - 14.0).abs() <= 1.5,
        "expected ~14dp gap before >5m message, got {gap_new_group}"
    );
    assert!(
        (gap_other_author - 14.0).abs() <= 1.5,
        "expected ~14dp gap before new author message, got {gap_other_author}"
    );
}

#[test]
fn animated_gif_plays_reuses_texture_shows_badge_and_stops_on_chat_switch() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let gif_id = Uuid::new_v4();

    let frame0_rgba = vec![
        255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];
    let frame1_rgba = vec![
        0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
    ];
    let decoded_gif = Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: false,
        rgba: frame0_rgba.clone(),
        frames: vec![
            DecodedFrame {
                rgba: frame0_rgba.clone(),
                delay_ms: 80,
            },
            DecodedFrame {
                rgba: frame1_rgba.clone(),
                delay_ms: 80,
            },
        ],
    });

    let chats = vec![
        ChatSummaryView {
            id: chat_a,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("GIF".to_string()),
            last_message_at: Some(ts_now()),
            active_call_id: None,
        },
        ChatSummaryView {
            id: chat_b,
            kind: ChatKind::Dm,
            title: "Пустой чат".to_string(),
            raw_title: None,
            peer_user_id: Some(Uuid::new_v4()),
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        },
    ];

    let msg = MessageDto {
        id: Uuid::new_v4(),
        chat_id: chat_a,
        seq: 1,
        sender_id: peer.id,
        client_msg_id: Uuid::new_v4(),
        body: "Смотри гифку".to_string(),
        reply_to_id: None,
        edited_at: None,
        deleted_at: None,
        created_at: ts_now(),
        attachments: vec![AttachmentDto {
            id: gif_id,
            chat_id: chat_a,
            uploader_id: peer.id,
            kind: AttachmentKind::Image,
            original_filename: "party.gif".to_string(),
            mime_type: "image/gif".to_string(),
            size_bytes: 12_345,
            width: Some(320),
            height: Some(240),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: ts_now(),
        }],
        reactions: Vec::new(),
    };

    let mut decoded_images = HashMap::new();
    decoded_images.insert(gif_id, decoded_gif);

    let snap_a = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me.clone()),
        ws_state: WsConnectionState::Connected,
        chats: chats.clone(),
        selected_chat_id: Some(chat_a),
        messages: vec![msg],
        decoded_images,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap_a);

    // Frame 0 render: uploads frame 0, marks GIF active, and renders the GIF badge.
    let list0 = render_once(&mut app);
    assert!(
        app.has_active_animations(),
        "visible animated GIF must keep has_active_animations() == true"
    );

    let uploads0: Vec<_> = list0
        .cmds()
        .iter()
        .filter_map(|c| match *c {
            DrawCmd::UploadTexture(u) => Some(u),
            _ => None,
        })
        .collect();
    assert_eq!(
        uploads0.len(),
        1,
        "expected exactly 1 texture upload for frame 0"
    );
    let tex_id = uploads0[0].tex;
    let px0 = &list0.texture_pixels()[uploads0[0].offset..uploads0[0].offset + frame0_rgba.len()];
    assert_eq!(
        px0,
        frame0_rgba.as_slice(),
        "first upload must be frame 0 pixels"
    );

    // Verify GIF badge rounded rect + "GIF" glyph quads inside the top-left of the image card.
    let img_rect = app
        .chat_feed()
        .layout()
        .image_hits
        .iter()
        .find(|(id, _)| *id == gif_id)
        .expect("GIF image hit-box must be recorded")
        .1;
    let badge_quad = list0
        .quads()
        .iter()
        .find(|q| {
            q.kind() == QuadKind::Rounded
                && (q.rect[0] - (img_rect.x + 8.0)).abs() <= 1.5
                && (q.rect[1] - (img_rect.y + 8.0)).abs() <= 1.5
                && q.rect[2] >= 24.0
                && q.rect[2] <= 64.0
                && q.rect[3] >= 16.0
                && q.rect[3] <= 32.0
        })
        .expect("expected GIF badge rounded rect in top-left corner of image card");
    let badge_glyph_count = list0
        .quads()
        .iter()
        .filter(|q| {
            q.kind() == QuadKind::Glyph
                && q.rect[0] >= badge_quad.rect[0] - 1.0
                && q.rect[1] >= badge_quad.rect[1] - 1.0
                && q.rect[0] + q.rect[2] <= badge_quad.rect[0] + badge_quad.rect[2] + 1.0
                && q.rect[1] + q.rect[3] <= badge_quad.rect[1] + badge_quad.rect[3] + 1.0
        })
        .count();
    assert_eq!(
        badge_glyph_count, 3,
        "expected 3 glyphs ('G', 'I', 'F') inside GIF badge"
    );

    // Re-rendering without advancing past delay_ms must NOT request redraw or re-upload texture.
    assert!(
        !app.tick_animations(0.030),
        "tick_animations must return false before GIF frame delay elapses"
    );
    assert!(app.has_active_animations());
    let list_same = render_once(&mut app);
    let uploads_same = list_same
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
        .count();
    assert_eq!(
        uploads_same, 0,
        "no redundant texture upload before GIF frame delay elapses"
    );

    // Advancing past 80ms switches to frame 1 and reuses the exact same TextureId.
    assert!(app.tick_animations(0.060));
    let list1 = render_once(&mut app);
    let uploads1: Vec<_> = list1
        .cmds()
        .iter()
        .filter_map(|c| match *c {
            DrawCmd::UploadTexture(u) => Some(u),
            _ => None,
        })
        .collect();
    assert_eq!(uploads1.len(), 1, "expected 1 upload on frame switch");
    assert_eq!(
        uploads1[0].tex, tex_id,
        "animated GIF must reuse the same TextureId across frames"
    );
    let px1 = &list1.texture_pixels()[uploads1[0].offset..uploads1[0].offset + frame1_rgba.len()];
    assert_eq!(
        px1,
        frame1_rgba.as_slice(),
        "second upload must be frame 1 pixels"
    );

    // Switching to another chat with no GIF stops animations (0 CPU).
    let snap_b = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats,
        selected_chat_id: Some(chat_b),
        messages: Vec::new(),
        ..AppStateSnapshot::default()
    };
    app.apply_snapshot(snap_b);
    let _ = render_once(&mut app);
    assert!(
        !app.has_active_animations(),
        "has_active_animations() must be false after switching to a chat without animated GIFs"
    );
}

#[test]
fn gif_tick_animations_avoids_redundant_redraws_and_reports_wake_delay() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();
    let gif_id = Uuid::new_v4();

    let frame0_rgba = vec![
        255u8, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];
    let frame1_rgba = vec![
        0u8, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
    ];
    let decoded_gif = Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        rgba: frame0_rgba.clone(),
        has_alpha: false,
        frames: vec![
            DecodedFrame {
                rgba: frame0_rgba,
                delay_ms: 100,
            },
            DecodedFrame {
                rgba: frame1_rgba,
                delay_ms: 100,
            },
        ],
    });

    let msg = MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq: 1,
        sender_id: peer.id,
        client_msg_id: Uuid::new_v4(),
        body: "GIF 100ms".to_string(),
        reply_to_id: None,
        edited_at: None,
        deleted_at: None,
        created_at: ts_now(),
        attachments: vec![AttachmentDto {
            id: gif_id,
            chat_id,
            uploader_id: peer.id,
            kind: AttachmentKind::Image,
            original_filename: "loop.gif".to_string(),
            mime_type: "image/gif".to_string(),
            size_bytes: 2048,
            width: Some(120),
            height: Some(120),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: ts_now(),
        }],
        reactions: Vec::new(),
    };

    let mut decoded_images = HashMap::new();
    decoded_images.insert(gif_id, decoded_gif);

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: vec![msg],
        decoded_images,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    assert_eq!(app.next_animation_wake(), Some(Duration::from_millis(100)));
    assert!(
        !app.has_smooth_animations(),
        "GIF-only state must not report smooth animations"
    );
    assert!(
        !app.tick_animations(0.016),
        "16ms elapsed on 100ms GIF must not request a redraw"
    );
    assert!(app.has_active_animations());
    assert!(!app.has_smooth_animations());
    assert_eq!(app.next_animation_wake(), Some(Duration::from_millis(84)));
    assert!(
        app.tick_animations(0.084),
        "reaching 100ms delay must advance GIF frame and return true"
    );
    // Full 100ms tick advances the next frame in one step (not clamped to 16ms).
    assert!(
        app.tick_animations(0.1),
        "tick_animations(0.1) must deliver full 100ms dt to GIF timers"
    );
}

#[test]
fn ctrl_v_in_auth_and_sidebar_search_disallows_attachments_while_composer_allows() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let paste_key = UiInputEvent::KeyDown {
        key: KeyCode::V,
        modifiers: ctrl,
        physical_key: None,
    };

    // 1. Auth screen: Ctrl+V in focused input must set allow_attachments = false.
    let mut auth_app = UiApp::new();
    let _ = render_once(&mut auth_app);
    let auth_actions = auth_app.handle_event(paste_key.clone());
    assert_eq!(
        auth_actions,
        vec![UiAction::RequestPaste {
            allow_attachments: false
        }],
        "Ctrl+V on auth screen must disallow attachments"
    );

    // 2. Authenticated chat: Ctrl+V in sidebar search must set allow_attachments = false.
    let mut chat_app = UiApp::new();
    let (me, peer, chat_id) = (
        make_user(Uuid::new_v4(), "Alice", false),
        make_user(Uuid::new_v4(), "Bob", false),
        Uuid::new_v4(),
    );
    chat_app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        ..AppStateSnapshot::default()
    });
    let _ = render_once(&mut chat_app);
    chat_app.sidebar_mut().search_input.set_focused(true);
    chat_app.chat_feed_mut().composer.set_focused(false);
    let sidebar_actions = chat_app.handle_event(paste_key.clone());
    assert_eq!(
        sidebar_actions,
        vec![UiAction::RequestPaste {
            allow_attachments: false
        }],
        "Ctrl+V in sidebar search must disallow attachments"
    );

    // 3. Chat composer focused: Ctrl+V sets allow_attachments = true.
    chat_app.sidebar_mut().search_input.set_focused(false);
    chat_app.chat_feed_mut().composer.set_focused(true);
    let composer_actions = chat_app.handle_event(paste_key);
    assert_eq!(
        composer_actions,
        vec![UiAction::RequestPaste {
            allow_attachments: true
        }],
        "Ctrl+V in chat composer must allow attachments"
    );
}

#[test]
fn evicted_decoded_image_queues_free_texture_on_next_render() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();
    let img_id = Uuid::new_v4();

    let rgba = vec![
        10u8, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255,
    ];
    let decoded = Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        rgba,
        has_alpha: false,
        frames: Vec::new(),
    });

    let msg = MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq: 1,
        sender_id: peer.id,
        client_msg_id: Uuid::new_v4(),
        body: "Фото".to_string(),
        reply_to_id: None,
        edited_at: None,
        deleted_at: None,
        created_at: ts_now(),
        attachments: vec![AttachmentDto {
            id: img_id,
            chat_id,
            uploader_id: peer.id,
            kind: AttachmentKind::Image,
            original_filename: "photo.png".to_string(),
            mime_type: "image/png".to_string(),
            size_bytes: 1024,
            width: Some(120),
            height: Some(120),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: ts_now(),
        }],
        reactions: Vec::new(),
    };

    let mut decoded_images = HashMap::new();
    decoded_images.insert(img_id, decoded);

    let snap_loaded = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: vec![msg],
        decoded_images,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap_loaded.clone());
    let list0 = render_once(&mut app);
    let uploaded_tex = list0
        .cmds()
        .iter()
        .find_map(|c| match *c {
            DrawCmd::UploadTexture(u) => Some(u.tex),
            _ => None,
        })
        .expect("decoded image must upload a texture");

    // Simulate LRU eviction from snapshot.decoded_images.
    let mut snap_evicted = snap_loaded;
    snap_evicted.decoded_images.clear();
    app.apply_snapshot(snap_evicted);
    let list1 = render_once(&mut app);
    let freed = list1
        .cmds()
        .iter()
        .any(|c| matches!(*c, DrawCmd::FreeTexture(tid) if tid == uploaded_tex));
    assert!(
        freed,
        "evicted decoded image texture must emit DrawCmd::FreeTexture"
    );
}

#[test]
fn load_older_messages_only_on_upward_scroll_and_deduplicated() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();

    let make_messages = |start_seq: i64, end_seq: i64| -> Vec<MessageDto> {
        (start_seq..=end_seq)
            .map(|seq| MessageDto {
                id: Uuid::new_v4(),
                chat_id,
                seq,
                sender_id: peer.id,
                client_msg_id: Uuid::new_v4(),
                body: format!("Длинное сообщение #{seq} для переполнения ленты чата"),
                reply_to_id: None,
                edited_at: None,
                deleted_at: None,
                created_at: ts_now() + chrono::Duration::seconds(seq * 400),
                attachments: Vec::new(),
                reactions: Vec::new(),
            })
            .collect()
    };

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me.clone()),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 80,
            last_read_seq: 80,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: make_messages(50, 80),
        has_older_messages: true,
        ..AppStateSnapshot::default()
    };

    let mut initial_snap = snap.clone();
    initial_snap.has_older_messages = false;

    let mut app = UiApp::new();
    app.apply_snapshot(initial_snap);
    let _ = render_once(&mut app);

    let vp = app.chat_feed().layout().feed_viewport_rect;
    let cx = vp.x + vp.w * 0.5;
    let cy = vp.y + vp.h * 0.5;

    // Chat opens pinned at the bottom; scroll to the very top before enabling has_older_messages.
    for _ in 0..30 {
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: -500.0,
            x_dp: cx,
            y_dp: cy,
        });
        app.settle_animations();
    }
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    // At the very top (offset == 0). Scrolling DOWN must NOT trigger LoadOlderMessages.
    let acts_down = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: 40.0,
        x_dp: cx,
        y_dp: cy,
    });
    assert!(
        !acts_down
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { .. }))),
        "scrolling down from top must not emit LoadOlderMessages"
    );

    // Return to top and scroll UP: emits LoadOlderMessages once.
    app.settle_animations();
    let acts_up1 = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -80.0,
        x_dp: cx,
        y_dp: cy,
    });
    let load_count1 = acts_up1
        .iter()
        .filter(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { .. })))
        .count();
    assert_eq!(
        load_count1, 1,
        "first upward scroll at top must emit LoadOlderMessages"
    );

    // Repeated upward scrolls and scrollbar MouseMove drags must be deduplicated for same first seq.
    let acts_up2 = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -40.0,
        x_dp: cx,
        y_dp: cy,
    });
    assert!(
        !acts_up2
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { .. }))),
        "repeated upward scroll before older messages arrive must be deduplicated"
    );

    let lane_x = vp.right() - 4.0;
    let _ = app.handle_event(click(lane_x, vp.y + 40.0));
    let drag_acts1 = app.handle_event(UiInputEvent::MouseMove {
        x_dp: lane_x,
        y_dp: vp.y + 2.0,
    });
    let drag_acts2 = app.handle_event(UiInputEvent::MouseMove {
        x_dp: lane_x,
        y_dp: vp.y + 1.0,
    });
    assert!(
        !drag_acts1
            .iter()
            .chain(drag_acts2.iter())
            .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { .. }))),
        "scrollbar drag moves must not spam LoadOlderMessages for the same oldest seq"
    );
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: lane_x,
        y_dp: vp.y + 1.0,
        modifiers: Modifiers::default(),
    });

    // Once older messages arrive (seq 20..80), deduplication resets.
    let mut snap_older = snap;
    snap_older.messages = make_messages(20, 80);
    app.apply_snapshot(snap_older);
    let _ = render_once(&mut app);
    let acts_up3 = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -40.0,
        x_dp: cx,
        y_dp: cy,
    });
    assert!(
        acts_up3
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadOlderMessages { .. }))),
        "LoadOlderMessages must fire again after older messages lower the oldest seq"
    );
}

#[test]
fn scrollbar_drag_release_works_with_active_incoming_call() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();

    let messages: Vec<MessageDto> = (1..=40)
        .map(|seq| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id: peer.id,
            client_msg_id: Uuid::new_v4(),
            body: format!("Сообщение #{seq} для переполнения ленты и появления скроллбара"),
            reply_to_id: None,
            edited_at: None,
            deleted_at: None,
            created_at: ts_now() + chrono::Duration::seconds(seq * 400),
            attachments: Vec::new(),
            reactions: Vec::new(),
        })
        .collect();

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 40,
            last_read_seq: 40,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    let vp = app.chat_feed().layout().feed_viewport_rect;
    let lane_x = vp.right() - 4.0;
    let _ = app.handle_event(click(lane_x, vp.y + 40.0));
    assert!(
        app.chat_feed().scroll.is_dragging(),
        "clicking feed scrollbar lane must start drag"
    );

    // Incoming DM call card appears while the user is dragging the scrollbar.
    snap.incoming_call = Some(IncomingCallState {
        call_id: Uuid::new_v4(),
        chat_id,
        caller_id: peer.id,
        caller_name: peer.display_name.clone(),
        with_video: false,
        received_at: ts_now(),
    });
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    let card = app.call_panel().incoming_layout().card_rect;
    let rel_x = card.x + card.w * 0.5;
    let rel_y = card.y + card.h * 0.5;
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: rel_x,
        y_dp: rel_y,
        modifiers: Modifiers::default(),
    });
    assert!(
        !app.chat_feed().scroll.is_dragging(),
        "MouseUp over incoming call card must still release active scrollbar drag"
    );
}

#[test]
fn ctrl_c_in_sidebar_search_does_not_overwrite_with_chat_selection() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: vec![MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq: 1,
            sender_id: peer.id,
            client_msg_id: Uuid::new_v4(),
            body: "Текст сообщения в чате".to_string(),
            reply_to_id: None,
            edited_at: None,
            deleted_at: None,
            created_at: ts_now(),
            attachments: Vec::new(),
            reactions: Vec::new(),
        }],
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    let block = app
        .chat_feed()
        .layout()
        .text_blocks
        .first()
        .expect("rendered message must expose a selectable text block")
        .rect;
    let y = block.y + block.h * 0.5;
    let _ = app.handle_event(click(block.x + 2.0, y));
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: block.right() - 2.0,
        y_dp: y,
    });
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: block.right() - 2.0,
        y_dp: y,
        modifiers: Modifiers::default(),
    });
    assert!(
        app.chat_feed().text_selection.is_some(),
        "dragging across message text must create a chat selection"
    );

    // Focus sidebar search directly while chat text selection is still active, select all, Ctrl+C.
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    app.sidebar_mut().search_input.set_value("поиск сайдбара");
    app.sidebar_mut().search_input.set_focused(true);
    let _ = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::A,
        modifiers: ctrl,
        physical_key: None,
    });
    let copy_actions = app.handle_event(UiInputEvent::KeyDown {
        key: KeyCode::C,
        modifiers: ctrl,
        physical_key: None,
    });
    let copied: Vec<&str> = copy_actions
        .iter()
        .filter_map(|a| match a {
            UiAction::CopyToClipboard(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        copied,
        vec!["поиск сайдбара"],
        "Ctrl+C in sidebar search must emit only sidebar search text"
    );

    // Clicking outside feed_viewport_rect must clear chat text selection.
    let _ = app.handle_event(click(10.0, 10.0));
    assert!(
        app.chat_feed().text_selection.is_none(),
        "left-press outside feed_viewport_rect must clear text_selection"
    );
}

#[test]
fn text_selection_drag_release_over_call_panel_clears_dragging() {
    let me = make_user(Uuid::new_v4(), "Alice", false);
    let peer = make_user(Uuid::new_v4(), "Bob", false);
    let chat_id = Uuid::new_v4();

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(me),
        ws_state: WsConnectionState::Connected,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: peer.display_name.clone(),
            raw_title: None,
            peer_user_id: Some(peer.id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            active_call_id: None,
            last_message_at: None,
            last_message_preview: None,
        }],
        selected_chat_id: Some(chat_id),
        messages: vec![MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq: 1,
            sender_id: peer.id,
            client_msg_id: Uuid::new_v4(),
            body: "Выделяемый текст в ленте чата".to_string(),
            reply_to_id: None,
            edited_at: None,
            deleted_at: None,
            created_at: ts_now(),
            attachments: Vec::new(),
            reactions: Vec::new(),
        }],
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = render_once(&mut app);

    let block = app
        .chat_feed()
        .layout()
        .text_blocks
        .first()
        .expect("rendered message must expose a selectable text block")
        .rect;
    let y = block.y + block.h * 0.5;
    let _ = app.handle_event(click(block.x + 2.0, y));
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: block.right() - 2.0,
        y_dp: y,
    });
    assert!(
        app.chat_feed().is_selecting_text(),
        "dragging across message text must set is_selecting_text() == true"
    );

    snap.incoming_call = Some(IncomingCallState {
        call_id: Uuid::new_v4(),
        chat_id,
        caller_id: peer.id,
        caller_name: peer.display_name.clone(),
        with_video: false,
        received_at: ts_now(),
    });
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    let card = app.call_panel().incoming_layout().card_rect;
    let _ = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: card.x + card.w * 0.5,
        y_dp: card.y + card.h * 0.5,
        modifiers: Modifiers::default(),
    });
    assert!(
        !app.chat_feed().is_selecting_text(),
        "MouseUp over incoming call card must clear text selection dragging"
    );
}
