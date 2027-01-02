//! Unit & integration tests for mobile `Chat`, `GifEmojiPicker`, `MediaViewer`,
//! and the «Участники и поиск по чату» bottom sheet.

use chrono::{Duration, TimeZone, Utc};
use rudis_core::ui_contract::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, ChatSummaryView, CoreCommand,
};
use rudis_draw::DrawList;
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberDto, ChatMemberRole, FavoriteGifDto,
    GifCategoryDto, GifItemDto, MessageDto, StickerItemDto, UserDto, UserKind,
};
use rudis_text::TextSystem;
use uuid::Uuid;

use crate::avatar_cache::AvatarTextureCache;
use crate::call_panel::VideoTexturePool;
use crate::mobile::chat::ChatSheetTab;
use crate::mobile::gesture::{LONG_PRESS_NS, TouchAction, TouchInput};
use crate::mobile::ime::ImeFieldId;
use crate::mobile::media_viewer::MediaViewerItem;
use crate::mobile::picker::{GifSubtab, PICKER_SEARCH_DEBOUNCE_NS, PickerMode, PickerTab};
use crate::mobile::stack::{BOTTOM_SHEET_DEADZONE_NS, BackResult, BottomSheetKind, ScreenId};
use crate::mobile::{MobileFrameCtx, MobileOutput, MobileUi, ShellEffect};

fn make_user(id: Uuid, name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(name.to_lowercase()),
        display_name: name.to_owned(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        last_seen_at: None,
        avatar_hash: None,
        created_at: Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap(),
    }
}

fn make_message(
    chat_id: Uuid,
    seq: i64,
    sender_id: Uuid,
    body: &str,
    secs_offset: i64,
    reply_to_id: Option<Uuid>,
) -> MessageDto {
    let base = Utc.with_ymd_and_hms(2026, 1, 1, 14, 20, 0).unwrap();
    MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq,
        sender_id,
        client_msg_id: Uuid::new_v4(),
        reply_to_id,
        body: body.to_owned(),
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at: base + Duration::seconds(secs_offset),
        edited_at: None,
        deleted_at: None,
    }
}

fn base_snapshot(chat_id: Uuid, me_id: Uuid, peer_id: Uuid) -> AppStateSnapshot {
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(make_user(me_id, "Сергей")),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Команда Rudis".to_owned(),
            raw_title: Some("Команда Rudis".to_owned()),
            unread_count: 0,
            last_msg_seq: 10,
            last_read_seq: 10,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    snap.chat_members.insert(
        chat_id,
        vec![
            ChatMemberDto {
                user_id: me_id,
                username: Some("sergey".to_owned()),
                display_name: "Сергей".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: peer_id,
                username: Some("maksim".to_owned()),
                display_name: "Максим".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            },
        ],
    );
    snap
}

fn run_frame(ui: &mut MobileUi, snapshot: &AppStateSnapshot, t_ns: u64) -> MobileOutput {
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
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: t_ns,
    })
}

fn tap_rect(ui: &mut MobileUi, rect: rudis_draw::Rect, scale: f32, t_ns: u64) {
    let cx = (rect.x + rect.w * 0.5) * scale;
    let cy = (rect.y + rect.h * 0.5) * scale;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: t_ns,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: t_ns + 20_000_000,
    });
}

#[test]
fn test_chat_single_left_stream_grouping_5min_and_no_read_checkmarks() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);

    let mut m1 = make_message(chat_id, 1, peer_id, "Первое сообщение", 0, None);
    m1.attachments.push(AttachmentDto {
        id: att_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "photo.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 12_345,
        width: Some(800),
        height: Some(600),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: m1.created_at,
    });
    let m2 = make_message(chat_id, 2, peer_id, "Второе через 2 минуты", 120, None);
    let m3 = make_message(chat_id, 3, peer_id, "Третье через 6 минут", 480, None);
    let m4 = make_message(
        chat_id,
        4,
        me_id,
        "Мой ответ в том же левом потоке",
        500,
        None,
    );
    snap.messages = vec![m1, m2, m3, m4];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let out = run_frame(&mut ui, &snap, 2_000_000);

    assert_eq!(out.next_frame_ms, None, "idle chat must run at 0 FPS");
    let rows = &ui.chat().layout().rendered_rows;
    assert_eq!(rows.len(), 4);

    // Single left-aligned stream: own and peer messages share exact left x_dp.
    assert!((rows[0].content_x_dp - rows[3].content_x_dp).abs() < 0.01);
    assert!(rows[3].is_own);

    // 5-minute grouping: m2 grouped under m1; m3 (>5 min later) not grouped; m4 different author.
    assert!(!rows[0].is_grouped);
    assert!(rows[0].has_avatar);
    assert!(rows[1].is_grouped);
    assert!(!rows[1].has_avatar);
    assert!(!rows[2].is_grouped);
    assert!(!rows[3].is_grouped);

    // Strictly no read checkmarks on any message.
    assert!(rows.iter().all(|r| !r.has_read_checkmark));

    // Visible image & avatars are pinned in MobileUi for TrimMemory protection.
    assert!(ui.pinned_image_ids().contains(&att_id));
    assert!(ui.pinned_avatar_ids().contains(&peer_id));
    assert!(ui.pinned_avatar_ids().contains(&me_id));
}

#[test]
fn test_chat_jump_to_bottom_button_no_counter_and_reply_bar() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);

    // 25 messages to exceed one viewport height so feed scrolls.
    let mut msgs = Vec::new();
    for i in 0..25 {
        let sender = if i % 2 == 0 { peer_id } else { me_id };
        msgs.push(make_message(
            chat_id,
            i + 1,
            sender,
            &format!(
                "Сообщение номер {} с достаточным текстом для прокрутки",
                i + 1
            ),
            i * 60,
            None,
        ));
    }
    let reply_target_id = msgs[24].id;
    snap.messages = msgs;
    snap.typing_users.insert(chat_id, vec!["Максим".to_owned()]);

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // At bottom: jump-to-bottom button is hidden.
    assert!(ui.chat().layout().jump_to_bottom_rect.is_none());
    assert_eq!(
        ui.chat().layout().typing_text.as_deref(),
        Some("Максим печатает…")
    );

    // Scroll up far from bottom: «↓ Вниз» appears strictly WITHOUT numeric counter.
    ui.chat_mut().set_scroll_y_px(0.0);
    let _ = run_frame(&mut ui, &snap, 3_000_000);
    let jump_rect = ui
        .chat()
        .layout()
        .jump_to_bottom_rect
        .expect("jump-to-bottom button must appear when scrolled up");
    assert_eq!(
        ui.chat().layout().jump_to_bottom_label.as_deref(),
        Some("↓ Вниз")
    );

    // Tapping «↓ Вниз» returns to bottom.
    tap_rect(&mut ui, jump_rect, 2.0, 10_000_000);
    let _ = run_frame(&mut ui, &snap, 40_000_000);
    assert!(ui.chat().layout().jump_to_bottom_rect.is_none());

    // Reply bar renders above composer and attaches reply_to_id on send.
    ui.chat_mut().set_reply_to(Some(reply_target_id));
    let _ = run_frame(&mut ui, &snap, 50_000_000);
    assert!(ui.chat().layout().reply_bar_rect.is_some());
    assert!(
        ui.chat()
            .layout()
            .reply_bar_text
            .as_deref()
            .is_some_and(|t| t.starts_with("Ответ на "))
    );

    ui.on_ime_text(ImeFieldId::ChatComposer, "Принято!".to_owned());
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 60_000_000);
    let out = run_frame(&mut ui, &snap, 90_000_000);
    assert!(out.commands.contains(&CoreCommand::SendMessage {
        chat_id,
        body: "Принято!".to_owned(),
        reply_to_id: Some(reply_target_id),
        attachment_ids: Vec::new(),
    }));
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert!(ui.chat().reply_to_id().is_none());
}

