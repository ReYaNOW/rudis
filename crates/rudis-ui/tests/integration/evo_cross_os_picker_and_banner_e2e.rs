//! Cross-OS (Linux/Windows/macOS, pure-CPU without EGL) E2E integration tests
//! covering `ChatFeed`, `GifEmojiPicker`, `ScreenSharePicker`, and `status_banner`
//! across window sizes (`640x480`, `800x600`, `1280x720`, `2560x1440`) and DPI
//! scales (`1.0`, `1.25`, `1.333`, `1.5`, `2.0`):
//! - GIF picker: opening from composer, switching to Categories, clicking a
//!   category card (including when the popover overlaps the composer GIF button
//!   on small windows `640x480` / `800x600`), verifying the picker stays open
//!   and emits `CoreCommand::SearchGifs`, verifying clicks on the grid while
//!   `gif_loading == true` with mismatched `gif_query` do NOT send stale
//!   Trending GIFs or close the picker, and verifying clicking a result GIF
//!   card emits `CoreCommand::SendGif` and closes the picker.
//! - Chat `status_banner`: rendering `"GIF слишком большой (413)"` when
//!   `local_error == None` without overlapping the composer input, dismissing
//!   via the close button, and reappearing when `status_banner_seq` increments.
//! - `ScreenSharePicker`: cross-OS (`system_audio_excludes_self` both `true`
//!   and `false`) selection of `ScreenAudioMode::None` ("Без звука"), switching
//!   between multiple windows and monitors while preserving `None`, submitting
//!   with `ScreenAudioMode::None`, and regression check that `audio_dropdown_rect`
//!   does not overlap the footer on short viewports (`800x600@1.0`,
//!   `1280x720@1.25`, `1280x720@1.333`).
//! - `DrawList` numeric invariants: zero `NaN`/`Inf` coordinates and zero
//!   negative `w`/`h` in all quads and clip commands across all viewports/scales.

use std::collections::HashMap;

use chrono::{TimeZone, Utc};
use rudis_core::traits::{AudioAppSourceInfo, ScreenAudioMode, ScreenSourceInfo, ScreenSourceKind};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawCmd, DrawList, QuadKind, Rect, TextureIds, palette};
use rudis_proto::{
    CallKind, CallParticipantState, CallStatus, ChatKind, ChatMemberDto, ChatMemberRole,
    GifCategoryDto, GifItemDto, MessageDto, UserDto, UserKind, UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    AudioMenuOption, ElementState, EmojiPickerTarget, GifSubTab, Modifiers, MouseButtonKind,
    PickerTab, UiAction, UiApp, UiInputEvent, Viewport, safe_scale,
};
use uuid::Uuid;

const WINDOW_SIZES: [(u32, u32); 4] = [(640, 480), (800, 600), (1280, 720), (2560, 1440)];
const DPI_SCALES: [f32; 5] = [1.0, 1.25, 1.333, 1.5, 2.0];

fn all_viewports() -> Vec<Viewport> {
    let mut out = Vec::with_capacity(WINDOW_SIZES.len() * DPI_SCALES.len());
    for (w, h) in WINDOW_SIZES {
        for scale in DPI_SCALES {
            out.push(Viewport::new(w, h, scale));
        }
    }
    out
}

fn format_vp(vp: Viewport) -> String {
    format!("{}x{}@{:.3}", vp.width_px, vp.height_px, vp.scale)
}

fn ts_base() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0)
        .single()
        .expect("valid test timestamp")
}

fn make_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn rect_intersection(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    if right > left + 1.0 && bottom > top + 1.0 {
        Some(Rect::new(left, top, right - left, bottom - top))
    } else {
        None
    }
}

