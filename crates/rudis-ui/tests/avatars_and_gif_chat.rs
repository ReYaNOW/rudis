//! Integration tests for sidebar profile avatar shortcut, GIF star hover
//! visibility, GIF metadata strip setting toggle, and favorite GIF key reuse.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, QuadKind, Rect};
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, FavoriteGifDto, MessageDto, UserDto,
    UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{
    ElementState, Modifiers, MouseButtonKind, SettingsTab, UiAction, UiApp, UiInputEvent, Viewport,
    rect_contains,
};
use uuid::Uuid;

fn ts_now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 30, 0).unwrap()
}

fn make_user(id: Uuid, name: &str, avatar_hash: Option<&str>) -> UserDto {
    UserDto {
        id,
        username: Some(name.to_lowercase()),
        display_name: name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: ts_now(),
        last_seen_at: Some(ts_now()),
        avatar_hash: avatar_hash.map(ToString::to_string),
    }
}

fn make_decoded_gif() -> Arc<DecodedRgba> {
    let frame0 = vec![
        255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];
    let frame1 = vec![
        0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
    ];
    Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: false,
        rgba: frame0.clone(),
        frames: vec![
            DecodedFrame {
                rgba: frame0,
                delay_ms: 80,
            },
            DecodedFrame {
                rgba: frame1,
                delay_ms: 80,
            },
        ],
    })
}

fn make_gif_snapshot(att: AttachmentDto, gif_favorites: Vec<FavoriteGifDto>) -> AppStateSnapshot {
    let me_id = Uuid::from_u128(1);
    let peer_id = att.uploader_id;
    let chat_id = att.chat_id;
    let att_id = att.id;

    let mut decoded_images = HashMap::new();
    decoded_images.insert(att_id, make_decoded_gif());

    let msg = MessageDto {
        id: Uuid::from_u128(500),
        chat_id,
        seq: 1,
        sender_id: peer_id,
        client_msg_id: Uuid::from_u128(501),
        reply_to_id: None,
        body: "Смотри гифку".to_string(),
        attachments: vec![att],
        reactions: Vec::new(),
        created_at: ts_now(),
        edited_at: None,
        deleted_at: None,
    };

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Сергей", Some("avatarhash01"))),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: "Олег".to_string(),
            raw_title: None,
            peer_user_id: Some(peer_id),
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
        }],
        messages: vec![msg],
        decoded_images,
        gif_favorites,
        gif_favorites_loaded: true,
        ..AppStateSnapshot::default()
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

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn click_at(app: &mut UiApp, x_dp: f32, y_dp: f32) -> Vec<UiAction> {
    let mut actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    });
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }));
    actions
}

fn has_rounded_quad_matching(list: &DrawList, expected: Rect) -> bool {
    list.quads().iter().any(|q| {
        q.kind() == QuadKind::Rounded
            && (q.rect[0] - expected.x).abs() < 1.0
            && (q.rect[1] - expected.y).abs() < 1.0
            && (q.rect[2] - expected.w).abs() < 1.0
            && (q.rect[3] - expected.h).abs() < 1.0
    })
}

fn has_glyph_inside(list: &DrawList, bounds: Rect) -> bool {
    list.quads().iter().any(|q| {
        q.kind() == QuadKind::Glyph
            && q.rect[0] >= bounds.x - 1.0
            && q.rect[0] + q.rect[2] <= bounds.right() + 1.0
            && q.rect[1] >= bounds.y - 1.0
            && q.rect[1] + q.rect[3] <= bounds.bottom() + 1.0
    })
}