#[test]
fn test_picker_gifs_has_categories_trends_favorites_and_klipy_footer() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.gif_categories.push(GifCategoryDto {
        name: "Реакции".to_owned(),
        query: "reactions".to_owned(),
        preview_url: String::new(),
    });
    snap.gif_items.push(GifItemDto {
        id: "gif_1".to_owned(),
        title: "Погнали!".to_owned(),
        gif_url: "https://klipy.example/1.gif".to_owned(),
        preview_url: "https://klipy.example/1_p.gif".to_owned(),
        width: 200,
        height: 150,
    });
    snap.gif_favorites.push(FavoriteGifDto {
        gif_key: "gif_1".to_owned(),
        title: "Погнали!".to_owned(),
        attachment_id: None,
        gif_url: "https://klipy.example/1.gif".to_owned(),
        preview_url: "https://klipy.example/1_p.gif".to_owned(),
        width: 200,
        height: 150,
        content_sha256: None,
        created_at: Utc::now(),
    });

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    ui.picker_mut().open_composer(PickerTab::Gifs);
    ui.ime_mut().set_picker_open(true);
    let _ = run_frame(&mut ui, &snap, 10_000_000);

    let layout = ui.picker().layout().clone();
    assert_eq!(
        layout.visible_tabs,
        vec![PickerTab::Gifs, PickerTab::Stickers, PickerTab::Emoji]
    );
    assert!(layout.has_categories_subtab);
    assert!(layout.has_trends_subtab);
    assert!(layout.has_favorites_subtab);
    assert_eq!(layout.favorites_label.as_deref(), Some("★ Избранное (1)"));
    assert!(layout.has_favorite_stars);
    assert_eq!(layout.footer_text.as_deref(), Some("Powered by KLIPY"));

    // Debounce 300 ms: typing into PickerSearch does not fire immediately, fires at +300 ms.
    ui.on_ime_text(ImeFieldId::PickerSearch, "кот".to_owned());
    let early = run_frame(
        &mut ui,
        &snap,
        10_000_000 + PICKER_SEARCH_DEBOUNCE_NS - 1_000_000,
    );
    assert!(
        !early
            .commands
            .iter()
            .any(|c| matches!(c, CoreCommand::SearchGifs { .. }))
    );
    assert!(early.next_frame_ms.is_some());

    let fired = run_frame(&mut ui, &snap, 10_000_000 + PICKER_SEARCH_DEBOUNCE_NS);
    assert!(fired.commands.contains(&CoreCommand::SearchGifs {
        query: "кот".to_owned(),
    }));
    assert_eq!(fired.next_frame_ms, None);

    // Switching to Categories subtab renders category cards.
    ui.picker_mut().set_gif_subtab(GifSubtab::Categories);
    let _ = run_frame(&mut ui, &snap, 500_000_000);
    assert_eq!(ui.picker().layout().category_rects.len(), 1);
}

#[test]
fn test_picker_stickers_has_trends_and_search_without_categories_or_favorites() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.sticker_items.push(StickerItemDto {
        id: "st_1".to_owned(),
        title: "Привет".to_owned(),
        sticker_url: "https://klipy.example/st1.webp".to_owned(),
        preview_url: "https://klipy.example/st1_p.webp".to_owned(),
        width: 256,
        height: 256,
    });

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    ui.picker_mut().open_composer(PickerTab::Stickers);
    ui.ime_mut().set_picker_open(true);
    let _ = run_frame(&mut ui, &snap, 10_000_000);

    let layout = ui.picker().layout().clone();
    assert!(!layout.has_categories_subtab);
    assert!(!layout.has_favorites_subtab);
    assert!(!layout.has_favorite_stars);
    assert!(layout.star_rects.is_empty());
    assert_eq!(layout.search_placeholder, "Поиск стикеров...");
    assert_eq!(layout.footer_text.as_deref(), Some("Powered by KLIPY"));
    assert_eq!(layout.item_rects.len(), 1);

    // Search debounce 300 ms triggers SearchStickers.
    ui.on_ime_text(ImeFieldId::PickerSearch, "привет".to_owned());
    let fired = run_frame(&mut ui, &snap, 10_000_000 + PICKER_SEARCH_DEBOUNCE_NS);
    assert!(fired.commands.contains(&CoreCommand::SearchStickers {
        query: "привет".to_owned(),
    }));
}

#[test]
fn test_picker_emoji_reaction_mode_shows_only_emoji_tab() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let msg_id = Uuid::new_v4();
    let snap = base_snapshot(chat_id, me_id, peer_id);

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    ui.picker_mut().open_reaction(msg_id);
    ui.ime_mut().set_picker_open(true);

    // Attempting to switch to Gifs or Stickers in Reaction mode must be ignored.
    ui.picker_mut().set_tab(PickerTab::Gifs);
    assert_eq!(ui.picker().tab(), PickerTab::Emoji);
    ui.picker_mut().set_tab(PickerTab::Stickers);
    assert_eq!(ui.picker().tab(), PickerTab::Emoji);

    let _ = run_frame(&mut ui, &snap, 10_000_000);
    let layout = ui.picker().layout().clone();
    assert_eq!(layout.visible_tabs, vec![PickerTab::Emoji]);
    assert_eq!(layout.header_title.as_deref(), Some("Реакция"));
    assert!(layout.tab_gifs_rect.is_none());
    assert!(layout.tab_stickers_rect.is_none());
    assert!(layout.footer_text.is_none());
    assert!(!layout.emoji_rects.is_empty());

    // Tapping an emoji emits ToggleReaction and closes the picker.
    let (emoji, rect) = layout.emoji_rects[0];
    tap_rect(&mut ui, rect, 2.0, 20_000_000);
    let out = run_frame(&mut ui, &snap, 50_000_000);
    assert!(out.commands.contains(&CoreCommand::ToggleReaction {
        chat_id,
        message_id: msg_id,
        emoji: emoji.to_owned(),
    }));
    assert!(!ui.ime().is_picker_open());
}