fn assert_no_overlap(a: Rect, b: Rect, label: &str) {
    let ox = a.right().min(b.right()) - a.x.max(b.x);
    let oy = a.bottom().min(b.bottom()) - a.y.max(b.y);
    assert!(
        !(ox > 0.5 && oy > 0.5),
        "{label}: rects overlap by {ox:.2}x{oy:.2} dp ({a:?} vs {b:?})"
    );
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

fn assert_draw_list_invariants(label: &str, vp: Viewport, list: &DrawList) {
    let res = format_vp(vp);
    assert!(
        !list.quads().is_empty(),
        "{label} @ {res}: expected non-empty DrawList"
    );
    for (idx, quad) in list.quads().iter().enumerate() {
        assert!(
            quad.rect.iter().all(|v| v.is_finite())
                && quad.uv.iter().all(|v| v.is_finite())
                && quad.color.iter().all(|v| v.is_finite())
                && quad.color2.iter().all(|v| v.is_finite())
                && quad.params.iter().all(|v| v.is_finite()),
            "{label} @ {res}: quad[{idx}] has NaN/Inf: rect={:?} uv={:?} color={:?} params={:?}",
            quad.rect,
            quad.uv,
            quad.color,
            quad.params
        );
        assert!(
            quad.rect[2] >= 0.0 && quad.rect[3] >= 0.0,
            "{label} @ {res}: quad[{idx}] has negative width/height: rect={:?}",
            quad.rect
        );
    }
    for (idx, cmd) in list.cmds().iter().enumerate() {
        if let DrawCmd::Clip(Some(c)) = *cmd {
            assert!(
                c.w >= 0 && c.h >= 0,
                "{label} @ {res}: DrawCmd::Clip[{idx}] has negative dimensions: {c:?}"
            );
        }
    }
}

fn render_checked(label: &str, app: &mut UiApp, ts: &mut TextSystem, vp: Viewport) -> DrawList {
    let mut icons = IconRasterizer::new(vp.scale);
    let mut list = DrawList::new();
    app.render(&mut list, ts, &mut icons, vp);
    assert_draw_list_invariants(label, vp, &list);
    list
}

fn make_base_snapshot(with_active_call: bool) -> (AppStateSnapshot, Uuid) {
    let me_id = Uuid::from_u128(0x01);
    let peer_id = Uuid::from_u128(0x02);
    let chat_id = Uuid::from_u128(0x10);
    let call_id = Uuid::from_u128(0x90);

    let mut members = HashMap::new();
    members.insert(
        chat_id,
        vec![
            ChatMemberDto {
                user_id: me_id,
                username: Some("sergey".to_string()),
                display_name: "Сергей".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: ts_base(),
                last_seen_at: Some(ts_base()),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: peer_id,
                username: Some("alexandra".to_string()),
                display_name: "Александра".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts_base(),
                last_seen_at: Some(ts_base()),
                avatar_hash: None,
            },
        ],
    );

    let active_call = with_active_call.then(|| ActiveCallState {
        call_id,
        chat_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: ts_base(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(12),
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: peer_id,
                display_name: "Александра".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: true,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(20),
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: ts_base(),
            last_seen_at: Some(ts_base()),
            avatar_hash: None,
        }),
        directory_users: vec![UserSummaryDto {
            id: peer_id,
            username: Some("alexandra".to_string()),
            display_name: "Александра".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(ts_base()),
            avatar_hash: None,
        }],
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Команда Rudis".to_string(),
            raw_title: Some("Команда Rudis".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Привет!".to_string()),
            last_message_at: Some(ts_base()),
            active_call_id: with_active_call.then_some(call_id),
        }],
        chat_members: members,
        messages: vec![MessageDto {
            id: Uuid::from_u128(0x1001),
            chat_id,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::from_u128(0x2001),
            reply_to_id: None,
            body: "Привет! Проверяем GIF-пикер, баннер ошибок и шаринг экрана.".to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: ts_base(),
            edited_at: None,
            deleted_at: None,
        }],
        active_call,
        gif_configured: true,
        gif_categories_loaded: true,
        gif_categories: vec![
            GifCategoryDto {
                name: "Коты".to_string(),
                query: "cats".to_string(),
                preview_url: String::new(),
            },
            GifCategoryDto {
                name: "Собаки".to_string(),
                query: "dogs".to_string(),
                preview_url: String::new(),
            },
            GifCategoryDto {
                name: "Праздник".to_string(),
                query: "party".to_string(),
                preview_url: String::new(),
            },
            GifCategoryDto {
                name: "Код".to_string(),
                query: "coding".to_string(),
                preview_url: String::new(),
            },
            GifCategoryDto {
                name: "Кофе".to_string(),
                query: "coffee".to_string(),
                preview_url: String::new(),
            },
            GifCategoryDto {
                name: "Мемы".to_string(),
                query: "memes".to_string(),
                preview_url: String::new(),
            },
        ],
        gif_items: vec![
            GifItemDto {
                id: "trend-1".to_string(),
                title: "Stale Trending 1".to_string(),
                gif_url: "https://media.klipy.example/trending-1.gif".to_string(),
                preview_url: "https://media.klipy.example/trending-1-preview.gif".to_string(),
                width: 320,
                height: 240,
            },
            GifItemDto {
                id: "trend-2".to_string(),
                title: "Stale Trending 2".to_string(),
                gif_url: "https://media.klipy.example/trending-2.gif".to_string(),
                preview_url: "https://media.klipy.example/trending-2-preview.gif".to_string(),
                width: 320,
                height: 240,
            },
        ],
        screen_sources: vec![
            ScreenSourceInfo {
                id: "window:1".to_string(),
                kind: ScreenSourceKind::Window,
                title: "Elden Ring".to_string(),
                app_name: Some("Game".to_string()),
                pid: Some(1001),
                width: 1920,
                height: 1080,
                is_primary: false,
            },
            ScreenSourceInfo {
                id: "window:2".to_string(),
                kind: ScreenSourceKind::Window,
                title: "Firefox — Rudis Docs".to_string(),
                app_name: Some("Browser".to_string()),
                pid: Some(2002),
                width: 1280,
                height: 720,
                is_primary: false,
            },
            ScreenSourceInfo {
                id: "monitor:1".to_string(),
                kind: ScreenSourceKind::Monitor,
                title: "Primary Display".to_string(),
                app_name: None,
                pid: None,
                width: 2560,
                height: 1440,
                is_primary: true,
            },
            ScreenSourceInfo {
                id: "monitor:2".to_string(),
                kind: ScreenSourceKind::Monitor,
                title: "Secondary Display".to_string(),
                app_name: None,
                pid: None,
                width: 1920,
                height: 1080,
                is_primary: false,
            },
        ],
        screen_audio_sources: vec![AudioAppSourceInfo {
            id: "stream:music".to_string(),
            pid: Some(3003),
            stream_id: Some("pa:music".to_string()),
            label: "Music Player".to_string(),
        }],
        ..AppStateSnapshot::default()
    };

    (snap, chat_id)
}