#[test]
fn sidebar_profile_avatar_click_opens_settings_profile_tab() {
    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(10);
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Сергей", Some("avatarhash01"))),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Общий".to_string(),
            raw_title: Some("Общий".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);

    assert!(!app.settings_modal().is_open());

    let layout = app.sidebar().layout().clone();
    assert!(
        layout.profile_rect.w > 32.0 && layout.profile_rect.h > 0.0,
        "sidebar profile_rect must be laid out"
    );
    // Own 32x32 avatar sits at panel.x + 10..42 inside the bottom profile bar.
    let avatar_x = layout.panel_rect.x + 10.0 + 16.0;
    let avatar_y = layout.profile_rect.y + layout.profile_rect.h * 0.5;
    assert!(
        rect_contains(layout.profile_rect, avatar_x, avatar_y),
        "own avatar center must fall inside sidebar profile_rect"
    );
    assert!(
        !rect_contains(layout.settings_rect, avatar_x, avatar_y),
        "avatar click point must not hit the settings gear button"
    );

    let _ = click_at(&mut app, avatar_x, avatar_y);

    assert!(
        app.settings_modal().is_open(),
        "clicking own avatar in sidebar bottom bar must open Settings modal"
    );
    assert_eq!(
        app.settings_modal().active_tab(),
        SettingsTab::Profile,
        "clicking own avatar must open Settings on the Profile tab"
    );
}

#[test]
fn favorite_gif_star_hidden_without_hover_and_visible_on_hover() {
    let peer_id = Uuid::from_u128(2);
    let chat_id = Uuid::from_u128(20);
    let att_id = Uuid::from_u128(201);
    let att = AttachmentDto {
        id: att_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "party.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 12_345,
        width: Some(320),
        height: Some(240),
        thumbhash: None,
        sha256: None,
        source_gif_key: Some("klipy:party-hover".to_string()),
        created_at: ts_now(),
    };
    let fav = FavoriteGifDto {
        gif_key: "klipy:party-hover".to_string(),
        title: "Party".to_string(),
        attachment_id: Some(att_id),
        gif_url: "https://media.klipy.example/party.gif".to_string(),
        preview_url: "https://media.klipy.example/party-prev.gif".to_string(),
        width: 320,
        height: 240,
        content_sha256: None,
        created_at: ts_now(),
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_gif_snapshot(att, vec![fav]));

    // Without hover, the ★ star badge must not be drawn even for a favorited GIF.
    let list_idle = render_once(&mut app);
    let img_rect = app
        .chat_feed()
        .layout()
        .image_hits
        .iter()
        .find(|(id, _)| *id == att_id)
        .map(|(_, r)| *r)
        .expect("GIF attachment image_hit rect");
    let star_rect = app
        .chat_feed()
        .layout()
        .gif_star_hits
        .iter()
        .find(|h| h.attachment_id == att_id)
        .map(|h| h.rect)
        .expect("GIF attachment gif_star_hit rect");
    assert!(
        !has_rounded_quad_matching(&list_idle, star_rect),
        "favorite GIF ★ badge must not be drawn without hover"
    );

    // Hovering over the GIF card makes the ★ badge visible.
    let (img_cx, img_cy) = rect_center(img_rect);
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: img_cx,
        y_dp: img_cy,
    });
    let list_hovered = render_once(&mut app);
    assert!(
        has_rounded_quad_matching(&list_hovered, star_rect),
        "favorite GIF ★ badge must be drawn when cursor hovers over the GIF card"
    );

    // Moving cursor away hides the ★ badge again.
    let _ = app.handle_event(UiInputEvent::MouseMove {
        x_dp: 1.0,
        y_dp: 1.0,
    });
    let list_unhovered = render_once(&mut app);
    assert!(
        !has_rounded_quad_matching(&list_unhovered, star_rect),
        "favorite GIF ★ badge must disappear when hover leaves the GIF card"
    );
}