#[test]
fn test_long_press_message_opens_reaction_picker_and_toggles_reaction() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    let msg = make_message(chat_id, 1, peer_id, "Привет, поставь реакцию", 0, None);
    let msg_id = msg.id;
    snap.messages = vec![msg];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // Focus composer first to ensure long-press clears keyboard/composer focus.
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::ChatComposer));
    let _ = run_frame(&mut ui, &snap, 3_000_000);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::ChatComposer));

    let row_rect = ui.chat().layout().rendered_rows[0].row_rect;
    let cx = (row_rect.x + row_rect.w * 0.5) * 2.0;
    let cy = (row_rect.y + row_rect.h * 0.5) * 2.0;
    let t0 = 10_000_000;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: t0,
    });
    // Frame tick at >= LONG_PRESS_NS fires Gesture::LongPress.
    let _ = run_frame(&mut ui, &snap, t0 + LONG_PRESS_NS);
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: t0 + LONG_PRESS_NS + 10_000_000,
    });
    let _ = run_frame(&mut ui, &snap, t0 + LONG_PRESS_NS + 20_000_000);

    assert!(ui.ime().is_picker_open());
    assert_eq!(ui.ime().focused_field(), None);
    assert_eq!(ui.chat().reply_to_id(), None);
    assert_eq!(
        ui.picker().mode(),
        PickerMode::Reaction { message_id: msg_id }
    );
    let layout = ui.picker().layout().clone();
    assert_eq!(layout.visible_tabs, vec![PickerTab::Emoji]);
    assert_eq!(layout.header_title.as_deref(), Some("Реакция"));
    assert!(layout.tab_gifs_rect.is_none());
    assert!(layout.tab_stickers_rect.is_none());
    assert!(!layout.emoji_rects.is_empty());

    let (emoji, rect) = layout.emoji_rects[0];
    let tap_t = t0 + LONG_PRESS_NS + 50_000_000;
    tap_rect(&mut ui, rect, 2.0, tap_t);
    let out = run_frame(&mut ui, &snap, tap_t + 30_000_000);
    assert!(out.commands.contains(&CoreCommand::ToggleReaction {
        chat_id,
        message_id: msg_id,
        emoji: emoji.to_owned(),
    }));
    assert!(!ui.ime().is_picker_open());
}

#[test]
fn test_long_press_deleted_and_unsent_messages_does_not_open_reaction_picker() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);

    let mut deleted = make_message(chat_id, 1, peer_id, "Удалено", 0, None);
    deleted.deleted_at = Some(Utc::now());
    let unsent = make_message(chat_id, 0, me_id, "Локальное из outbox", 10, None);
    snap.messages = vec![deleted, unsent];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);
    assert_eq!(ui.chat().layout().rendered_rows.len(), 2);

    for (idx, row) in ui.chat().layout().rendered_rows.clone().iter().enumerate() {
        let cx = (row.row_rect.x + row.row_rect.w * 0.5) * 2.0;
        let cy = (row.row_rect.y + row.row_rect.h * 0.5) * 2.0;
        let t0 = 10_000_000 + (idx as u64) * 1_000_000_000;
        ui.on_touch(TouchInput {
            action: TouchAction::Down,
            pointer_id: 0,
            x: cx,
            y: cy,
            time_nanos: t0,
        });
        let _ = run_frame(&mut ui, &snap, t0 + LONG_PRESS_NS);
        ui.on_touch(TouchInput {
            action: TouchAction::Up,
            pointer_id: 0,
            x: cx,
            y: cy,
            time_nanos: t0 + LONG_PRESS_NS + 10_000_000,
        });
        let _ = run_frame(&mut ui, &snap, t0 + LONG_PRESS_NS + 20_000_000);
        assert!(
            !ui.ime().is_picker_open(),
            "row {idx} must not open reaction picker"
        );
    }
}

#[test]
fn test_media_viewer_pinch_zoom_swipe_dismiss_and_save_to_downloads_effect() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.attachment_states.insert(
        att_id,
        AttachmentLoadState::Ready {
            local_path: Some("/cache/photo.jpg".to_owned()),
        },
    );

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    ui.open_media_viewer(MediaViewerItem {
        attachment_id: Some(att_id),
        gif_key: None,
        filename: "photo.jpg".to_owned(),
        mime_type: "image/jpeg".to_owned(),
        local_path: None,
        width: Some(1200),
        height: Some(800),
    });
    let out = run_frame(&mut ui, &snap, 5_000_000);
    assert_eq!(ui.stack().current_screen(), ScreenId::MediaViewer);
    assert!(
        out.ime_fields.is_empty(),
        "MediaViewer must hide all IME fields"
    );
    assert_eq!(
        ui.media_viewer().layout().save_label,
        "Сохранить в Загрузки"
    );

    // Tap «Сохранить в Загрузки» -> ShellEffect::SaveToDownloads.
    let save_rect = ui.media_viewer().layout().save_rect;
    tap_rect(&mut ui, save_rect, 2.0, 10_000_000);
    let out = run_frame(&mut ui, &snap, 40_000_000);
    assert!(out.shell_effects.contains(&ShellEffect::SaveToDownloads {
        local_path: "/cache/photo.jpg".to_owned(),
        filename: "photo.jpg".to_owned(),
        mime: "image/jpeg".to_owned(),
    }));

    // Pinch-to-zoom 2× updates PinchZoomState and renders zoom badge.
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 200.0,
        y: 600.0,
        time_nanos: 50_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 1,
        x: 400.0,
        y: 600.0,
        time_nanos: 51_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 1,
        x: 600.0,
        y: 600.0,
        time_nanos: 52_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 1,
        x: 600.0,
        y: 600.0,
        time_nanos: 53_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 200.0,
        y: 600.0,
        time_nanos: 54_000_000,
    });
    let _ = run_frame(&mut ui, &snap, 60_000_000);
    assert!((ui.pinch_zoom().scale - 2.0).abs() < 1e-3);
    assert_eq!(
        ui.media_viewer().layout().zoom_badge.as_deref(),
        Some("2.0×")
    );

    // Reset zoom to 1× and swipe down to dismiss MediaViewer.
    ui.on_back(); // closes viewer; reopen to test swipe-down dismiss explicitly
    assert_eq!(ui.stack().current_screen(), ScreenId::Chat(chat_id));
    assert_eq!(ui.pinch_zoom().scale, 1.0);

    ui.open_media_viewer(MediaViewerItem {
        attachment_id: Some(att_id),
        gif_key: None,
        filename: "photo.jpg".to_owned(),
        mime_type: "image/jpeg".to_owned(),
        local_path: Some("/cache/photo.jpg".to_owned()),
        width: Some(1200),
        height: Some(800),
    });
    let _ = run_frame(&mut ui, &snap, 70_000_000);
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 400.0,
        y: 500.0,
        time_nanos: 80_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x: 400.0,
        y: 900.0,
        time_nanos: 90_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 400.0,
        y: 900.0,
        time_nanos: 100_000_000,
    });
    assert_eq!(
        ui.stack().current_screen(),
        ScreenId::Chat(chat_id),
        "swipe down at 1x zoom must dismiss MediaViewer"
    );
}