fn has_error_glyph_in_band(list: &DrawList, y_top_px: f32, y_bot_px: f32) -> bool {
    list.quads().iter().any(|q| {
        if q.kind() != QuadKind::Glyph {
            return false;
        }
        let cy = q.rect[1] + q.rect[3] * 0.5;
        let in_band = cy >= y_top_px - 2.0 && cy <= y_bot_px + 2.0;
        let is_error_color = (q.color[0] - palette::ERROR.r).abs() < 0.02
            && (q.color[1] - palette::ERROR.g).abs() < 0.02
            && (q.color[2] - palette::ERROR.b).abs() < 0.02
            && q.color[3] > 0.5;
        in_band && is_error_color
    })
}

#[test]
fn gif_picker_category_overlap_loading_guard_and_send_across_viewports_and_scales() {
    let mut ts = make_text_system();
    let mut saw_composer_gif_btn_overlap = false;

    for vp in all_viewports() {
        let res = format_vp(vp);
        let (mut snap, chat_id) = make_base_snapshot(false);
        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        render_checked("gif-initial", &mut app, &mut ts, vp);

        // 1. Open GIF picker via composer GIF button.
        let gif_btn_rect = app.chat_feed().layout().gif_btn_rect;
        let (gx, gy) = rect_center(gif_btn_rect);
        let _ = click_at(&mut app, gx, gy);
        assert_eq!(
            app.chat_feed().emoji_picker,
            Some(EmojiPickerTarget::Composer),
            "@ {res}: clicking GIF button must open composer picker"
        );
        assert_eq!(
            app.chat_feed().picker.active_tab,
            PickerTab::Gifs,
            "@ {res}: picker must open on Gifs tab"
        );
        render_checked("gif-picker-open", &mut app, &mut ts, vp);

        // 2. Switch to Categories subtab.
        let cat_subtab = app
            .chat_feed()
            .picker
            .layout
            .subtab_categories_rect
            .expect("categories subtab rect");
        let (cx, cy) = rect_center(cat_subtab);
        let _ = click_at(&mut app, cx, cy);
        assert_eq!(
            app.chat_feed().picker.gif_sub_tab,
            GifSubTab::Categories,
            "@ {res}: expected Categories subtab active"
        );
        render_checked("gif-picker-categories", &mut app, &mut ts, vp);

        let scroll_vp = app.chat_feed().picker.layout.scroll_viewport_rect;
        let categories = app.chat_feed().picker.layout.gif_categories.clone();
        assert!(
            !categories.is_empty(),
            "@ {res}: expected rendered category cards"
        );

        // Prefer clicking a category card inside the exact overlap with composer `gif_btn_rect`
        // when the popover covers the composer on compact viewports (`640x480` / `800x600`).
        let mut chosen_click: Option<(f32, f32, String)> = None;
        for cat in &categories {
            if let Some(vis_cat) = rect_intersection(cat.rect, scroll_vp)
                && let Some(overlap) = rect_intersection(vis_cat, gif_btn_rect)
            {
                saw_composer_gif_btn_overlap = true;
                let (ox, oy) = rect_center(overlap);
                chosen_click = Some((ox, oy, cat.query.clone()));
                break;
            }
        }
        let (click_x, click_y, expected_query) = chosen_click.unwrap_or_else(|| {
            let first = &categories[0];
            let vis = rect_intersection(first.rect, scroll_vp).unwrap_or(first.rect);
            let (fx, fy) = rect_center(vis);
            (fx, fy, first.query.clone())
        });

        let cat_actions = click_at(&mut app, click_x, click_y);
        assert_eq!(
            app.chat_feed().emoji_picker,
            Some(EmojiPickerTarget::Composer),
            "@ {res}: clicking category (including over composer GIF btn) must NOT close picker"
        );
        assert!(
            cat_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::SearchGifs { query }) if *query == expected_query
            )),
            "@ {res}: clicking category must emit CoreCommand::SearchGifs({expected_query:?}), got {cat_actions:?}"
        );

        // 3. While `gif_loading == true` and `gif_query` still does not match the search input
        //    (stale Trending GIFs are still in `gif_items`), clicking the grid area must NOT
        //    send a stale Trending GIF and must NOT close the picker.
        snap.gif_loading = true;
        snap.gif_query.clear();
        app.apply_snapshot(snap.clone());
        render_checked("gif-picker-loading-mismatch", &mut app, &mut ts, vp);

        assert!(
            app.chat_feed().picker.layout.gif_cards.is_empty(),
            "@ {res}: stale Trending GIF cards must not be populated during loading query mismatch"
        );
        let grid_vp = app.chat_feed().picker.layout.scroll_viewport_rect;
        let (vx, vy) = rect_center(grid_vp);
        let loading_click_actions = click_at(&mut app, vx, vy);
        assert!(
            !loading_click_actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::SendGif { .. }))),
            "@ {res}: clicking grid during loading mismatch must NOT send stale GIF: {loading_click_actions:?}"
        );
        assert_eq!(
            app.chat_feed().emoji_picker,
            Some(EmojiPickerTarget::Composer),
            "@ {res}: clicking grid during loading mismatch must NOT close picker"
        );

        // 4. Once matching search results arrive, clicking a GIF card sends `SendGif` and closes picker.
        let result_url = format!("https://media.klipy.example/{expected_query}-1.gif");
        snap.gif_loading = false;
        snap.gif_query = expected_query.clone();
        snap.gif_active_query = expected_query.clone();
        snap.gif_items = vec![
            GifItemDto {
                id: format!("{expected_query}-1"),
                title: format!("{expected_query} GIF 1"),
                gif_url: result_url.clone(),
                preview_url: format!("https://media.klipy.example/{expected_query}-1-p.gif"),
                width: 320,
                height: 240,
            },
            GifItemDto {
                id: format!("{expected_query}-2"),
                title: format!("{expected_query} GIF 2"),
                gif_url: format!("https://media.klipy.example/{expected_query}-2.gif"),
                preview_url: format!("https://media.klipy.example/{expected_query}-2-p.gif"),
                width: 320,
                height: 240,
            },
        ];
        app.apply_snapshot(snap.clone());
        render_checked("gif-picker-results", &mut app, &mut ts, vp);

        let cards = app.chat_feed().picker.layout.gif_cards.clone();
        assert!(
            !cards.is_empty(),
            "@ {res}: expected GIF result cards after matching snapshot arrives"
        );
        let result_vp = app.chat_feed().picker.layout.scroll_viewport_rect;
        let card_vis = rect_intersection(cards[0].rect, result_vp).unwrap_or(cards[0].rect);
        let (rx, ry) = rect_center(card_vis);
        let send_actions = click_at(&mut app, rx, ry);
        assert!(
            send_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::SendGif {
                    chat_id: cid,
                    gif_url: Some(url),
                    ..
                }) if *cid == chat_id && *url == result_url
            )),
            "@ {res}: clicking GIF card must emit CoreCommand::SendGif({result_url}), got {send_actions:?}"
        );
        assert!(
            app.chat_feed().emoji_picker.is_none(),
            "@ {res}: sending a GIF must close the picker"
        );
        render_checked("gif-picker-closed", &mut app, &mut ts, vp);
    }

    assert!(
        saw_composer_gif_btn_overlap,
        "expected at least one compact viewport/scale in the matrix where a category card overlaps composer gif_btn_rect"
    );
}