#[test]
fn gif_metadata_strip_respects_show_gif_metadata_setting() {
    let peer_id = Uuid::from_u128(3);
    let chat_id = Uuid::from_u128(30);
    let att_id = Uuid::from_u128(301);
    let att = AttachmentDto {
        id: att_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "clip.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 24_576,
        width: Some(320),
        height: Some(240),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: ts_now(),
    };

    let mut snap = make_gif_snapshot(att, Vec::new());
    assert!(
        !snap.settings.show_gif_metadata,
        "show_gif_metadata must default to false"
    );

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let list_hidden = render_once(&mut app);
    let img_rect = app
        .chat_feed()
        .layout()
        .image_hits
        .iter()
        .find(|(id, _)| *id == att_id)
        .map(|(_, r)| *r)
        .expect("GIF attachment image_hit rect");
    let strip_rect = Rect::new(img_rect.x, img_rect.bottom() - 24.0, img_rect.w, 24.0);

    assert!(
        !has_rounded_quad_matching(&list_hidden, strip_rect),
        "GIF metadata strip background must be hidden when show_gif_metadata is false"
    );
    assert!(
        !has_glyph_inside(&list_hidden, strip_rect),
        "GIF metadata strip text must be hidden when show_gif_metadata is false"
    );

    snap.settings.show_gif_metadata = true;
    app.apply_snapshot(snap);
    let list_shown = render_once(&mut app);

    assert!(
        has_rounded_quad_matching(&list_shown, strip_rect),
        "GIF metadata strip background must be drawn when show_gif_metadata is true"
    );
    assert!(
        has_glyph_inside(&list_shown, strip_rect),
        "GIF metadata strip text (GIF · ...) must be drawn when show_gif_metadata is true"
    );
}

#[test]
fn settings_show_gif_metadata_toggle_emits_update_client_settings() {
    let me_id = Uuid::from_u128(1);
    let chat_id = Uuid::from_u128(40);
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Сергей", None)),
        selected_chat_id: Some(chat_id),
        ..AppStateSnapshot::default()
    };
    assert!(!snap.settings.show_gif_metadata);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    let _ = render_once(&mut app);

    let sw_rect = app
        .settings_modal()
        .layout()
        .toggle_gif_metadata_rect
        .expect("show_gif_metadata toggle switch rect");
    let (sx, sy) = rect_center(sw_rect);
    let acts = click_at(&mut app, sx, sy);
    assert!(
        acts.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) if s.show_gif_metadata
        )),
        "clicking show_gif_metadata toggle must emit UpdateClientSettings with show_gif_metadata=true, got {acts:?}"
    );

    // Clicking the row area when enabled must invert show_gif_metadata back to false.
    snap.settings.show_gif_metadata = true;
    app.apply_snapshot(snap);
    let _ = render_once(&mut app);
    let row_rect = app
        .settings_modal()
        .layout()
        .toggle_gif_metadata_row_rect
        .expect("show_gif_metadata toggle row rect");
    let acts_off = click_at(&mut app, row_rect.x + 24.0, row_rect.y + 14.0);
    assert!(
        acts_off.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) if !s.show_gif_metadata
        )),
        "clicking show_gif_metadata row must invert show_gif_metadata to false, got {acts_off:?}"
    );
}