#[test]
fn test_chat_search_sheet_owns_ime_field_and_jumps_to_message_seq() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.search_results.push(make_message(
        chat_id,
        42,
        peer_id,
        "Нашли релизный билд",
        0,
        None,
    ));

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // Open «Участники и поиск по чату» sheet via `⋮` header menu button.
    let menu_rect = ui.chat().layout().menu_rect;
    tap_rect(&mut ui, menu_rect, 2.0, 10_000_000);
    ui.chat_mut().sheet_mut().tab = ChatSheetTab::Search;
    let out = run_frame(&mut ui, &snap, 40_000_000);

    // Layer-scoped IME: only SheetChatSearch is exposed; ChatComposer is hidden.
    assert_eq!(out.ime_fields.len(), 1);
    assert_eq!(out.ime_fields[0].id, ImeFieldId::SheetChatSearch);

    // Empty/whitespace search query must NOT emit SearchMessages.
    ui.on_ime_text(ImeFieldId::SheetChatSearch, "   ".to_owned());
    let empty_out = run_frame(&mut ui, &snap, 50_000_000);
    assert!(
        !empty_out
            .commands
            .iter()
            .any(|c| matches!(c, CoreCommand::SearchMessages { .. }))
    );

    // Non-empty query emits SearchMessages.
    ui.on_ime_text(ImeFieldId::SheetChatSearch, "релиз".to_owned());
    let search_out = run_frame(&mut ui, &snap, 60_000_000);
    assert!(search_out.commands.contains(&CoreCommand::SearchMessages {
        chat_id,
        query: "релиз".to_owned(),
    }));

    // Tapping a search result emits JumpAroundSeq and closes sheet with IME reset.
    let (seq, res_rect) = ui.chat().layout().sheet_search_result_rects[0];
    assert_eq!(seq, 42);
    tap_rect(&mut ui, res_rect, 2.0, 70_000_000);
    let jump_out = run_frame(&mut ui, &snap, 100_000_000);
    assert!(
        jump_out
            .commands
            .contains(&CoreCommand::JumpAroundSeq { chat_id, seq: 42 })
    );
    assert!(!ui.stack().has_interactive_overlay());
    assert_eq!(ui.ime_text(ImeFieldId::SheetChatSearch), "");
    assert_eq!(ui.ime().focused_field(), None);
}

#[test]
fn test_chat_empty_and_whitespace_send_rejected_and_overlay_dismiss_resets_ime() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let snap = base_snapshot(chat_id, me_id, peer_id);

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let out = run_frame(&mut ui, &snap, 2_000_000);
    assert!(ui.chat().layout().rendered_rows.is_empty());
    assert_eq!(out.next_frame_ms, None);

    // Sending empty or whitespace-only message must NOT emit SendMessage.
    ui.on_ime_text(ImeFieldId::ChatComposer, "   \n\t  ".to_owned());
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 10_000_000);
    let out = run_frame(&mut ui, &snap, 40_000_000);
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::SendMessage { .. }))
    );

    // Dismissing picker via on_back clears PickerSearch and focus.
    ui.picker_mut().open_composer(PickerTab::Gifs);
    ui.ime_mut().set_picker_open(true);
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::PickerSearch));
    ui.on_ime_text(ImeFieldId::PickerSearch, "кот".to_owned());
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert!(!ui.ime().is_picker_open());
    assert_eq!(ui.ime_text(ImeFieldId::PickerSearch), "");
    assert_eq!(ui.ime().focused_field(), None);

    // Dismissing search sheet via scrim tap (after 400 ms deadzone) resets IME and focus.
    let t_open = 100_000_000_u64;
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, t_open);
    ui.chat_mut().sheet_mut().tab = ChatSheetTab::Search;
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::SheetChatSearch));
    ui.on_ime_text(ImeFieldId::SheetChatSearch, "тест".to_owned());
    let _ = run_frame(&mut ui, &snap, t_open + 10_000_000);

    // Tap scrim at top of screen (y = 10 dp) after 400 ms deadzone.
    let scrim_top = rudis_draw::Rect::new(10.0, 10.0, 40.0, 10.0);
    tap_rect(
        &mut ui,
        scrim_top,
        2.0,
        t_open + BOTTOM_SHEET_DEADZONE_NS + 10_000_000,
    );
    assert!(!ui.stack().has_interactive_overlay());
    assert_eq!(ui.ime_text(ImeFieldId::SheetChatSearch), "");
    assert_eq!(ui.ime().focused_field(), None);
}

#[test]
fn test_chat_composer_ime_rect_excludes_picker_toggle_button() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let snap = base_snapshot(chat_id, me_id, peer_id);

    for (vp, scale) in [((720, 1440), 2.0_f32), ((1080, 2400), 2.625_f32)] {
        let mut ui = MobileUi::new();
        let _ = run_frame(&mut ui, &snap, 1_000_000);
        ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        let out = ui.frame(MobileFrameCtx {
            snapshot: &snap,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: vp,
            scale,
            frame_time_nanos: 2_000_000,
        });

        let picker_r = ui.chat().layout().picker_toggle_rect;
        let composer = out
            .ime_fields
            .iter()
            .find(|f| f.id == ImeFieldId::ChatComposer)
            .expect("ChatComposer IME field must be exported");
        assert!(composer.rect_px.w > 0.0);
        assert!(
            composer.rect_px.x + composer.rect_px.w <= (picker_r.x * scale).round(),
            "ChatComposer EditText rect {:?} must not overlap picker button {:?} at scale {scale}",
            composer.rect_px,
            picker_r
        );
    }
}