#[test]
fn status_banner_renders_without_input_overlap_dismisses_and_reappears_on_seq_increment() {
    let mut ts = make_text_system();

    for vp in all_viewports() {
        let res = format_vp(vp);
        let s = safe_scale(vp.scale);
        let (mut snap, _chat_id) = make_base_snapshot(false);
        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        render_checked("banner-none", &mut app, &mut ts, vp);
        assert!(
            app.chat_feed().layout().banner_close_rect.is_none(),
            "@ {res}: banner_close_rect must be None when no banner is active"
        );

        // 1. Show status_banner with local_error == None.
        snap.status_banner = Some("GIF слишком большой (413)".to_string());
        snap.status_banner_seq = 1;
        app.apply_snapshot(snap.clone());
        assert!(
            app.chat_feed().local_error.is_none(),
            "@ {res}: local_error must stay None"
        );
        let list_shown = render_checked("banner-shown-seq1", &mut app, &mut ts, vp);

        let layout = app.chat_feed().layout().clone();
        let close_r = layout
            .banner_close_rect
            .expect("banner_close_rect must be present when status_banner is shown");
        assert_no_overlap(
            close_r,
            layout.composer_input_rect,
            &format!("banner close vs composer input @ {res}"),
        );
        assert!(
            close_r.bottom() <= layout.composer_input_rect.y + 0.5,
            "@ {res}: banner close {close_r:?} must sit above composer input {:?}",
            layout.composer_input_rect
        );
        assert!(
            has_error_glyph_in_band(
                &list_shown,
                layout.composer_rect.y * s,
                layout.composer_input_rect.y * s
            ),
            "@ {res}: expected palette::ERROR glyph quads in banner band above composer input"
        );

        // 2. Dismiss via clicking the close button.
        let (bx, by) = rect_center(close_r);
        let _ = click_at(&mut app, bx, by);
        let list_dismissed = render_checked("banner-dismissed", &mut app, &mut ts, vp);
        let dismissed_layout = app.chat_feed().layout().clone();
        assert!(
            dismissed_layout.banner_close_rect.is_none(),
            "@ {res}: clicking banner close must hide status_banner"
        );
        assert!(
            !has_error_glyph_in_band(
                &list_dismissed,
                dismissed_layout.composer_rect.y * s,
                dismissed_layout.composer_input_rect.y * s
            ),
            "@ {res}: dismissed banner must not draw error glyphs above composer input"
        );

        // 3. Reappear when status_banner_seq increments even with identical message text.
        snap.status_banner_seq = 2;
        app.apply_snapshot(snap.clone());
        let list_reappeared = render_checked("banner-reappeared-seq2", &mut app, &mut ts, vp);
        let reappeared_layout = app.chat_feed().layout().clone();
        let reappeared_close = reappeared_layout
            .banner_close_rect
            .expect("banner_close_rect must reappear when status_banner_seq increments");
        assert_no_overlap(
            reappeared_close,
            reappeared_layout.composer_input_rect,
            &format!("reappeared banner close vs composer input @ {res}"),
        );
        assert!(
            has_error_glyph_in_band(
                &list_reappeared,
                reappeared_layout.composer_rect.y * s,
                reappeared_layout.composer_input_rect.y * s
            ),
            "@ {res}: reappeared banner must draw palette::ERROR glyphs above composer input"
        );
    }
}