#[test]
fn gif_star_click_reuses_existing_klipy_favorite_key_without_att_duplicate() {
    let peer_id = Uuid::from_u128(5);
    let chat_id = Uuid::from_u128(50);

    // Case 1: Match existing klipy:* favorite via AttachmentDto.source_gif_key.
    let att_by_key_id = Uuid::from_u128(501);
    let att_by_key = AttachmentDto {
        id: att_by_key_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "cat-dance.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 8_192,
        width: Some(320),
        height: Some(240),
        thumbhash: None,
        sha256: None,
        source_gif_key: Some("klipy:cat-dance-1".to_string()),
        created_at: ts_now(),
    };
    let fav_by_key = FavoriteGifDto {
        gif_key: "klipy:cat-dance-1".to_string(),
        title: "Cat Dance".to_string(),
        attachment_id: None,
        gif_url: "https://media.klipy.example/cat-dance.gif".to_string(),
        preview_url: "https://media.klipy.example/cat-dance-prev.gif".to_string(),
        width: 320,
        height: 240,
        content_sha256: None,
        created_at: ts_now(),
    };

    let mut app_key = UiApp::new();
    app_key.apply_snapshot(make_gif_snapshot(att_by_key, vec![fav_by_key]));
    let _ = render_once(&mut app_key);
    let star_rect_key = app_key
        .chat_feed()
        .layout()
        .gif_star_hits
        .iter()
        .find(|h| h.attachment_id == att_by_key_id)
        .map(|h| h.rect)
        .expect("star hit for source_gif_key attachment");
    let (kx, ky) = rect_center(star_rect_key);
    let key_actions = click_at(&mut app_key, kx, ky);
    let key_toggles: Vec<String> = key_actions
        .iter()
        .filter_map(|a| match a {
            UiAction::Core(CoreCommand::ToggleFavoriteGif { gif_key, .. }) => Some(gif_key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        key_toggles,
        vec!["klipy:cat-dance-1".to_string()],
        "clicking ★ must reuse existing klipy:* key matched by source_gif_key, not att:*"
    );

    // Case 2: Match existing klipy:* favorite via AttachmentDto.sha256 == content_sha256.
    let att_by_sha_id = Uuid::from_u128(502);
    let att_by_sha = AttachmentDto {
        id: att_by_sha_id,
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "dog-wave.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 9_600,
        width: Some(280),
        height: Some(200),
        thumbhash: None,
        sha256: Some("abcdef0123456789".to_string()),
        source_gif_key: None,
        created_at: ts_now(),
    };
    let fav_by_sha = FavoriteGifDto {
        gif_key: "klipy:dog-wave-2".to_string(),
        title: "Dog Wave".to_string(),
        attachment_id: None,
        gif_url: "https://media.klipy.example/dog-wave.gif".to_string(),
        preview_url: "https://media.klipy.example/dog-wave-prev.gif".to_string(),
        width: 280,
        height: 200,
        content_sha256: Some("ABCDEF0123456789".to_string()),
        created_at: ts_now(),
    };

    let mut app_sha = UiApp::new();
    app_sha.apply_snapshot(make_gif_snapshot(att_by_sha, vec![fav_by_sha]));
    let _ = render_once(&mut app_sha);
    let star_rect_sha = app_sha
        .chat_feed()
        .layout()
        .gif_star_hits
        .iter()
        .find(|h| h.attachment_id == att_by_sha_id)
        .map(|h| h.rect)
        .expect("star hit for sha256 attachment");
    let (sx, sy) = rect_center(star_rect_sha);
    let sha_actions = click_at(&mut app_sha, sx, sy);
    let sha_toggles: Vec<String> = sha_actions
        .iter()
        .filter_map(|a| match a {
            UiAction::Core(CoreCommand::ToggleFavoriteGif { gif_key, .. }) => Some(gif_key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sha_toggles,
        vec!["klipy:dog-wave-2".to_string()],
        "clicking ★ must reuse existing klipy:* key matched by sha256 == content_sha256, not att:*"
    );
}

#[test]
fn profile_local_avatar_error_displays_and_clears_on_actions_and_snapshot() {
    let me_id = Uuid::from_u128(10);
    let make_snap = |avatar_hash: Option<&str>, avatar_uploading: bool| AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Сергей", avatar_hash)),
        avatar_uploading,
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    let base_snap = make_snap(Some("avatarhash01"), false);
    app.apply_snapshot(base_snap.clone());
    app.settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &base_snap);
    let _ = render_once(&mut app);
    let name_y_without_err = app
        .settings_modal()
        .layout()
        .profile_name_rect
        .expect("profile name rect")
        .y;

    app.set_profile_avatar_error(Some("Неподдерживаемый формат файла аватара".to_string()));
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        Some("Неподдерживаемый формат файла аватара")
    );
    let _ = render_once(&mut app);
    let name_y_with_err = app
        .settings_modal()
        .layout()
        .profile_name_rect
        .expect("profile name rect with error")
        .y;
    assert!(
        name_y_with_err > name_y_without_err,
        "local avatar error must expand the profile card layout"
    );

    // Unrelated snapshot update must keep local_avatar_error visible.
    app.apply_snapshot(make_snap(Some("avatarhash01"), false));
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        Some("Неподдерживаемый формат файла аватара")
    );

    // Switching tab clears local_avatar_error.
    let snap_now = app.snapshot().clone();
    let _ = app
        .settings_modal_mut()
        .select_tab(SettingsTab::AudioVideo, &snap_now);
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        None
    );

    // Closing modal clears local_avatar_error.
    let _ = app
        .settings_modal_mut()
        .select_tab(SettingsTab::Profile, &snap_now);
    app.set_profile_avatar_error(Some("Ошибка чтения".to_string()));
    let _ = app.settings_modal_mut().close(&snap_now);
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        None
    );

    // Clicking Upload clears local_avatar_error and emits PickAvatarImage.
    app.settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap_now);
    app.set_profile_avatar_error(Some("Ошибка формата".to_string()));
    let _ = render_once(&mut app);
    let upload_rect = app
        .settings_modal()
        .layout()
        .profile_avatar_upload_rect
        .expect("profile avatar upload button rect");
    let (ux, uy) = rect_center(upload_rect);
    let actions = click_at(&mut app, ux, uy);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::PickAvatarImage)),
        "clicking upload button must emit PickAvatarImage"
    );
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        None
    );

    // Snapshot with avatar_uploading == true clears local_avatar_error.
    app.set_profile_avatar_error(Some("Старая ошибка".to_string()));
    app.apply_snapshot(make_snap(Some("avatarhash01"), true));
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        None
    );

    // Snapshot with updated avatar_hash clears local_avatar_error.
    app.set_profile_avatar_error(Some("Старая ошибка".to_string()));
    app.apply_snapshot(make_snap(Some("avatarhash02"), false));
    assert_eq!(
        app.settings_modal().effective_avatar_error(app.snapshot()),
        None
    );
}