#[test]
fn test_chat_revision_bump_without_message_changes_preserves_window_cache() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    for i in 0..6 {
        let sender = if i % 2 == 0 { peer_id } else { me_id };
        snap.messages.push(make_message(
            chat_id,
            i + 1,
            sender,
            &format!("Сообщение #{i}"),
            i * 400,
            None,
        ));
    }
    snap.revision = 1;

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    let initial_layouts = ui.chat().window.layouts;
    assert!(initial_layouts > 0, "initial render must lay out messages");
    assert_eq!(ui.chat().layout().rendered_rows.len(), 6);

    // Bump global revision + unrelated typing/presence changes: Window must NOT rebuild.
    snap.revision = 2;
    snap.typing_users.insert(chat_id, vec!["Максим".to_owned()]);
    snap.online_user_ids.insert(peer_id);
    let _ = run_frame(&mut ui, &snap, 3_000_000);

    assert_eq!(
        ui.chat().window.layouts,
        initial_layouts,
        "global revision bump without message changes must not recreate Window"
    );

    // Mutating an actual message in the active chat updates only that item incrementally.
    snap.revision = 3;
    snap.messages[5].body = "Отредактированное сообщение".to_owned();
    let _ = run_frame(&mut ui, &snap, 4_000_000);

    assert_eq!(ui.chat().sync_meta.revision, 3);
    assert_eq!(
        ui.chat().window.layouts,
        initial_layouts + 1,
        "single-message edit must replace only one item incrementally"
    );
    assert_eq!(ui.chat().layout().rendered_rows.len(), 6);
}

#[test]
fn test_chat_rebuild_preserves_scroll_anchor_when_unpinned() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    for i in 0..120_i64 {
        let sender = if i % 2 == 0 { peer_id } else { me_id };
        snap.messages.push(make_message(
            chat_id,
            i + 1,
            sender,
            &format!("История чата: сообщение #{i} для проверки якоря при пересборке"),
            i * 300,
            None,
        ));
    }
    snap.revision = 1;

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // Initially pinned to bottom: the latest message (index 119) is visible.
    let last_initial_id = snap.messages[119].id;
    assert!(ui.chat().pinned_to_bottom);
    assert!(
        ui.chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == last_initial_id)
    );

    // Scroll up into the middle of history (~60 messages up).
    let mut t_ns = 3_000_000_u64;
    for _ in 0..6 {
        ui.chat_mut().scroll_by_px(-1500.0);
        let _ = run_frame(&mut ui, &snap, t_ns);
        t_ns += 16_000_000;
    }
    assert!(!ui.chat().pinned_to_bottom);
    // Drain any scroll origin shift produced by lazy upward expansion before rebuild.
    let _ = ui.chat_mut().take_scroll_origin_shift_px();

    let anchor_row_before = &ui.chat().layout().rendered_rows[0];
    let anchor_id_before = anchor_row_before.message_id;
    let anchor_seq = anchor_row_before.seq;
    let anchor_rect_before = anchor_row_before.row_rect;
    assert!(
        anchor_seq < 90,
        "expected scroll position well above bottom, got seq={anchor_seq}"
    );
    assert!(
        !ui.chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == last_initial_id)
    );

    // Incoming message triggers Window rebuild while user reads history (!pinned_to_bottom).
    snap.revision = 2;
    let incoming = make_message(
        chat_id,
        121,
        peer_id,
        "Новое входящее сообщение во время чтения истории",
        120 * 300,
        None,
    );
    let incoming_id = incoming.id;
    snap.messages.push(incoming);
    let _ = run_frame(&mut ui, &snap, t_ns);
    t_ns += 16_000_000;

    assert!(!ui.chat().pinned_to_bottom);
    assert_eq!(
        ui.chat_mut().take_scroll_origin_shift_px(),
        0,
        "rebuild must not emit a spurious top-shift delta"
    );
    let anchor_rect_after = ui
        .chat()
        .layout()
        .rendered_rows
        .iter()
        .find(|row| row.message_id == anchor_id_before)
        .map(|row| row.row_rect)
        .expect("anchor message must remain visible after Window rebuild");
    assert!(
        (anchor_rect_after.y - anchor_rect_before.y).abs() <= 2.0,
        "anchor y shifted unexpectedly: before={} after={}",
        anchor_rect_before.y,
        anchor_rect_after.y
    );
    assert!(
        !ui.chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == incoming_id),
        "reader in history must not be teleported to incoming message at bottom"
    );

    // Deleting the anchored message itself must still keep the viewport in history (neighbor anchor).
    let neighbor_id = snap
        .messages
        .iter()
        .find(|m| m.seq == anchor_seq + 1)
        .map(|m| m.id)
        .expect("neighbor message must exist");
    snap.messages.retain(|m| m.id != anchor_id_before);
    snap.revision = 3;
    let _ = run_frame(&mut ui, &snap, t_ns);
    assert!(!ui.chat().pinned_to_bottom);
    assert!(
        ui.chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == neighbor_id),
        "deleting anchor message must fall back to neighbor rather than jumping to bottom"
    );
    assert!(
        !ui.chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == incoming_id)
    );

    // Separate pinned-to-bottom check: incoming message keeps reader pinned at bottom.
    let mut ui_pinned = MobileUi::new();
    let _ = run_frame(&mut ui_pinned, &snap, 1_000_000);
    ui_pinned.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui_pinned, &snap, 2_000_000);
    assert!(ui_pinned.chat().pinned_to_bottom);

    let newest = make_message(
        chat_id,
        122,
        peer_id,
        "Самое свежее сообщение при pinned_to_bottom",
        121 * 300,
        None,
    );
    let newest_id = newest.id;
    snap.messages.push(newest);
    snap.revision = 4;
    let _ = run_frame(&mut ui_pinned, &snap, 3_000_000);
    assert!(ui_pinned.chat().pinned_to_bottom);
    assert!(
        ui_pinned
            .chat()
            .layout()
            .rendered_rows
            .iter()
            .any(|row| row.message_id == newest_id),
        "pinned-to-bottom reader must stay at the latest message after rebuild"
    );
}