#[test]
fn screen_share_picker_preserves_none_audio_across_windows_monitors_and_submits_none() {
    let mut ts = make_text_system();

    // Viewports where the screen-share picker modal fits comfortably, including
    // compact laptop scales (`800x600@1.0`, `1280x720@1.25`, `1280x720@1.333`)
    // that verify the dynamic source-list height regression fix.
    let interactive_viewports = [
        Viewport::new(800, 600, 1.0),
        Viewport::new(1280, 720, 1.0),
        Viewport::new(1280, 720, 1.25),
        Viewport::new(1280, 720, 1.333),
        Viewport::new(2560, 1440, 1.333),
        Viewport::new(2560, 1440, 1.5),
        Viewport::new(2560, 1440, 2.0),
    ];

    for excludes_self in [true, false] {
        for vp in interactive_viewports {
            let res = format_vp(vp);
            let (snap, _chat_id) = make_base_snapshot(true);
            let mut app = UiApp::new();
            app.apply_snapshot(snap.clone());
            app.screen_share_picker_mut()
                .set_system_audio_excludes_self(excludes_self);
            app.screen_share_picker_mut().open_start(&snap);
            assert!(app.screen_share_picker().is_open());

            render_checked("ssp-open", &mut app, &mut ts, vp);

            // Regression check: audio_dropdown_rect must stay inside card_rect and never overlap footer.
            let initial_layout = app.screen_share_picker().layout().clone();
            assert!(
                initial_layout.audio_dropdown_rect.bottom()
                    <= initial_layout.card_rect.bottom() + 0.5,
                "@ {res} (excludes_self={excludes_self}): audio dropdown {:?} overflows card {:?}",
                initial_layout.audio_dropdown_rect,
                initial_layout.card_rect
            );
            assert_no_overlap(
                initial_layout.audio_dropdown_rect,
                initial_layout.submit_rect,
                &format!("audio dropdown vs submit @ {res}"),
            );
            assert_no_overlap(
                initial_layout.audio_dropdown_rect,
                initial_layout.cancel_rect,
                &format!("audio dropdown vs cancel @ {res}"),
            );

            // 1. Open audio dropdown and choose "Без звука" (`AudioMenuOption::None`).
            let (dx, dy) = rect_center(initial_layout.audio_dropdown_rect);
            let _ = click_at(&mut app, dx, dy);
            render_checked("ssp-audio-menu-open", &mut app, &mut ts, vp);

            let none_item = app
                .screen_share_picker()
                .layout()
                .audio_menu_items
                .iter()
                .find(|item| item.kind == AudioMenuOption::None && !item.disabled)
                .copied()
                .expect("enabled AudioMenuOption::None item");
            let (nx, ny) = rect_center(none_item.rect);
            let _ = click_at(&mut app, nx, ny);
            assert_eq!(
                app.screen_share_picker().audio_mode(),
                &ScreenAudioMode::None,
                "@ {res}: selecting None must set ScreenAudioMode::None"
            );
            render_checked("ssp-audio-none-selected", &mut app, &mut ts, vp);

            // 2. Switch across multiple windows — audio_mode must remain None.
            for expected_id in ["window:1", "window:2"] {
                let layout = app.screen_share_picker().layout().clone();
                let (_, row_r) = layout
                    .source_rows
                    .iter()
                    .find(|(id, _)| id == expected_id)
                    .cloned()
                    .expect("expected window row");
                let click_r = rect_intersection(row_r, layout.source_list_rect).unwrap_or(row_r);
                let (rx, ry) = rect_center(click_r);
                let _ = click_at(&mut app, rx, ry);
                assert_eq!(
                    app.screen_share_picker().selected_source_id(),
                    Some(expected_id),
                    "@ {res}: expected selected window {expected_id}"
                );
                assert_eq!(
                    app.screen_share_picker().audio_mode(),
                    &ScreenAudioMode::None,
                    "@ {res}: audio_mode must remain None after selecting {expected_id}"
                );
                render_checked("ssp-window-selected", &mut app, &mut ts, vp);
            }

            // 3. Switch to Monitors tab and click across multiple monitors — audio_mode must remain None.
            let tab_monitors = app.screen_share_picker().layout().tab_monitors_rect;
            let (mx, my) = rect_center(tab_monitors);
            let _ = click_at(&mut app, mx, my);
            render_checked("ssp-monitors-tab", &mut app, &mut ts, vp);

            for expected_id in ["monitor:1", "monitor:2"] {
                let layout = app.screen_share_picker().layout().clone();
                let (_, row_r) = layout
                    .source_rows
                    .iter()
                    .find(|(id, _)| id == expected_id)
                    .cloned()
                    .expect("expected monitor row");
                let click_r = rect_intersection(row_r, layout.source_list_rect).unwrap_or(row_r);
                let (rx, ry) = rect_center(click_r);
                let _ = click_at(&mut app, rx, ry);
                assert_eq!(
                    app.screen_share_picker().selected_source_id(),
                    Some(expected_id),
                    "@ {res}: expected selected monitor {expected_id}"
                );
                assert_eq!(
                    app.screen_share_picker().audio_mode(),
                    &ScreenAudioMode::None,
                    "@ {res}: audio_mode must remain None after selecting {expected_id}"
                );
                render_checked("ssp-monitor-selected", &mut app, &mut ts, vp);
            }

            // 4. Switch back to Windows tab and select window:1 — audio_mode still None.
            let tab_windows = app.screen_share_picker().layout().tab_windows_rect;
            let (wx, wy) = rect_center(tab_windows);
            let _ = click_at(&mut app, wx, wy);
            render_checked("ssp-windows-tab-return", &mut app, &mut ts, vp);

            let layout = app.screen_share_picker().layout().clone();
            let (_, win1_r) = layout
                .source_rows
                .iter()
                .find(|(id, _)| id == "window:1")
                .cloned()
                .expect("expected window:1 row");
            let click_r = rect_intersection(win1_r, layout.source_list_rect).unwrap_or(win1_r);
            let (rx, ry) = rect_center(click_r);
            let _ = click_at(&mut app, rx, ry);
            assert_eq!(
                app.screen_share_picker().audio_mode(),
                &ScreenAudioMode::None
            );
            render_checked("ssp-before-submit", &mut app, &mut ts, vp);

            // 5. Submit — must emit StartScreenShare with ScreenAudioMode::None and close modal.
            let submit_r = app.screen_share_picker().layout().submit_rect;
            let (sx, sy) = rect_center(submit_r);
            let submit_actions = click_at(&mut app, sx, sy);
            assert!(
                submit_actions.iter().any(|a| matches!(
                    a,
                    UiAction::Core(CoreCommand::StartScreenShare(cfg))
                        if cfg.source_id == "window:1"
                            && cfg.source_kind == ScreenSourceKind::Window
                            && cfg.audio_mode == ScreenAudioMode::None
                )),
                "@ {res}: submit must emit StartScreenShare with ScreenAudioMode::None, got {submit_actions:?}"
            );
            assert!(
                !app.screen_share_picker().is_open(),
                "@ {res}: picker must close after submit"
            );
            render_checked("ssp-after-submit", &mut app, &mut ts, vp);
        }
    }
}