#[test]
fn avatar_request_retries_after_ws_reconnect() {
    let me_id = Uuid::from_u128(20);
    let make_snap = |ws_state: WsConnectionState| AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state,
        me: Some(make_user(me_id, "Сергей", Some("avatarhash99"))),
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    app.apply_snapshot(make_snap(WsConnectionState::Reconnecting));
    let _ = render_once(&mut app);
    let first_cmds = app.drain_pending_commands();
    assert!(
        first_cmds.iter().any(|c| matches!(
            c,
            CoreCommand::RequestUserAvatar { user_id, avatar_hash }
                if *user_id == me_id && avatar_hash == "avatarhash99"
        )),
        "initial render must emit RequestUserAvatar"
    );

    // Without reconnect or cooldown expiry, repeated render does not spam requests.
    let _ = render_once(&mut app);
    let second_cmds = app.drain_pending_commands();
    assert!(
        second_cmds
            .iter()
            .all(|c| !matches!(c, CoreCommand::RequestUserAvatar { .. })),
        "repeated render within cooldown must not re-emit RequestUserAvatar"
    );

    // Transitioning ws_state to Connected clears failed requests and allows immediate retry.
    app.apply_snapshot(make_snap(WsConnectionState::Connected));
    let _ = render_once(&mut app);
    let retry_cmds = app.drain_pending_commands();
    assert!(
        retry_cmds.iter().any(|c| matches!(
            c,
            CoreCommand::RequestUserAvatar { user_id, avatar_hash }
                if *user_id == me_id && avatar_hash == "avatarhash99"
        )),
        "ws reconnect to Connected must re-emit RequestUserAvatar for missing texture"
    );
}