#[test]
fn mobile_chat_survival_tap_emits_user_initiated_preview_and_shows_size_badge() {
    use rudis_media::encode_thumbhash;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    let thumb_rgba = vec![120u8; 16 * 16 * 4];
    let valid_hash = encode_thumbhash(&thumb_rgba, 16, 16).ok();

    let gif_att_id = Uuid::new_v4();
    let zero_att_id = Uuid::new_v4();
    let mut msg = make_message(chat_id, 1, peer_id, "Смотри демку", 0, None);
    msg.attachments = vec![
        AttachmentDto {
            id: gif_att_id,
            chat_id,
            uploader_id: peer_id,
            kind: AttachmentKind::Image,
            original_filename: "cat.gif".to_owned(),
            mime_type: "image/gif".to_owned(),
            size_bytes: 1_468_006, // ~1.4 МБ
            width: Some(320),
            height: Some(240),
            thumbhash: valid_hash,
            sha256: None,
            source_gif_key: Some("klipy:cat".to_owned()),
            created_at: Utc::now(),
        },
        AttachmentDto {
            id: zero_att_id,
            chat_id,
            uploader_id: peer_id,
            kind: AttachmentKind::Image,
            original_filename: "unknown.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 0,
            width: Some(320),
            height: Some(200),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
    ];
    snap.messages.push(msg);

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let out = run_frame(&mut ui, &snap, 2_000_000);

    // Survival mode must NOT auto-request image previews.
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::RequestImagePreview { .. })),
        "Survival mode must not auto-request image previews, got: {:?}",
        out.commands
    );

    let row = ui
        .chat()
        .layout()
        .rendered_rows
        .iter()
        .find(|r| r.attachment_rects.iter().any(|(id, _)| *id == gif_att_id))
        .expect("message row with attachments must be rendered");

    let gif_badge = row
        .attachment_badges
        .iter()
        .find(|(id, _)| *id == gif_att_id)
        .map(|(_, label)| label.as_str());
    assert_eq!(gif_badge, Some("GIF · 1.4 МБ"));

    let zero_badge = row
        .attachment_badges
        .iter()
        .find(|(id, _)| *id == zero_att_id)
        .map(|(_, label)| label.as_str());
    assert_eq!(zero_badge, Some("Загрузить"));

    let gif_rect = row
        .attachment_rects
        .iter()
        .find(|(id, _)| *id == gif_att_id)
        .map(|(_, r)| *r)
        .expect("gif attachment rect");

    // Tapping un-decoded media in Survival emits RequestImagePreview with user_initiated: true.
    tap_rect(&mut ui, gif_rect, 2.0, 10_000_000);
    let out = run_frame(&mut ui, &snap, 40_000_000);
    assert!(
        out.commands.contains(&CoreCommand::RequestImagePreview {
            attachment_id: gif_att_id,
            user_initiated: true,
        }),
        "expected user_initiated RequestImagePreview, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_chat_renders_download_progress_percent() {
    use rudis_core::ui_contract::AttachmentLoadState;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    let img_pct_id = Uuid::new_v4();
    let img_clamped_id = Uuid::new_v4();
    let file_none_id = Uuid::new_v4();

    let mut msg = make_message(chat_id, 1, peer_id, "Загрузки", 0, None);
    msg.attachments = vec![
        AttachmentDto {
            id: img_pct_id,
            chat_id,
            uploader_id: peer_id,
            kind: AttachmentKind::Image,
            original_filename: "shot.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 512_000,
            width: Some(320),
            height: Some(200),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
        AttachmentDto {
            id: img_clamped_id,
            chat_id,
            uploader_id: peer_id,
            kind: AttachmentKind::Image,
            original_filename: "over.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 128_000,
            width: Some(320),
            height: Some(200),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
        AttachmentDto {
            id: file_none_id,
            chat_id,
            uploader_id: peer_id,
            kind: AttachmentKind::File,
            original_filename: "archive.zip".to_owned(),
            mime_type: "application/zip".to_owned(),
            size_bytes: 2_500_000,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
    ];
    snap.messages.push(msg);
    snap.attachment_states.insert(
        img_pct_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(47),
        },
    );
    snap.attachment_states.insert(
        img_clamped_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(150),
        },
    );
    snap.attachment_states.insert(
        file_none_id,
        AttachmentLoadState::Loading { progress_pct: None },
    );

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    let row = ui
        .chat()
        .layout()
        .rendered_rows
        .iter()
        .find(|r| r.attachment_rects.iter().any(|(id, _)| *id == img_pct_id))
        .expect("message row with loading attachments must be rendered");

    let badge_of = |target: Uuid| {
        row.attachment_badges
            .iter()
            .find(|(id, _)| *id == target)
            .map(|(_, s)| s.as_str())
    };
    assert_eq!(badge_of(img_pct_id), Some("47%"));
    assert_eq!(
        badge_of(img_clamped_id),
        Some("100%"),
        "progress_pct > 100 must clamp to 100%"
    );
    assert_eq!(
        badge_of(file_none_id),
        Some("Загрузка…"),
        "progress_pct: None must fall back to Загрузка…"
    );
}

#[test]
fn mobile_chat_normal_failed_loading_ready_do_not_auto_retry() {
    use rudis_core::ui_contract::AttachmentLoadState;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.effective_network_mode = EffectiveNetworkMode::Normal;

    let idle_id = Uuid::new_v4();
    let loading_id = Uuid::new_v4();
    let failed_id = Uuid::new_v4();
    let ready_id = Uuid::new_v4();

    let make_img = |id: Uuid, name: &str| AttachmentDto {
        id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: name.to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 64_000,
        width: Some(320),
        height: Some(200),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: Utc::now(),
    };

    let mut msg = make_message(chat_id, 1, peer_id, "Картинки", 0, None);
    msg.attachments = vec![
        make_img(idle_id, "idle.png"),
        make_img(loading_id, "loading.png"),
        make_img(failed_id, "failed.png"),
        make_img(ready_id, "ready.png"),
    ];
    snap.messages.push(msg);
    snap.attachment_states.insert(
        loading_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(50),
        },
    );
    snap.attachment_states.insert(
        failed_id,
        AttachmentLoadState::Failed("http 503".to_owned()),
    );
    snap.attachment_states
        .insert(ready_id, AttachmentLoadState::Ready { local_path: None });

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));

    for ts in [2_000_000_u64, 3_000_000_u64] {
        let out = run_frame(&mut ui, &snap, ts);
        assert!(
            out.commands.contains(&CoreCommand::RequestImagePreview {
                attachment_id: idle_id,
                user_initiated: false,
            }),
            "Idle image in Normal mode must auto-request preview"
        );
        for forbidden in [loading_id, failed_id, ready_id] {
            assert!(
                !out.commands.iter().any(|c| matches!(
                    c,
                    CoreCommand::RequestImagePreview { attachment_id, .. } if *attachment_id == forbidden
                )),
                "Loading/Failed/Ready image ({forbidden}) must not auto-request preview, got: {:?}",
                out.commands
            );
        }
    }

    let row = ui
        .chat()
        .layout()
        .rendered_rows
        .iter()
        .find(|r| r.attachment_rects.iter().any(|(id, _)| *id == failed_id))
        .expect("message row with failed attachment must be rendered");

    let failed_badge = row
        .attachment_badges
        .iter()
        .find(|(id, _)| *id == failed_id)
        .map(|(_, label)| label.as_str());
    assert_eq!(failed_badge, Some("Ошибка · повторить"));

    let failed_rect = row
        .attachment_rects
        .iter()
        .find(|(id, _)| *id == failed_id)
        .map(|(_, r)| *r)
        .expect("failed attachment rect");

    // Explicit tap on Failed image emits user_initiated: true retry.
    tap_rect(&mut ui, failed_rect, 2.0, 10_000_000);
    let out = run_frame(&mut ui, &snap, 40_000_000);
    assert!(
        out.commands.contains(&CoreCommand::RequestImagePreview {
            attachment_id: failed_id,
            user_initiated: true,
        }),
        "tapping Failed image must emit user_initiated RequestImagePreview, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_chat_thumbhash_uploads_once_across_frames() {
    use rudis_draw::DrawCmd;
    use rudis_media::encode_thumbhash;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    let thumb_rgba = vec![90u8; 16 * 16 * 4];
    let valid_hash = encode_thumbhash(&thumb_rgba, 16, 16).expect("encode thumbhash");
    let att_id = Uuid::new_v4();

    let mut msg = make_message(chat_id, 1, peer_id, "ThumbHash", 0, None);
    msg.attachments = vec![AttachmentDto {
        id: att_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "photo.jpg".to_owned(),
        mime_type: "image/jpeg".to_owned(),
        size_bytes: 256_000,
        width: Some(320),
        height: Some(240),
        thumbhash: Some(valid_hash),
        sha256: None,
        source_gif_key: None,
        created_at: Utc::now(),
    }];
    snap.messages.push(msg);

    let mut ui = MobileUi::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));

    let mut list1 = DrawList::new();
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snap,
        video_frames: &[],
        list: &mut list1,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 2_000_000,
    });
    let uploads1 = list1
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture { .. }))
        .count();
    assert!(
        uploads1 >= 1,
        "first frame must upload decoded thumbhash texture"
    );

    let mut list2 = DrawList::new();
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snap,
        video_frames: &[],
        list: &mut list2,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 3_000_000,
    });
    let uploads2 = list2
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture { .. }))
        .count();
    assert_eq!(
        uploads2, 0,
        "subsequent frames must hit ImageTextureCache without re-uploading thumbhash"
    );
}