#[test]
fn draw_list_numeric_invariants_across_all_windows_scales_and_overlay_states() {
    let mut ts = make_text_system();

    for vp in all_viewports() {
        let (mut snap, _chat_id) = make_base_snapshot(true);
        snap.status_banner = Some("GIF слишком большой (413)".to_string());
        snap.status_banner_seq = 1;

        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        render_checked("matrix-chat-banner", &mut app, &mut ts, vp);

        // Open GIF picker in Trending, Categories, and Loading states.
        let _ = app.chat_feed_mut().open_gif_picker(&snap);
        render_checked("matrix-gif-trending", &mut app, &mut ts, vp);

        app.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Categories;
        render_checked("matrix-gif-categories", &mut app, &mut ts, vp);

        snap.gif_loading = true;
        snap.gif_query.clear();
        app.chat_feed_mut().picker.search_input.set_value("cats");
        app.apply_snapshot(snap.clone());
        render_checked("matrix-gif-loading", &mut app, &mut ts, vp);

        app.chat_feed_mut().dismiss_overlays();

        // Open ScreenSharePicker modal (Windows + audio dropdown open + Monitors).
        app.screen_share_picker_mut().open_start(&snap);
        render_checked("matrix-ssp-windows", &mut app, &mut ts, vp);

        let dd = app.screen_share_picker().layout().audio_dropdown_rect;
        let (dx, dy) = rect_center(dd);
        let _ = click_at(&mut app, dx, dy);
        render_checked("matrix-ssp-audio-open", &mut app, &mut ts, vp);
    }
}