#[test]
fn mobile_chat_renders_outbox_and_retry_tap_emits_retry_command() {
    use rudis_core::ui_contract::{OutboxItemView, OutboxStatus};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let sending_id = Uuid::new_v4();
    let failed_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.outbox = vec![
        OutboxItemView {
            client_msg_id: sending_id,
            chat_id,
            body: "Отправляется с мобильного".to_owned(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
            created_at: Utc::now(),
            status: OutboxStatus::Sending,
        },
        OutboxItemView {
            client_msg_id: failed_id,
            chat_id,
            body: "Ошибка отправки с мобильного".to_owned(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
            created_at: Utc::now(),
            status: OutboxStatus::Failed {
                error: "Нет связи".to_owned(),
                retryable: true,
            },
        },
    ];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    let rows = &ui.chat().layout().rendered_rows;
    let sending_row = rows
        .iter()
        .find(|r| r.message_id == sending_id)
        .expect("sending outbox item must be rendered");
    assert!(sending_row.outbox_retry_rect.is_none());

    let failed_row = rows
        .iter()
        .find(|r| r.message_id == failed_id)
        .expect("failed outbox item must be rendered");
    let retry_rect = failed_row
        .outbox_retry_rect
        .expect("failed outbox item must render a retry button");

    tap_rect(&mut ui, retry_rect, 2.0, 3_000_000);
    let out = run_frame(&mut ui, &snap, 4_000_000);
    assert!(
        out.commands.contains(&CoreCommand::RetryOutbox {
            client_msg_id: failed_id,
        }),
        "tapping retry must emit CoreCommand::RetryOutbox, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_chat_pending_uploads_tray_remove_and_send_attachments() {
    use rudis_proto::{AttachmentDto, AttachmentKind};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let att_keep = Uuid::new_v4();
    let att_drop = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.pending_uploads = vec![
        AttachmentDto {
            id: att_keep,
            chat_id,
            uploader_id: me_id,
            kind: AttachmentKind::Image,
            original_filename: "photo.jpg".to_owned(),
            mime_type: "image/jpeg".to_owned(),
            size_bytes: 12_345,
            width: Some(640),
            height: Some(480),
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
        AttachmentDto {
            id: att_drop,
            chat_id,
            uploader_id: me_id,
            kind: AttachmentKind::File,
            original_filename: "notes.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            size_bytes: 512,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        },
    ];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    assert!(ui.chat().layout().pending_uploads_rect.is_some());
    let drop_rect = ui
        .chat()
        .layout()
        .pending_upload_remove_rects
        .iter()
        .find(|(id, _)| *id == att_drop)
        .map(|(_, r)| *r)
        .expect("pending upload remove button must be rendered");

    // Remove the second pending upload before sending.
    tap_rect(&mut ui, drop_rect, 2.0, 3_000_000);
    let _ = run_frame(&mut ui, &snap, 4_000_000);
    assert_eq!(ui.chat().layout().pending_upload_remove_rects.len(), 1);
    assert_eq!(
        ui.chat().layout().pending_upload_remove_rects[0].0,
        att_keep
    );

    // Send with empty text: remaining attachment_id must be sent.
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 5_000_000);
    let out = run_frame(&mut ui, &snap, 6_000_000);
    assert!(
        out.commands.contains(&CoreCommand::SendMessage {
            chat_id,
            body: String::new(),
            reply_to_id: None,
            attachment_ids: vec![att_keep],
        }),
        "SendMessage must include kept pending attachment_ids, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_chat_multitap_send_with_attachment_does_not_duplicate_and_allows_new_upload() {
    use rudis_proto::{AttachmentDto, AttachmentKind};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let att_first = Uuid::new_v4();
    let att_second = Uuid::new_v4();
    let make_att = |id: Uuid, name: &str| AttachmentDto {
        id,
        chat_id,
        uploader_id: me_id,
        kind: AttachmentKind::Image,
        original_filename: name.to_owned(),
        mime_type: "image/jpeg".to_owned(),
        size_bytes: 12_345,
        width: Some(640),
        height: Some(480),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: Utc::now(),
    };

    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.pending_uploads = vec![make_att(att_first, "first.jpg")];

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);
    assert!(ui.chat().layout().pending_uploads_rect.is_some());

    // First tap on Send emits SendMessage with att_first.
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 3_000_000);
    let out1 = run_frame(&mut ui, &snap, 19_000_000);
    let send_count_1 = out1
        .commands
        .iter()
        .filter(|c| matches!(c, CoreCommand::SendMessage { .. }))
        .count();
    assert_eq!(send_count_1, 1);
    assert!(out1.commands.contains(&CoreCommand::SendMessage {
        chat_id,
        body: String::new(),
        reply_to_id: None,
        attachment_ids: vec![att_first],
    }));

    // Snapshot still contains att_first (slow 12-15 KB/s): tray stays hidden and
    // a second tap on Send must NOT emit a duplicate SendMessage.
    assert!(ui.chat().layout().pending_uploads_rect.is_none());
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 25_000_000);
    let out2 = run_frame(&mut ui, &snap, 41_000_000);
    assert!(
        !out2
            .commands
            .iter()
            .any(|c| matches!(c, CoreCommand::SendMessage { .. })),
        "multi-tap Send while att_first is still in snapshot.pending_uploads must not duplicate, got: {:?}",
        out2.commands
    );

    // Uploading a new attachment with a new id works normally.
    snap.pending_uploads = vec![make_att(att_second, "second.jpg")];
    let _ = run_frame(&mut ui, &snap, 60_000_000);
    assert!(ui.chat().layout().pending_uploads_rect.is_some());
    let send_rect = ui.chat().layout().send_rect;
    tap_rect(&mut ui, send_rect, 2.0, 70_000_000);
    let out3 = run_frame(&mut ui, &snap, 90_000_000);
    assert!(
        out3.commands.contains(&CoreCommand::SendMessage {
            chat_id,
            body: String::new(),
            reply_to_id: None,
            attachment_ids: vec![att_second],
        }),
        "new pending upload must send normally, got: {:?}",
        out3.commands
    );
}

#[test]
fn mobile_chat_survival_failed_label_and_loading_tap_cancels_preview() {
    use rudis_core::ui_contract::AttachmentLoadState;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode};

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    let loading_id = Uuid::new_v4();
    let failed_id = Uuid::new_v4();
    let make_img = |id: Uuid, name: &str| AttachmentDto {
        id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: name.to_owned(),
        mime_type: "image/jpeg".to_owned(),
        size_bytes: 120_000,
        width: Some(640),
        height: Some(480),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: Utc::now(),
    };
    let mut msg = make_message(chat_id, 1, peer_id, "Фото в Survival", 0, None);
    msg.attachments = vec![
        make_img(loading_id, "loading.jpg"),
        make_img(failed_id, "failed.jpg"),
    ];
    snap.messages.push(msg);
    snap.attachment_states.insert(
        loading_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(35),
        },
    );
    snap.attachment_states
        .insert(failed_id, AttachmentLoadState::Failed("timeout".to_owned()));

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    let row = ui
        .chat()
        .layout()
        .rendered_rows
        .iter()
        .find(|r| r.attachment_rects.iter().any(|(id, _)| *id == loading_id))
        .expect("message row must be rendered");

    let failed_badge = row
        .attachment_badges
        .iter()
        .find(|(id, _)| *id == failed_id)
        .map(|(_, label)| label.as_str());
    assert_eq!(failed_badge, Some("Ошибка · повторить"));

    let loading_rect = row
        .attachment_rects
        .iter()
        .find(|(id, _)| *id == loading_id)
        .map(|(_, r)| *r)
        .expect("loading attachment rect");

    tap_rect(&mut ui, loading_rect, 2.0, 10_000_000);
    let out = run_frame(&mut ui, &snap, 40_000_000);
    assert!(
        out.commands.contains(&CoreCommand::CancelImagePreview {
            attachment_id: loading_id,
        }),
        "tapping Loading image in Survival must emit CancelImagePreview, got: {:?}",
        out.commands
    );
}

#[test]
fn mobile_chat_attach_button_opens_picker_sheet_with_photo_and_file() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let snap = base_snapshot(chat_id, me_id, peer_id);

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // Tap paperclip -> opens ChatAttachPicker sheet without immediately firing OpenPhotoPicker.
    let attach_rect = ui.chat().layout().attach_rect;
    tap_rect(&mut ui, attach_rect, 2.0, 10_000_000);
    let out_open = run_frame(&mut ui, &snap, 40_000_000);
    assert!(out_open.shell_effects.is_empty());
    let photo_rect = ui
        .chat()
        .layout()
        .attach_sheet_photo_rect
        .expect("attach sheet must show Фото / видео");
    let file_rect = ui
        .chat()
        .layout()
        .attach_sheet_file_rect
        .expect("attach sheet must show Файл");

    // Tap "Фото / видео" -> ShellEffect::OpenPhotoPicker and closes sheet.
    tap_rect(&mut ui, photo_rect, 2.0, 60_000_000);
    let out_photo = run_frame(&mut ui, &snap, 90_000_000);
    assert!(
        out_photo
            .shell_effects
            .contains(&ShellEffect::OpenPhotoPicker)
    );
    assert_eq!(ui.chat().layout().attach_sheet_photo_rect, None);

    // Re-open attach sheet and tap "Файл" -> ShellEffect::OpenFilePicker.
    let attach_rect = ui.chat().layout().attach_rect;
    tap_rect(&mut ui, attach_rect, 2.0, 120_000_000);
    let _ = run_frame(&mut ui, &snap, 150_000_000);
    let file_rect = ui
        .chat()
        .layout()
        .attach_sheet_file_rect
        .unwrap_or(file_rect);
    tap_rect(&mut ui, file_rect, 2.0, 180_000_000);
    let out_file = run_frame(&mut ui, &snap, 210_000_000);
    assert!(
        out_file
            .shell_effects
            .contains(&ShellEffect::OpenFilePicker)
    );
    assert_eq!(ui.chat().layout().attach_sheet_file_rect, None);
}

#[test]
fn mobile_chat_leave_group_waits_for_snapshot_removal_before_popping() {
    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = base_snapshot(chat_id, me_id, peer_id);
    snap.chats_loaded = true;
    snap.chats[0].kind = rudis_proto::ChatKind::Group;

    let mut ui = MobileUi::new();
    let _ = run_frame(&mut ui, &snap, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = run_frame(&mut ui, &snap, 2_000_000);

    // Open members sheet and tap "Выйти из группы".
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 5_000_000);
    let _ = run_frame(&mut ui, &snap, 10_000_000);
    let leave_rect = ui
        .chat()
        .layout()
        .sheet_leave_rect
        .expect("group members sheet must expose leave button");
    tap_rect(&mut ui, leave_rect, 2.0, 20_000_000);
    let out_leave = run_frame(&mut ui, &snap, 50_000_000);

    assert!(
        out_leave
            .commands
            .contains(&CoreCommand::LeaveChat { chat_id }),
        "tapping leave must emit LeaveChat, got: {:?}",
        out_leave.commands
    );
    assert_eq!(
        ui.stack().current_screen(),
        ScreenId::Chat(chat_id),
        "chat screen must remain open until server removes chat from snapshot.chats"
    );
    assert!(!ui.stack().has_interactive_overlay());

    // Once server confirms leave and removes chat from snapshot.chats, sync_chat_lifecycle pops it.
    snap.chats.clear();
    let _ = run_frame(&mut ui, &snap, 80_000_000);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
}
