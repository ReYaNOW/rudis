//! Automated interaction, geometry, and visual QHD PNG tests for Stage 2 Track 4 (Chat UX):
//! - Global `F1` -> Settings modal and `Esc` focus return to composer across all overlays
//! - Non-empty media reply previews (`GIF`, `Изображение`, `Файл`) and animated reply-jump highlight
//! - Autoscroll on submit, `autoscroll_on_typing` setting, floating «Вниз» button, and bottom reaction visibility
//! - Search jump (`JumpAroundSeq` / `around_seq`) and `ClearAroundSeq` on any next left press
//! - Alignment geometry invariants for single-line grouped hover actions and expanded/collapsed call buttons
//! - 7 visual QHD (`2560x1440` @ `1.333`) scenes (written to `RUDIS_DUMP_STAGE2_S4_DIR` when set)

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use rudis_core::traits::{MediaDevice, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawList, Rect, TextureIds, palette};
use rudis_headless::{HeadlessRenderer, write_png};
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    AttachmentDto, AttachmentKind, CallKind, CallParticipantState, CallStatus, ChatKind,
    ChatMemberDto, ChatMemberRole, MessageDto, ReactionDto, UserDto, UserKind,
};
use rudis_text::{
    BitmapEmojiRaster, IconRasterizer, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
};
use rudis_ui::{
    ElementState, HoverActionKind, KeyCode, Modifiers, MouseButtonKind, SettingsTab, UiAction,
    UiApp, UiInputEvent, Viewport, is_message_grouped,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;
const DUMP_DIR_ENV: &str = "RUDIS_DUMP_STAGE2_S4_DIR";

struct TestIds {
    me_id: Uuid,
    admin_id: Uuid,
    alice_id: Uuid,
    bob_id: Uuid,
    group_id: Uuid,
    call_id: Uuid,
    att_gif_id: Uuid,
    att_img_id: Uuid,
    att_file_named_id: Uuid,
    att_file_unnamed_id: Uuid,
}

impl TestIds {
    fn fixed() -> Self {
        Self {
            me_id: Uuid::from_u128(0x2001),
            admin_id: Uuid::from_u128(0x2002),
            alice_id: Uuid::from_u128(0x2003),
            bob_id: Uuid::from_u128(0x2004),
            group_id: Uuid::from_u128(0x3001),
            call_id: Uuid::from_u128(0x4001),
            att_gif_id: Uuid::from_u128(0x5001),
            att_img_id: Uuid::from_u128(0x5002),
            att_file_named_id: Uuid::from_u128(0x5003),
            att_file_unnamed_id: Uuid::from_u128(0x5004),
        }
    }
}

fn ts(hour: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 4, 20, hour, min, 0)
        .single()
        .expect("valid test timestamp")
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn press_left_at(app: &mut UiApp, x: f32, y: f32) -> Vec<UiAction> {
    app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    })
}

fn click_at(app: &mut UiApp, x: f32, y: f32) -> Vec<UiAction> {
    let mut actions = press_left_at(app, x, y);
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp: x,
        y_dp: y,
        modifiers: Modifiers::default(),
    }));
    actions
}

fn press_key(app: &mut UiApp, key: KeyCode) -> Vec<UiAction> {
    app.handle_event(UiInputEvent::KeyDown {
        key,
        modifiers: Modifiers::default(),
        physical_key: None,
    })
}

fn release_key(app: &mut UiApp, key: KeyCode) -> Vec<UiAction> {
    app.handle_event(UiInputEvent::KeyUp {
        key,
        modifiers: Modifiers::default(),
        physical_key: None,
    })
}

fn layout_with_text(app: &mut UiApp, text: &mut TextSystem) {
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        text,
        &mut icons,
        Viewport::new(WIDTH, HEIGHT, SCALE),
    );
}

fn layout_once(app: &mut UiApp) {
    let mut text = TextSystem::without_fallback();
    layout_with_text(app, &mut text);
}

fn layout_settled(app: &mut UiApp) {
    layout_once(app);
    for _ in 0..4 {
        if !app.has_smooth_animations() {
            break;
        }
        app.tick_animations(0.016);
        layout_once(app);
    }
}

fn measure_text_12dp(ts: &mut TextSystem, text: &str) -> f32 {
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, TextStyle::sans(12.0, palette::TEXT_MUTED).ellipsis());
    para.layout(ts, 1200.0, SCALE);
    para.max_line_width_px() / SCALE
}

fn synthetic_rgba_pattern(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3]) -> Vec<u8> {
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let wm = (w.saturating_sub(1)).max(1) as f32;
    let hm = (h.saturating_sub(1)).max(1) as f32;
    for y in 0..h {
        let ty = y as f32 / hm;
        for x in 0..w {
            let tx = x as f32 / wm;
            let t = (tx * 0.55 + ty * 0.45).clamp(0.0, 1.0);
            let stripe = if ((x / 14) + (y / 14)) % 2 == 0 {
                1.0
            } else {
                0.86
            };
            let idx = ((y * w + x) * 4) as usize;
            for ch in 0..3 {
                let v = (c0[ch] as f32 * (1.0 - t) + c1[ch] as f32 * t) * stripe;
                rgba[idx + ch] = v.round().clamp(0.0, 255.0) as u8;
            }
            rgba[idx + 3] = 255;
        }
    }
    rgba
}

fn synthetic_decoded_image(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3]) -> Arc<DecodedRgba> {
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba: synthetic_rgba_pattern(w, h, c0, c1),
        frames: Vec::new(),
    })
}

fn synthetic_decoded_gif(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3]) -> Arc<DecodedRgba> {
    let f0 = synthetic_rgba_pattern(w, h, c0, c1);
    let f1 = synthetic_rgba_pattern(w, h, c1, c0);
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba: f0.clone(),
        frames: vec![
            DecodedFrame {
                rgba: f0,
                delay_ms: 120,
            },
            DecodedFrame {
                rgba: f1,
                delay_ms: 120,
            },
        ],
    })
}

fn make_member(
    user_id: Uuid,
    username: &str,
    display_name: &str,
    role: ChatMemberRole,
    online: bool,
) -> ChatMemberDto {
    ChatMemberDto {
        user_id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        role,
        online,
        joined_at: ts(9, 0),
        last_seen_at: Some(ts(18, 40)),
        avatar_hash: None,
    }
}

fn make_attachment(
    id: Uuid,
    chat_id: Uuid,
    uploader_id: Uuid,
    kind: AttachmentKind,
    filename: &str,
    mime_type: &str,
    dims: Option<(u32, u32)>,
) -> AttachmentDto {
    AttachmentDto {
        id,
        chat_id,
        uploader_id,
        kind,
        original_filename: filename.to_string(),
        mime_type: mime_type.to_string(),
        size_bytes: 245_000,
        width: dims.map(|(w, _)| w),
        height: dims.map(|(_, h)| h),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: ts(14, 0),
    }
}

fn make_msg(
    chat_id: Uuid,
    seq: i64,
    sender_id: Uuid,
    body: &str,
    created_at: DateTime<Utc>,
) -> MessageDto {
    MessageDto {
        id: Uuid::from_u128(0x6000 + seq as u128),
        chat_id,
        seq,
        sender_id,
        client_msg_id: Uuid::from_u128(0x7000 + seq as u128),
        reply_to_id: None,
        body: body.to_string(),
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at,
        edited_at: None,
        deleted_at: None,
    }
}

fn base_snapshot(ids: &TestIds, messages: Vec<MessageDto>) -> AppStateSnapshot {
    let last_seq = messages.last().map_or(0, |m| m.seq);
    let last_at = messages.last().map(|m| m.created_at);
    let mut chat_members = HashMap::new();
    chat_members.insert(
        ids.group_id,
        vec![
            make_member(ids.me_id, "sergey", "Сергей", ChatMemberRole::Owner, true),
            make_member(ids.admin_id, "admin", "Admin", ChatMemberRole::Member, true),
            make_member(ids.alice_id, "alice", "Алиса", ChatMemberRole::Member, true),
            make_member(ids.bob_id, "bob", "Боб", ChatMemberRole::Member, false),
        ],
    );
    let chats = vec![ChatSummaryView {
        id: ids.group_id,
        kind: ChatKind::Group,
        title: "Команда Rudis".to_string(),
        raw_title: Some("Команда Rudis".to_string()),
        peer_user_id: None,
        peer_online: false,
        member_count: 4,
        my_role: Some(ChatMemberRole::Owner),
        last_msg_seq: last_seq,
        last_read_seq: last_seq,
        unread_count: 0,
        muted_until: None,
        last_message_preview: Some("Проверяем Stage 2 Chat UX".to_string()),
        last_message_at: last_at,
        active_call_id: None,
    }];

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: ids.me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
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
        online_user_ids: HashSet::from([ids.me_id, ids.admin_id, ids.alice_id]),
        ..AppStateSnapshot::default()
    }
}

fn long_chat_messages(ids: &TestIds, count: usize) -> Vec<MessageDto> {
    let senders = [ids.admin_id, ids.alice_id, ids.me_id, ids.bob_id];
    let base = Utc
        .with_ymd_and_hms(2026, 4, 20, 10, 0, 0)
        .single()
        .expect("valid base timestamp");
    (1..=count)
        .map(|i| {
            let sender = senders[i % senders.len()];
            let created_at = base + chrono::Duration::minutes((i as i64) * 10);
            make_msg(
                ids.group_id,
                i as i64,
                sender,
                &format!("Сообщение #{i}: обсуждаем выравнивание, автоскролл и навигацию в ленте."),
                created_at,
            )
        })
        .collect()
}

fn make_participant(
    user_id: Uuid,
    display_name: &str,
    muted: bool,
    speaking: bool,
) -> CallParticipantView {
    CallParticipantView {
        user_id,
        display_name: display_name.to_string(),
        state: CallParticipantState::Joined,
        muted,
        deafened: false,
        camera_on: false,
        speaking,
        local_volume: 1.0,
        screen_sharing: false,
        screen_width: 0,
        screen_height: 0,
        screen_fps: 0,
        screen_audio_active: false,
        screen_local_volume: 1.0,
        rtt_ms: None,
        vad_threshold_db: None,
        mic_gain: None,
    }
}

fn active_call_snapshot(ids: &TestIds, no_camera: bool) -> AppStateSnapshot {
    let messages = vec![
        make_msg(
            ids.group_id,
            1,
            ids.alice_id,
            "Подключилась к голосовому каналу, слышно отлично.",
            ts(18, 10),
        ),
        make_msg(
            ids.group_id,
            2,
            ids.me_id,
            "Отлично, сейчас проверим кнопки управления звонком.",
            ts(18, 12),
        ),
    ];
    let mut snap = base_snapshot(ids, messages);
    snap.audio_inputs = vec![MediaDevice {
        id: "mic-1".to_string(),
        name: "USB Condenser Microphone".to_string(),
        is_default: true,
    }];
    snap.audio_outputs = vec![MediaDevice {
        id: "spk-1".to_string(),
        name: "Studio Headphones".to_string(),
        is_default: true,
    }];
    snap.cameras = if no_camera {
        Vec::new()
    } else {
        vec![MediaDevice {
            id: "cam-1".to_string(),
            name: "HD Webcam".to_string(),
            is_default: true,
        }]
    };
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(16),
        jitter_ms: Some(2),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        screen_codec: None,
        screen_hw_encoder: None,
        screen_bitrate_kbps: None,
    };
    snap.active_call = Some(ActiveCallState {
        call_id: ids.call_id,
        chat_id: ids.group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: ts(18, 10),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            make_participant(ids.alice_id, "Алиса", false, true),
            make_participant(ids.me_id, "Сергей", false, false),
            make_participant(ids.bob_id, "Боб", true, false),
        ],
    });
    snap
}

fn verify_rgba_smoke(rgba: &[u8], label: &str) {
    assert_eq!(
        rgba.len(),
        (WIDTH * HEIGHT * 4) as usize,
        "{label}: unexpected RGBA byte length"
    );
    let first = [rgba[0], rgba[1], rgba[2], rgba[3]];
    let has_variation = rgba.as_chunks::<4>().0.iter().any(|&px| px != first);
    assert!(
        has_variation,
        "{label}: rendered frame must not be a uniform solid color"
    );
}

fn verify_png_file(path: &Path) {
    let meta = std::fs::metadata(path).expect("PNG file metadata");
    assert!(
        meta.len() > 10_000,
        "{} unexpectedly small: {} bytes",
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

/// Offscreen EGL capture harness preserving one GL context across multi-frame
/// interactions so textures uploaded on frame 1 stay valid on the capture frame.
struct SceneCapture {
    renderer: HeadlessRenderer,
    ts: TextSystem,
    icons: IconRasterizer,
}

impl SceneCapture {
    fn new() -> Self {
        let renderer = HeadlessRenderer::new(WIDTH, HEIGHT).expect("init headless EGL renderer");
        let ts = TextSystem::new(
            Box::new(SystemFallbackFonts::headless()),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        );
        let icons = IconRasterizer::new(SCALE);
        Self {
            renderer,
            ts,
            icons,
        }
    }

    fn step(&mut self, app: &mut UiApp) -> Vec<u8> {
        let mut list = DrawList::new();
        app.render(
            &mut list,
            &mut self.ts,
            &mut self.icons,
            Viewport::new(WIDTH, HEIGHT, SCALE),
        );
        self.renderer
            .render(&list)
            .expect("render offscreen EGL frame")
    }

    fn step_settled(&mut self, app: &mut UiApp) {
        let _ = self.step(app);
        for _ in 0..4 {
            if !app.has_smooth_animations() {
                break;
            }
            app.tick_animations(0.016);
            let _ = self.step(app);
        }
    }

    fn capture(&mut self, app: &mut UiApp, dump_dir: Option<&Path>, filename: &str) -> Vec<u8> {
        let rgba = self.step(app);
        verify_rgba_smoke(&rgba, filename);
        if let Some(dir) = dump_dir {
            let path = dir.join(filename);
            write_png(&path, WIDTH, HEIGHT, &rgba).expect("write scene PNG");
            verify_png_file(&path);
        }
        rgba
    }
}

fn assert_call_expanded_controls_centered(app: &UiApp) {
    let layout = app.call_panel().call_layout();
    let controls_top = layout.grid_rect.bottom();
    let border_top = layout.panel_rect.bottom() - 1.0;
    let buttons = [
        ("mute", layout.mute_btn_rect),
        ("deafen", layout.deafen_btn_rect),
        ("camera", layout.camera_btn_rect),
        ("settings", layout.settings_btn_rect),
        ("leave", layout.leave_btn_rect),
    ];
    for (name, rect_opt) in buttons {
        let r = rect_opt.unwrap_or_else(|| panic!("expanded call missing {name} button rect"));
        let top_gap = r.y - controls_top;
        let bottom_gap = border_top - r.bottom();
        assert!(
            top_gap > 0.0 && bottom_gap > 0.0 && (top_gap - bottom_gap).abs() <= 1.0,
            "{name} button not vertically centered: top_gap={top_gap}, bottom_gap={bottom_gap}"
        );
    }
}

fn assert_call_collapsed_expand_centered(app: &UiApp) {
    let layout = app.call_panel().call_layout();
    let panel = layout.panel_rect;
    let btn = layout.collapse_btn_rect;
    let top_gap = btn.y - panel.y;
    let bottom_gap = (panel.bottom() - 1.0) - btn.bottom();
    assert!(
        top_gap > 0.0 && bottom_gap > 0.0 && (top_gap - bottom_gap).abs() <= 1.0,
        "collapsed Развернуть button not vertically centered: top_gap={top_gap}, bottom_gap={bottom_gap}"
    );
}

#[test]
fn f1_opens_settings_and_esc_focuses_composer() {
    let ids = TestIds::fixed();
    let snap = base_snapshot(
        &ids,
        vec![make_msg(ids.group_id, 1, ids.alice_id, "Привет", ts(12, 0))],
    );
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    app.chat_feed_mut().composer.set_focused(false);
    assert!(!app.settings_modal().is_open());

    let _ = press_key(&mut app, KeyCode::F1);
    assert!(
        app.settings_modal().is_open(),
        "F1 in authenticated state must open settings_modal"
    );
    assert_eq!(app.settings_modal().active_tab(), SettingsTab::Profile);

    let _ = press_key(&mut app, KeyCode::Escape);
    assert!(
        !app.settings_modal().is_open(),
        "Esc must close settings_modal"
    );
    assert!(
        app.chat_feed().composer.is_focused(),
        "Esc closing settings_modal must restore focus to composer"
    );

    let _ = app.handle_event(UiInputEvent::Text("hi".to_string()));
    assert_eq!(
        app.chat_feed().composer.value(),
        "hi",
        "Text input after Esc from settings must enter composer"
    );
}

fn assert_esc_restores_composer(app: &mut UiApp, typed: &str, expected_value: &str) {
    app.chat_feed_mut().composer.set_focused(false);
    let _ = press_key(app, KeyCode::Escape);
    assert!(app.chat_feed().composer.is_focused());
    let _ = app.handle_event(UiInputEvent::Text(typed.to_string()));
    assert_eq!(app.chat_feed().composer.value(), expected_value);
}

#[test]
fn esc_returns_focus_to_composer_from_all_overlays() {
    let ids = TestIds::fixed();
    let snap = base_snapshot(
        &ids,
        vec![make_msg(
            ids.group_id,
            1,
            ids.alice_id,
            "Тест Esc",
            ts(12, 0),
        )],
    );
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_once(&mut app);

    // 1. Emoji picker -> Esc -> composer focused.
    let (ex, ey) = rect_center(app.chat_feed().layout().emoji_btn_rect);
    let _ = click_at(&mut app, ex, ey);
    assert!(app.chat_feed().emoji_picker.is_some());
    assert_esc_restores_composer(&mut app, "e", "e");
    assert!(app.chat_feed().emoji_picker.is_none());

    // 1b. GIF picker -> Esc -> composer focused.
    let (gx, gy) = rect_center(app.chat_feed().layout().gif_btn_rect);
    let _ = click_at(&mut app, gx, gy);
    assert!(app.chat_feed().emoji_picker.is_some());
    assert_esc_restores_composer(&mut app, "g", "eg");
    assert!(app.chat_feed().emoji_picker.is_none());

    // 2. Search modal -> Esc -> composer focused.
    let search_btn = app
        .chat_feed()
        .layout()
        .header_search_rect
        .expect("header search button rect");
    let (sx, sy) = rect_center(search_btn);
    let _ = click_at(&mut app, sx, sy);
    assert!(app.members_search().has_open_modal());
    assert_esc_restores_composer(&mut app, "s", "egs");
    assert!(!app.members_search().has_open_modal());

    // 3. Attach menu -> Esc -> composer focused.
    let (ax, ay) = rect_center(app.chat_feed().layout().attach_btn_rect);
    let _ = click_at(&mut app, ax, ay);
    assert!(app.chat_feed().attach_menu_open);
    assert_esc_restores_composer(&mut app, "a", "egsa");
    assert!(!app.chat_feed().attach_menu_open);

    // 4. Settings modal -> Esc -> composer focused.
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    assert!(app.settings_modal().is_open());
    assert_esc_restores_composer(&mut app, "m", "egsam");
    assert!(!app.settings_modal().is_open());
}

#[test]
fn reply_preview_non_empty_for_media_and_reply_click_animates_highlight() {
    let ids = TestIds::fixed();

    // Part A: Replies to textless GIF, image, named file, and unnamed file render non-empty
    // previews (`GIF`, `Изображение`, `Файл: spec.pdf`, `Файл`) with icons, not bare `Admin:`.
    let mut msg_gif = make_msg(ids.group_id, 1, ids.admin_id, "", ts(14, 0));
    msg_gif.attachments.push(make_attachment(
        ids.att_gif_id,
        ids.group_id,
        ids.admin_id,
        AttachmentKind::Image,
        "party.gif",
        "image/gif",
        Some((300, 150)),
    ));
    let mut msg_img = make_msg(ids.group_id, 2, ids.admin_id, "", ts(14, 1));
    msg_img.attachments.push(make_attachment(
        ids.att_img_id,
        ids.group_id,
        ids.admin_id,
        AttachmentKind::Image,
        "photo.png",
        "image/png",
        Some((300, 150)),
    ));
    let mut msg_file_named = make_msg(ids.group_id, 3, ids.admin_id, "", ts(14, 2));
    msg_file_named.attachments.push(make_attachment(
        ids.att_file_named_id,
        ids.group_id,
        ids.admin_id,
        AttachmentKind::File,
        "spec.pdf",
        "application/pdf",
        None,
    ));
    let mut msg_file_unnamed = make_msg(ids.group_id, 4, ids.admin_id, "", ts(14, 3));
    msg_file_unnamed.attachments.push(make_attachment(
        ids.att_file_unnamed_id,
        ids.group_id,
        ids.admin_id,
        AttachmentKind::File,
        "",
        "application/octet-stream",
        None,
    ));

    let mut reply_gif = make_msg(ids.group_id, 5, ids.alice_id, "Ответ на гифку", ts(14, 4));
    reply_gif.reply_to_id = Some(msg_gif.id);
    let mut reply_img = make_msg(
        ids.group_id,
        6,
        ids.alice_id,
        "Ответ на картинку",
        ts(14, 5),
    );
    reply_img.reply_to_id = Some(msg_img.id);
    let mut reply_file_named = make_msg(
        ids.group_id,
        7,
        ids.me_id,
        "Ответ на файл с именем",
        ts(14, 6),
    );
    reply_file_named.reply_to_id = Some(msg_file_named.id);
    let mut reply_file_unnamed = make_msg(
        ids.group_id,
        8,
        ids.me_id,
        "Ответ на файл без имени",
        ts(14, 7),
    );
    reply_file_unnamed.reply_to_id = Some(msg_file_unnamed.id);

    let snap_replies = base_snapshot(
        &ids,
        vec![
            msg_gif.clone(),
            msg_img.clone(),
            msg_file_named.clone(),
            msg_file_unnamed.clone(),
            reply_gif,
            reply_img,
            reply_file_named,
            reply_file_unnamed,
        ],
    );
    let mut app_replies = UiApp::new();
    app_replies.apply_snapshot(snap_replies);

    let mut text = TextSystem::without_fallback();
    layout_with_text(&mut app_replies, &mut text);
    layout_with_text(&mut app_replies, &mut text);

    let bare_empty_w = 8.0 + measure_text_12dp(&mut text, "Admin: ");
    let icon_prefix_dp = 8.0 + 13.0 + 5.0; // bar + icon_sz + gap
    let expected_cases = [
        (msg_gif.id, "Admin: GIF"),
        (msg_img.id, "Admin: Изображение"),
        (msg_file_named.id, "Admin: Файл: spec.pdf"),
        (msg_file_unnamed.id, "Admin: Файл"),
    ];
    for (target_id, expected_label) in expected_cases {
        let hit = app_replies
            .chat_feed()
            .layout()
            .reply_hits
            .iter()
            .find(|h| h.target_message_id == target_id)
            .unwrap_or_else(|| panic!("missing ReplyHeaderHit for {expected_label}"));
        let expected_w = icon_prefix_dp + measure_text_12dp(&mut text, expected_label);
        assert!(
            hit.rect.w > bare_empty_w + 20.0,
            "{expected_label}: reply header width ({}) must exceed bare empty preview ({bare_empty_w})",
            hit.rect.w
        );
        assert!(
            (hit.rect.w - expected_w).abs() <= 2.5,
            "{expected_label}: reply header width ({}) should match icon + label width ({expected_w})",
            hit.rect.w
        );
    }

    // Part B: Clicking ReplyHeaderHit scrolls to the original message and runs smooth highlight
    // animation that completes after > 1.7s of animation ticks.
    let mut messages = long_chat_messages(&ids, 36);
    let target_id = messages[7].id;
    messages.last_mut().expect("last message").reply_to_id = Some(target_id);
    let snap_long = base_snapshot(&ids, messages);

    let mut app_jump = UiApp::new();
    app_jump.apply_snapshot(snap_long);
    layout_settled(&mut app_jump);

    let before_scroll = app_jump.chat_feed().scroll.offset_dp(SCALE);
    assert!(before_scroll > 400.0);

    let reply_hit = app_jump
        .chat_feed()
        .layout()
        .reply_hits
        .iter()
        .find(|h| h.target_message_id == target_id)
        .copied()
        .expect("visible ReplyHeaderHit on bottom message");
    let (rx, ry) = rect_center(reply_hit.rect);
    let _ = click_at(&mut app_jump, rx, ry);

    assert!(
        app_jump.has_smooth_animations() && app_jump.chat_feed().is_animating(),
        "clicking ReplyHeaderHit must start smooth scroll + highlight animation"
    );
    assert!(
        app_jump.chat_feed().scroll.target_dp() < before_scroll - 200.0,
        "reply click must scroll upward toward target message"
    );

    // Advance > 1.7s at 60 FPS (120 * 0.016s = 1.92s) so both smooth scroll and 1.6s highlight finish.
    for _ in 0..120 {
        app_jump.tick_animations(0.016);
    }
    layout_once(&mut app_jump);
    assert!(
        !app_jump.has_smooth_animations() && !app_jump.chat_feed().is_animating(),
        "reply jump highlight and scroll animation must complete after > 1.7s"
    );

    let vp = app_jump.chat_feed().layout().feed_viewport_rect;
    let target_row = app_jump
        .chat_feed()
        .layout()
        .message_rows
        .iter()
        .find(|(id, _)| *id == target_id)
        .map(|(_, r)| *r)
        .expect("target message must be rendered after reply jump");
    assert!(
        target_row.y >= vp.y && target_row.bottom() <= vp.bottom(),
        "target message row ({target_row:?}) must be visible inside viewport ({vp:?})"
    );
}

#[test]
fn autoscroll_submit_typing_setting_scroll_down_and_last_reaction() {
    let ids = TestIds::fixed();
    let messages = long_chat_messages(&ids, 36);
    let last_msg_id = messages.last().expect("last msg").id;
    let mut snap = base_snapshot(&ids, messages);
    assert!(!snap.settings.autoscroll_on_typing);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_settled(&mut app);

    // 1. At bottom with has_newer_messages == false -> no «Вниз» button.
    assert!(app.chat_feed().layout().scroll_down_btn_rect.is_none());

    // Scroll up.
    app.chat_feed_mut().scroll.jump_to(0.0);
    app.chat_feed_mut().stick_to_bottom = false;
    layout_once(&mut app);
    assert!(app.chat_feed().scroll.max_scroll_dp() > 400.0);

    // 2. autoscroll_on_typing == false: typing while scrolled up must NOT scroll down.
    app.chat_feed_mut().focus_composer();
    let typing_off_actions = app.handle_event(UiInputEvent::Text("черновик".to_string()));
    assert!(!app.chat_feed().stick_to_bottom);
    assert!(app.chat_feed().scroll.target_dp() <= 1.0);
    assert!(
        !typing_off_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::JumpToLatest { .. })))
    );

    // 3. Submit (Enter) while scrolled up MUST scroll down unconditionally.
    let submit_actions = press_key(&mut app, KeyCode::Enter);
    assert!(submit_actions.iter().any(|a| matches!(
        a,
        UiAction::Core(CoreCommand::SendMessage { chat_id, body, .. })
            if *chat_id == ids.group_id && body == "черновик"
    )));
    assert!(app.chat_feed().stick_to_bottom);
    let max_s = app.chat_feed().scroll.max_scroll_dp();
    assert!((max_s - app.chat_feed().scroll.target_dp()).abs() <= 1.0);

    // 4. Submit with has_newer_messages == true must emit CoreCommand::JumpToLatest.
    snap.has_newer_messages = true;
    app.apply_snapshot(snap.clone());
    app.chat_feed_mut().scroll.jump_to(0.0);
    app.chat_feed_mut().stick_to_bottom = false;
    layout_once(&mut app);
    app.chat_feed_mut().focus_composer();
    let _ = app.handle_event(UiInputEvent::Text("к новым".to_string()));
    let submit_newer_actions = press_key(&mut app, KeyCode::Enter);
    assert!(
        submit_newer_actions.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        }))
    );

    // 5. «Вниз» button visible when has_newer_messages == true (even at bottom of window),
    //    clicking emits CoreCommand::JumpToLatest once the previous jump settles.
    snap.has_newer_messages = false;
    app.apply_snapshot(snap.clone());
    snap.has_newer_messages = true;
    app.apply_snapshot(snap.clone());
    let max_s = app.chat_feed().scroll.max_scroll_dp();
    app.chat_feed_mut().scroll.jump_to(max_s);
    layout_once(&mut app);
    let down_btn_newer = app
        .chat_feed()
        .layout()
        .scroll_down_btn_rect
        .expect("scroll-down button must be visible when has_newer_messages=true");
    let (dx, dy) = rect_center(down_btn_newer);
    let down_newer_actions = click_at(&mut app, dx, dy);
    assert!(
        down_newer_actions.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        }))
    );

    // 6. «Вниз» button visible when scrolled up (has_newer_messages == false), clicking scrolls down.
    snap.has_newer_messages = false;
    app.apply_snapshot(snap.clone());
    app.chat_feed_mut().scroll.jump_to(0.0);
    app.chat_feed_mut().stick_to_bottom = false;
    layout_once(&mut app);
    let down_btn = app
        .chat_feed()
        .layout()
        .scroll_down_btn_rect
        .expect("scroll-down button must be visible when scrolled up");
    let (dx, dy) = rect_center(down_btn);
    let _ = click_at(&mut app, dx, dy);
    assert!(app.chat_feed().stick_to_bottom);
    let max_s = app.chat_feed().scroll.max_scroll_dp();
    assert!((max_s - app.chat_feed().scroll.target_dp()).abs() <= 1.0);

    // 7. Toggle autoscroll_on_typing in Settings -> emits UpdateClientSettings(autoscroll_on_typing=true).
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    layout_once(&mut app);
    let toggle_rect = app
        .settings_modal()
        .layout()
        .toggle_autoscroll_rect
        .expect("toggle_autoscroll_rect in NotificationsTray settings tab");
    let (tx, ty) = rect_center(toggle_rect);
    let toggle_actions = click_at(&mut app, tx, ty);
    let updated_settings = toggle_actions
        .iter()
        .find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s.clone()),
            _ => None,
        })
        .expect("clicking autoscroll toggle must emit UpdateClientSettings");
    assert!(updated_settings.autoscroll_on_typing);

    // Apply updated setting, close settings, scroll up, and verify typing now scrolls down.
    snap.settings = *updated_settings;
    app.apply_snapshot(snap.clone());
    let _ = press_key(&mut app, KeyCode::Escape);
    app.chat_feed_mut().scroll.jump_to(0.0);
    app.chat_feed_mut().stick_to_bottom = false;
    layout_once(&mut app);
    app.chat_feed_mut().focus_composer();
    let _ = app.handle_event(UiInputEvent::Text("печатаю".to_string()));
    assert!(app.chat_feed().stick_to_bottom);
    let max_s = app.chat_feed().scroll.max_scroll_dp();
    assert!((max_s - app.chat_feed().scroll.target_dp()).abs() <= 1.0);

    // 8. Reaction added under the very last message while at bottom must fit fully inside viewport.
    app.chat_feed_mut().composer.set_value("");
    app.chat_feed_mut().scroll.jump_to(max_s);
    app.chat_feed_mut().stick_to_bottom = true;
    layout_settled(&mut app);

    snap.messages
        .last_mut()
        .expect("last msg")
        .reactions
        .push(ReactionDto {
            emoji: "🔥".to_string(),
            user_ids: vec![ids.me_id],
        });
    app.apply_snapshot(snap);
    layout_settled(&mut app);

    let vp = app.chat_feed().layout().feed_viewport_rect;
    let last_pill = app
        .chat_feed()
        .layout()
        .reaction_hits
        .iter()
        .find(|(mid, emoji, _)| *mid == last_msg_id && emoji == "🔥")
        .map(|(_, _, r)| *r)
        .expect("reaction pill under last message must be rendered");
    assert!(
        last_pill.y >= vp.y && last_pill.bottom() <= vp.bottom(),
        "reaction pill ({last_pill:?}) must fit completely inside feed_viewport_rect ({vp:?})"
    );
}

fn reapply_around_seq(app: &mut UiApp, snap: &mut AppStateSnapshot, seq: i64) {
    snap.around_seq = None;
    app.apply_snapshot(snap.clone());
    snap.around_seq = Some(seq);
    app.apply_snapshot(snap.clone());
    layout_once(app);
    app.settle_animations();
    layout_once(app);
}

#[test]
fn search_jump_scrolls_into_view_and_any_click_clears_around_seq() {
    let ids = TestIds::fixed();
    let mut messages = long_chat_messages(&ids, 36);
    messages[4].body = "Уникальный_маркер_поиска для проверки перехода".to_string();
    let target_seq = messages[4].seq;
    let target_id = messages[4].id;
    let mut snap = base_snapshot(&ids, messages);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_settled(&mut app);

    // Open search modal and click the matching row -> JumpAroundSeq.
    app.members_search_mut().open_search();
    app.members_search_mut()
        .search_input
        .set_value("Уникальный_маркер_поиска");
    layout_once(&mut app);

    let (_, seq, row_rect) = app
        .members_search()
        .modal_layout()
        .search_result_rows
        .iter()
        .copied()
        .find(|(cid, s, _)| *cid == ids.group_id && *s == target_seq)
        .expect("search result row for target_seq");
    assert_eq!(seq, target_seq);

    let (rx, ry) = rect_center(row_rect);
    let jump_actions = click_at(&mut app, rx, ry);
    assert!(
        jump_actions.contains(&UiAction::Core(CoreCommand::JumpAroundSeq {
            chat_id: ids.group_id,
            seq: target_seq,
        }))
    );
    assert!(!app.members_search().has_open_modal());

    // Core responds with around_seq = Some(target_seq).
    snap.around_seq = Some(target_seq);
    app.apply_snapshot(snap.clone());
    layout_once(&mut app);
    app.settle_animations();
    layout_once(&mut app);

    let vp = app.chat_feed().layout().feed_viewport_rect;
    let target_row = app
        .chat_feed()
        .layout()
        .message_rows
        .iter()
        .find(|(id, _)| *id == target_id)
        .map(|(_, r)| *r)
        .expect("target message must be visible in feed after around_seq jump");
    assert!(target_row.y >= vp.y && target_row.bottom() <= vp.bottom());
    assert!(app.chat_feed().has_search_highlight());

    // Any next Left Pressed (empty feed area, message row, sidebar) clears around_seq + highlight.
    let (mx, my) = rect_center(target_row);
    let click_targets = [
        ("empty feed area", vp.right() - 24.0, vp.y + 18.0),
        ("message row", mx, my),
        ("sidebar", 60.0, 420.0),
    ];
    for (idx, (label, x, y)) in click_targets.into_iter().enumerate() {
        if idx > 0 {
            reapply_around_seq(&mut app, &mut snap, target_seq);
            assert!(app.chat_feed().has_search_highlight());
        }
        let actions = press_left_at(&mut app, x, y);
        assert!(
            actions.contains(&UiAction::Core(CoreCommand::ClearAroundSeq)),
            "left press on {label} must emit ClearAroundSeq"
        );
        assert!(
            !app.chat_feed().has_search_highlight(),
            "left press on {label} must clear local search highlight"
        );
    }
}

#[test]
fn geometry_invariants_hover_actions_and_call_panel_buttons() {
    let ids = TestIds::fixed();

    // 1. Hover action bar on a single-line grouped message lies completely inside row_rect
    //    (including its 2dp card padding).
    let msg_first = make_msg(
        ids.group_id,
        1,
        ids.me_id,
        "Первое сообщение группы",
        ts(15, 0),
    );
    let msg_grouped = make_msg(ids.group_id, 2, ids.me_id, "Ок", ts(15, 1));
    assert!(is_message_grouped(Some(&msg_first), &msg_grouped));
    let snap = base_snapshot(&ids, vec![msg_first, msg_grouped.clone()]);
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    let row_rect = app
        .chat_feed()
        .layout()
        .message_rows
        .iter()
        .find(|(id, _)| *id == msg_grouped.id)
        .map(|(_, r)| *r)
        .expect("grouped message row rect");
    let (hx, hy) = rect_center(row_rect);
    let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: hx, y_dp: hy });
    layout_once(&mut app);

    let hits: Vec<_> = app
        .chat_feed()
        .layout()
        .hover_actions
        .iter()
        .filter(|h| h.message_id == msg_grouped.id)
        .copied()
        .collect();
    assert_eq!(hits.len(), 4);
    for expected in [
        HoverActionKind::React,
        HoverActionKind::Reply,
        HoverActionKind::Edit,
        HoverActionKind::Delete,
    ] {
        assert!(hits.iter().any(|h| h.kind == expected));
    }

    let min_x = hits.iter().map(|h| h.rect.x).fold(f32::INFINITY, f32::min);
    let max_r = hits
        .iter()
        .map(|h| h.rect.right())
        .fold(f32::NEG_INFINITY, f32::max);
    let min_y = hits.iter().map(|h| h.rect.y).fold(f32::INFINITY, f32::min);
    let max_b = hits
        .iter()
        .map(|h| h.rect.bottom())
        .fold(f32::NEG_INFINITY, f32::max);
    let (bar_left, bar_right, bar_top, bar_bottom) =
        (min_x - 2.0, max_r + 2.0, min_y - 2.0, max_b + 2.0);
    assert!(
        bar_left >= row_rect.x
            && bar_right <= row_rect.right()
            && bar_top >= row_rect.y
            && bar_bottom <= row_rect.bottom(),
        "hover actions card ({bar_left}..{bar_right}, {bar_top}..{bar_bottom}) must fit inside grouped row_rect ({row_rect:?})"
    );

    // 2. Expanded call panel controls vertically centered in the bottom controls zone.
    let call_snap = active_call_snapshot(&ids, true);
    let mut call_app = UiApp::new();
    call_app.apply_snapshot(call_snap);
    call_app.call_panel_mut().set_collapsed(false);
    layout_once(&mut call_app);
    assert_call_expanded_controls_centered(&call_app);

    // 3. Collapsed call bar «Развернуть» button vertically centered to the 1dp bottom border.
    call_app.call_panel_mut().set_collapsed(true);
    layout_once(&mut call_app);
    assert_call_collapsed_expand_centered(&call_app);
}

#[test]
fn stage2_chat_ux_visual_scenes_qhd() {
    let dump_dir = std::env::var_os(DUMP_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Some(dir) = &dump_dir {
        std::fs::create_dir_all(dir).expect("create RUDIS_DUMP_STAGE2_S4_DIR");
    }
    let ids = TestIds::fixed();

    // Scene 01: Replies to textless GIF/image/file, hover on single-line grouped message,
    // emoji text in composer, and reply-to-GIF banner above composer.
    let rgba_01 = {
        let mut msg_gif = make_msg(ids.group_id, 1, ids.admin_id, "", ts(18, 10));
        msg_gif.attachments.push(make_attachment(
            ids.att_gif_id,
            ids.group_id,
            ids.admin_id,
            AttachmentKind::Image,
            "celebrate.gif",
            "image/gif",
            Some((300, 150)),
        ));
        let mut msg_reply_gif = make_msg(
            ids.group_id,
            2,
            ids.alice_id,
            "Классная гифка, сохранила в избранное!",
            ts(18, 11),
        );
        msg_reply_gif.reply_to_id = Some(msg_gif.id);

        let mut msg_img = make_msg(ids.group_id, 3, ids.admin_id, "", ts(18, 12));
        msg_img.attachments.push(make_attachment(
            ids.att_img_id,
            ids.group_id,
            ids.admin_id,
            AttachmentKind::Image,
            "layout-check.png",
            "image/png",
            Some((300, 150)),
        ));
        let mut msg_reply_img = make_msg(
            ids.group_id,
            4,
            ids.alice_id,
            "Выравнивание на скрине ровное.",
            ts(18, 13),
        );
        msg_reply_img.reply_to_id = Some(msg_img.id);

        let mut msg_file = make_msg(ids.group_id, 5, ids.admin_id, "", ts(18, 14));
        msg_file.attachments.push(make_attachment(
            ids.att_file_named_id,
            ids.group_id,
            ids.admin_id,
            AttachmentKind::File,
            "stage2-spec.pdf",
            "application/pdf",
            None,
        ));
        let mut msg_reply_file = make_msg(
            ids.group_id,
            6,
            ids.me_id,
            "Открыл спецификацию, сейчас всё сверю.",
            ts(18, 15),
        );
        msg_reply_file.reply_to_id = Some(msg_file.id);

        let msg_grouped = make_msg(
            ids.group_id,
            7,
            ids.me_id,
            "Готово, однострочное сгруппированное сообщение.",
            ts(18, 16),
        );
        assert!(is_message_grouped(Some(&msg_reply_file), &msg_grouped));

        let mut snap = base_snapshot(
            &ids,
            vec![
                msg_gif.clone(),
                msg_reply_gif,
                msg_img,
                msg_reply_img,
                msg_file,
                msg_reply_file,
                msg_grouped.clone(),
            ],
        );
        snap.decoded_images.insert(
            ids.att_gif_id,
            synthetic_decoded_gif(300, 150, [88, 101, 242], [235, 69, 158]),
        );
        snap.decoded_images.insert(
            ids.att_img_id,
            synthetic_decoded_image(300, 150, [36, 130, 120], [80, 175, 220]),
        );

        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        app.chat_feed_mut().reply_to = Some(msg_gif.id);
        app.chat_feed_mut()
            .composer
            .set_value("Привет 😀🎉 проверка выравнивания 👍");
        app.chat_feed_mut().composer.set_focused(true);

        let mut cap = SceneCapture::new();
        cap.step_settled(&mut app);
        let grouped_row = app
            .chat_feed()
            .layout()
            .message_rows
            .iter()
            .find(|(id, _)| *id == msg_grouped.id)
            .map(|(_, r)| *r)
            .expect("grouped message visible in scene 01");
        let (hx, hy) = rect_center(grouped_row);
        let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: hx, y_dp: hy });
        cap.capture(
            &mut app,
            dump_dir.as_deref(),
            "01-chat-hover-replies-emoji.png",
        )
    };

    // Scene 02: Long chat (36 messages) scrolled up after clicking a reply header ->
    // active jump highlight (elapsed ~ 0.35s, full intensity) + floating «Вниз» button.
    let rgba_02 = {
        let mut messages = long_chat_messages(&ids, 36);
        let target_id = messages[7].id;
        messages[7].body =
            "Целевое сообщение #8: проверяем подсветку после перехода по ответу.".to_string();
        messages.last_mut().expect("last msg").reply_to_id = Some(target_id);
        let snap = base_snapshot(&ids, messages);

        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        let mut cap = SceneCapture::new();
        cap.step_settled(&mut app);

        let hit = app
            .chat_feed()
            .layout()
            .reply_hits
            .iter()
            .find(|h| h.target_message_id == target_id)
            .copied()
            .expect("reply header hit in scene 02");
        let (rx, ry) = rect_center(hit.rect);
        let _ = click_at(&mut app, rx, ry);

        // Advance 22 * 0.016s = 0.352s (peak plateau [0.15s..0.45s] of JumpHighlight).
        for _ in 0..22 {
            app.tick_animations(0.016);
        }
        let rgba = cap.capture(
            &mut app,
            dump_dir.as_deref(),
            "02-chat-scroll-down-and-jump.png",
        );
        assert!(app.has_smooth_animations());
        assert!(app.chat_feed().layout().scroll_down_btn_rect.is_some());
        let vp = app.chat_feed().layout().feed_viewport_rect;
        let target_row = app
            .chat_feed()
            .layout()
            .message_rows
            .iter()
            .find(|(id, _)| *id == target_id)
            .map(|(_, r)| *r)
            .expect("target message visible in scene 02");
        assert!(target_row.y >= vp.y && target_row.bottom() <= vp.bottom());
        rgba
    };

    // Scene 03: Chat at very bottom with reaction pills fully visible under the last message +
    // human-readable file-size error banner above composer.
    let rgba_03 = {
        let messages = long_chat_messages(&ids, 36);
        let last_id = messages.last().expect("last msg").id;
        let mut snap = base_snapshot(&ids, messages);
        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());

        let mut cap = SceneCapture::new();
        cap.step_settled(&mut app);

        snap.messages.last_mut().expect("last msg").reactions = vec![
            ReactionDto {
                emoji: "🔥".to_string(),
                user_ids: vec![ids.me_id, ids.alice_id],
            },
            ReactionDto {
                emoji: "👍".to_string(),
                user_ids: vec![ids.admin_id],
            },
        ];
        app.apply_snapshot(snap);
        app.set_local_error("Файл слишком большой (137.8 МБ; лимит сервера — 100 МБ)");

        cap.step_settled(&mut app);
        let rgba = cap.capture(
            &mut app,
            dump_dir.as_deref(),
            "03-chat-last-reaction-and-filesize-err.png",
        );

        let vp = app.chat_feed().layout().feed_viewport_rect;
        let last_pills: Vec<Rect> = app
            .chat_feed()
            .layout()
            .reaction_hits
            .iter()
            .filter(|(mid, _, _)| *mid == last_id)
            .map(|(_, _, r)| *r)
            .collect();
        assert_eq!(last_pills.len(), 2);
        for pill in last_pills {
            assert!(pill.y >= vp.y && pill.bottom() <= vp.bottom());
        }
        rgba
    };

    // Scene 04: Open search modal with results from today, earlier this year, and last year
    // (showing human dates and no `#seq`).
    let rgba_04 = {
        let today = Utc::now().date_naive();
        let same_year_date = if today.month() == 1 && today.day() == 1 {
            NaiveDate::from_ymd_opt(today.year(), 1, 2).expect("valid date")
        } else {
            NaiveDate::from_ymd_opt(today.year(), 1, 1).expect("valid date")
        };
        let prev_year_date =
            NaiveDate::from_ymd_opt(today.year() - 1, 11, 24).expect("valid prev-year date");

        let dt_prev_year = prev_year_date
            .and_hms_opt(19, 40, 0)
            .expect("valid hms")
            .and_utc();
        let dt_same_year = same_year_date
            .and_hms_opt(10, 15, 0)
            .expect("valid hms")
            .and_utc();
        let dt_today = today.and_hms_opt(14, 25, 0).expect("valid hms").and_utc();

        let messages = vec![
            make_msg(
                ids.group_id,
                1,
                ids.admin_id,
                "Готовим первый релиз Stage 1 — проверяем стабильность звонков.",
                dt_prev_year,
            ),
            make_msg(
                ids.group_id,
                2,
                ids.alice_id,
                "Обновили заметки про релиз в этом году и убрали #seq из выдачи.",
                dt_same_year,
            ),
            make_msg(
                ids.group_id,
                3,
                ids.me_id,
                "Сегодняшний релиз Chat UX готов к визуальной проверке.",
                dt_today,
            ),
        ];
        let snap = base_snapshot(&ids, messages);
        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        app.members_search_mut().open_search();
        app.members_search_mut().search_input.set_value("релиз");

        let mut cap = SceneCapture::new();
        let rgba = cap.capture(&mut app, dump_dir.as_deref(), "04-search-results-modal.png");
        assert_eq!(
            app.members_search().modal_layout().search_result_rows.len(),
            3
        );
        rgba
    };

    // Scene 05: Active expanded call with no_camera (Микрофон | Звук | Нет камеры | ⚙️ | Выйти).
    let rgba_05 = {
        let snap = active_call_snapshot(&ids, true);
        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        app.call_panel_mut().set_collapsed(false);

        let mut cap = SceneCapture::new();
        let rgba = cap.capture(&mut app, dump_dir.as_deref(), "05-call-expanded.png");
        assert_call_expanded_controls_centered(&app);
        rgba
    };

    // Scene 06: Collapsed call bar with vertically centered «Развернуть» button.
    let rgba_06 = {
        let snap = active_call_snapshot(&ids, true);
        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        app.call_panel_mut().set_collapsed(true);

        let mut cap = SceneCapture::new();
        let rgba = cap.capture(&mut app, dump_dir.as_deref(), "06-call-collapsed.png");
        assert_call_collapsed_expand_centered(&app);
        rgba
    };

    // Scene 07: Settings modal on NotificationsTray tab with «Автоскролл вниз при наборе текста» enabled.
    let rgba_07 = {
        let mut snap = base_snapshot(
            &ids,
            vec![make_msg(
                ids.group_id,
                1,
                ids.alice_id,
                "Настройки автоскролла",
                ts(18, 0),
            )],
        );
        snap.settings.autoscroll_on_typing = true;
        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        let _ = app
            .settings_modal_mut()
            .open_on_tab(SettingsTab::NotificationsTray, &snap);

        let mut cap = SceneCapture::new();
        let rgba = cap.capture(&mut app, dump_dir.as_deref(), "07-settings-autoscroll.png");
        assert!(app.settings_modal().is_open());
        assert!(
            app.settings_modal()
                .layout()
                .toggle_autoscroll_rect
                .is_some()
        );
        rgba
    };

    // All 7 visual scenes must be distinct.
    let bufs = [
        &rgba_01, &rgba_02, &rgba_03, &rgba_04, &rgba_05, &rgba_06, &rgba_07,
    ];
    for i in 0..bufs.len() {
        for j in (i + 1)..bufs.len() {
            assert_ne!(
                bufs[i],
                bufs[j],
                "visual scenes {} and {} must differ",
                i + 1,
                j + 1
            );
        }
    }
}

#[test]
fn esc_in_active_call_preserves_unfocused_composer_for_hotkeys() {
    let ids = TestIds::fixed();
    let mut snap = active_call_snapshot(&ids, true);
    snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    snap.settings.ptt_key = "KeyV".to_string();

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    app.chat_feed_mut().composer.set_focused(false);
    assert!(!app.chat_feed().composer.is_focused());

    // 1. Bare Esc during an active call must NOT focus composer; PTT (V) and Mute (M) must fire.
    let _ = press_key(&mut app, KeyCode::Escape);
    assert!(
        !app.chat_feed().composer.is_focused(),
        "bare Esc in active call must not steal focus into composer"
    );
    let ptt_down = press_key(&mut app, KeyCode::V);
    assert_eq!(
        ptt_down,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );
    let ptt_up = release_key(&mut app, KeyCode::V);
    assert_eq!(
        ptt_up,
        vec![UiAction::Core(CoreCommand::SetPttActive(false))]
    );
    let mute_down = press_key(&mut app, KeyCode::M);
    assert_eq!(mute_down, vec![UiAction::Core(CoreCommand::SetMuted(true))]);
    let _ = release_key(&mut app, KeyCode::M);

    // 2. Closing call_panel volume popover with Esc must NOT focus composer either.
    let (_, vol_rect) = app
        .call_panel()
        .call_layout()
        .volume_btn_rects
        .iter()
        .find(|(uid, _)| *uid == ids.alice_id)
        .copied()
        .expect("alice volume button in active call");
    let (vx, vy) = rect_center(vol_rect);
    let _ = click_at(&mut app, vx, vy);
    assert!(app.call_panel().volume_popover.is_some());

    let _ = press_key(&mut app, KeyCode::Escape);
    assert!(app.call_panel().volume_popover.is_none());
    assert!(
        !app.chat_feed().composer.is_focused(),
        "Esc closing call volume popover must not focus composer in active call"
    );

    let ptt_down_2 = press_key(&mut app, KeyCode::V);
    assert_eq!(
        ptt_down_2,
        vec![UiAction::Core(CoreCommand::SetPttActive(true))]
    );
    let _ = release_key(&mut app, KeyCode::V);
    let mute_down_2 = press_key(&mut app, KeyCode::M);
    assert_eq!(
        mute_down_2,
        vec![UiAction::Core(CoreCommand::SetMuted(true))]
    );
    let _ = release_key(&mut app, KeyCode::M);

    // 3. If composer was already focused in a call, Esc leaves it focused.
    app.chat_feed_mut().focus_composer();
    let _ = press_key(&mut app, KeyCode::Escape);
    assert!(app.chat_feed().composer.is_focused());
}

#[test]
fn f1_and_esc_from_sidebar_search_blurs_sidebar_no_double_focus() {
    let ids = TestIds::fixed();
    let snap = base_snapshot(
        &ids,
        vec![make_msg(ids.group_id, 1, ids.alice_id, "Привет", ts(12, 0))],
    );
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    // Focus sidebar search input by clicking it.
    let (sx, sy) = rect_center(app.sidebar().layout().search_rect);
    let _ = click_at(&mut app, sx, sy);
    assert!(app.sidebar().search_input.is_focused());
    assert!(!app.chat_feed().composer.is_focused());

    // F1 opens Settings and blurs sidebar search.
    let _ = press_key(&mut app, KeyCode::F1);
    assert!(app.settings_modal().is_open());
    assert!(
        !app.sidebar().search_input.is_focused(),
        "F1 must blur sidebar search input"
    );

    // Esc closes Settings and focuses composer only (never both inputs).
    let _ = press_key(&mut app, KeyCode::Escape);
    assert!(!app.settings_modal().is_open());
    assert!(app.chat_feed().composer.is_focused());
    assert!(
        !app.sidebar().search_input.is_focused(),
        "sidebar search must stay blurred after Esc restores composer focus"
    );

    // Typing "abc" + Enter goes strictly to composer, not sidebar search.
    let _ = app.handle_event(UiInputEvent::Text("abc".to_string()));
    assert_eq!(app.chat_feed().composer.value(), "abc");
    assert_eq!(app.sidebar().search_input.value(), "");

    let submit_actions = press_key(&mut app, KeyCode::Enter);
    assert!(submit_actions.iter().any(|a| matches!(
        a,
        UiAction::Core(CoreCommand::SendMessage { chat_id, body, .. })
            if *chat_id == ids.group_id && body == "abc"
    )));
    assert!(!app.sidebar().search_input.is_focused());
    assert_eq!(app.sidebar().search_input.value(), "");
}

#[test]
fn autoscroll_on_typing_skips_edit_mode_and_deduplicates_jump_to_latest() {
    let ids = TestIds::fixed();
    let messages = long_chat_messages(&ids, 36);
    let edit_target_id = messages[0].id;
    let mut snap = base_snapshot(&ids, messages);
    snap.settings.autoscroll_on_typing = true;
    snap.has_newer_messages = true;

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_settled(&mut app);

    // Part A: While editing an old message, typing must NOT autoscroll or emit JumpToLatest.
    app.chat_feed_mut().scroll.jump_to(0.0);
    app.chat_feed_mut().stick_to_bottom = false;
    app.chat_feed_mut().editing_message_id = Some(edit_target_id);
    app.chat_feed_mut().composer.set_value("old");
    app.chat_feed_mut().focus_composer();
    layout_once(&mut app);

    let edit_actions = app.handle_event(UiInputEvent::Text("!".to_string()));
    assert!(!app.chat_feed().stick_to_bottom);
    assert!(app.chat_feed().scroll.target_dp() <= 1.0);
    assert!(
        !edit_actions
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::JumpToLatest { .. }))),
        "typing while editing_message_id.is_some() must not emit JumpToLatest"
    );

    // Part B: Normal typing with has_newer_messages == true deduplicates JumpToLatest in flight.
    app.chat_feed_mut().editing_message_id = None;
    app.chat_feed_mut().composer.set_value("");
    let mut jump_count = 0usize;
    for ch in ["a", "b", "c"] {
        let actions = app.handle_event(UiInputEvent::Text(ch.to_string()));
        jump_count += actions
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    UiAction::Core(CoreCommand::JumpToLatest { chat_id }) if *chat_id == ids.group_id
                )
            })
            .count();
    }
    assert_eq!(
        jump_count, 1,
        "typing 3 characters consecutively before JumpToLatest completes must emit exactly 1 JumpToLatest"
    );

    // Error arrival resets jump_to_latest_in_flight so a retry can emit JumpToLatest again.
    snap.status_banner = Some("Failed to jump to latest messages".to_string());
    app.apply_snapshot(snap);
    let retry_actions = app.handle_event(UiInputEvent::Text("d".to_string()));
    assert!(
        retry_actions.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        })),
        "after error_arrived, typing must be able to emit JumpToLatest again"
    );
}

#[test]
fn pending_reply_jump_cancelled_by_manual_scroll_and_error() {
    let ids = TestIds::fixed();
    let unloaded_target = make_msg(
        ids.group_id,
        10,
        ids.alice_id,
        "Давнее исходное сообщение",
        ts(10, 10),
    );
    let build_window = |start_seq: i64, end_seq: i64, reply_target: Uuid| -> Vec<MessageDto> {
        let mut msgs: Vec<MessageDto> = (start_seq..=end_seq)
            .map(|seq| {
                let offset = (seq - start_seq) as u32;
                let sender = if seq % 2 == 0 {
                    ids.me_id
                } else {
                    ids.alice_id
                };
                make_msg(
                    ids.group_id,
                    seq,
                    sender,
                    &format!("Сообщение #{seq} в длинной истории."),
                    ts(11 + offset / 30, (offset % 30) * 2),
                )
            })
            .collect();
        if let Some(last) = msgs.last_mut() {
            last.reply_to_id = Some(reply_target);
        }
        msgs
    };

    // Part A: Manual wheel scroll cancels pending_reply_jump.
    let mut snap = base_snapshot(&ids, build_window(51, 86, unloaded_target.id));
    snap.has_older_messages = true;
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_settled(&mut app);

    let reply_hit = app
        .chat_feed()
        .layout()
        .reply_hits
        .iter()
        .find(|h| h.target_message_id == unloaded_target.id)
        .copied()
        .expect("visible ReplyHeaderHit for unloaded message");
    let (rx, ry) = rect_center(reply_hit.rect);
    let click_actions = click_at(&mut app, rx, ry);
    assert!(
        click_actions.contains(&UiAction::Core(CoreCommand::LoadOlderMessages {
            chat_id: ids.group_id,
        })),
        "clicking reply to unloaded message must emit LoadOlderMessages"
    );

    // User manually scrolls with mouse wheel -> cancels pending_reply_jump.
    let (vx, vy) = rect_center(app.chat_feed().layout().feed_viewport_rect);
    let _ = app.handle_event(UiInputEvent::Scroll {
        delta_x_dp: 0.0,
        delta_y_dp: -80.0,
        x_dp: vx,
        y_dp: vy,
    });
    app.settle_animations();
    layout_once(&mut app);
    let _ = app.drain_pending_commands();

    // Now the older page containing unloaded_target arrives.
    let mut loaded_msgs = vec![unloaded_target.clone()];
    loaded_msgs.extend(build_window(11, 86, unloaded_target.id));
    snap.messages = loaded_msgs;
    snap.has_older_messages = false;
    app.apply_snapshot(snap);
    let pending_cmds = app.drain_pending_commands();
    layout_once(&mut app);

    assert!(
        !pending_cmds
            .iter()
            .any(|c| matches!(c, CoreCommand::LoadOlderMessages { .. })),
        "cancelled pending_reply_jump must not trigger LoadOlderMessages"
    );
    assert!(
        !app.chat_feed().is_animating(),
        "cancelled pending_reply_jump must not hijack scroll or start jump highlight animation"
    );

    // Part B: Error arrival cancels pending_reply_jump so subsequent older page does not keep chaining loads.
    let unloaded_target_2 = make_msg(ids.group_id, 5, ids.bob_id, "Ещё более старое", ts(9, 5));
    let mut snap_err = base_snapshot(&ids, build_window(51, 86, unloaded_target_2.id));
    snap_err.has_older_messages = true;
    let mut app_err = UiApp::new();
    app_err.apply_snapshot(snap_err.clone());
    layout_settled(&mut app_err);

    let reply_hit_2 = app_err
        .chat_feed()
        .layout()
        .reply_hits
        .iter()
        .find(|h| h.target_message_id == unloaded_target_2.id)
        .copied()
        .expect("visible ReplyHeaderHit for second unloaded message");
    let (rx2, ry2) = rect_center(reply_hit_2.rect);
    let click_actions_2 = click_at(&mut app_err, rx2, ry2);
    assert!(
        click_actions_2.contains(&UiAction::Core(CoreCommand::LoadOlderMessages {
            chat_id: ids.group_id,
        }))
    );
    let _ = app_err.drain_pending_commands();

    // Error banner arrives -> cancels pending_reply_jump.
    snap_err.status_banner = Some("Failed to load older messages".to_string());
    app_err.apply_snapshot(snap_err.clone());
    let _ = app_err.drain_pending_commands();

    // Later an older page (seq 20..=86, still without seq 5) arrives -> must NOT auto-chain LoadOlderMessages.
    snap_err.messages = build_window(20, 86, unloaded_target_2.id);
    snap_err.has_older_messages = true;
    app_err.apply_snapshot(snap_err);
    let cmds_after_err = app_err.drain_pending_commands();
    assert!(
        !cmds_after_err
            .iter()
            .any(|c| matches!(c, CoreCommand::LoadOlderMessages { .. })),
        "error_arrived must cancel pending_reply_jump and stop chained LoadOlderMessages"
    );
}

#[test]
fn repeated_identical_status_banner_resets_jump_to_latest_and_reply_jump() {
    let ids = TestIds::fixed();
    let unloaded_target = make_msg(
        ids.group_id,
        5,
        ids.bob_id,
        "Давнее исходное сообщение",
        ts(9, 5),
    );
    let build_window = |start_seq: i64, end_seq: i64, reply_target: Uuid| -> Vec<MessageDto> {
        let mut msgs: Vec<MessageDto> = (start_seq..=end_seq)
            .map(|seq| {
                let offset = (seq - start_seq) as u32;
                let sender = if seq % 2 == 0 {
                    ids.me_id
                } else {
                    ids.alice_id
                };
                make_msg(
                    ids.group_id,
                    seq,
                    sender,
                    &format!("Сообщение #{seq} в длинной истории."),
                    ts(11 + offset / 30, (offset % 30) * 2),
                )
            })
            .collect();
        if let Some(last) = msgs.last_mut() {
            last.reply_to_id = Some(reply_target);
        }
        msgs
    };

    // Part A: Two identical status_banner errors in a row (with incremented status_banner_seq)
    // must reset jump_to_latest_in_flight after the second error too so «Вниз» emits JumpToLatest.
    let mut snap = base_snapshot(&ids, build_window(51, 86, unloaded_target.id));
    snap.has_newer_messages = true;
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    layout_settled(&mut app);

    let click_down = |app: &mut UiApp| -> Vec<UiAction> {
        let btn = app
            .chat_feed()
            .layout()
            .scroll_down_btn_rect
            .expect("scroll-down button must be visible when has_newer_messages=true");
        let (dx, dy) = rect_center(btn);
        click_at(app, dx, dy)
    };

    let click1 = click_down(&mut app);
    assert!(
        click1.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        })),
        "first click on «Вниз» must emit JumpToLatest"
    );
    let click_in_flight = click_down(&mut app);
    assert!(
        !click_in_flight
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::JumpToLatest { .. }))),
        "second click while JumpToLatest is in flight must be deduplicated"
    );

    // Error #1 arrives -> resets jump_to_latest_in_flight.
    snap.status_banner = Some("Failed to jump to latest messages: network error".to_string());
    snap.status_banner_seq = 1;
    app.apply_snapshot(snap.clone());
    layout_once(&mut app);

    let click2 = click_down(&mut app);
    assert!(
        click2.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        })),
        "after first error, «Вниз» must emit JumpToLatest again"
    );

    // Error #2 arrives with the EXACT SAME text and incremented status_banner_seq -> must also reset.
    snap.status_banner_seq = 2;
    app.apply_snapshot(snap.clone());
    layout_once(&mut app);

    let click3 = click_down(&mut app);
    assert!(
        click3.contains(&UiAction::Core(CoreCommand::JumpToLatest {
            chat_id: ids.group_id,
        })),
        "after second identical error with incremented status_banner_seq, «Вниз» must emit JumpToLatest again"
    );

    // Unrelated snapshot keeping the same status_banner AND status_banner_seq must NOT reset in-flight.
    snap.revision += 1;
    app.apply_snapshot(snap);
    layout_once(&mut app);
    let click_stale = click_down(&mut app);
    assert!(
        !click_stale
            .iter()
            .any(|a| matches!(a, UiAction::Core(CoreCommand::JumpToLatest { .. }))),
        "unchanged status_banner and status_banner_seq must not reset jump_to_latest_in_flight"
    );

    // Part B: Two identical status_banner errors in a row also cancel pending_reply_jump on the second error.
    let mut snap_reply = base_snapshot(&ids, build_window(51, 86, unloaded_target.id));
    snap_reply.has_older_messages = true;
    let mut app_reply = UiApp::new();
    app_reply.apply_snapshot(snap_reply.clone());
    layout_settled(&mut app_reply);

    let click_reply = |app: &mut UiApp| -> Vec<UiAction> {
        let hit = app
            .chat_feed()
            .layout()
            .reply_hits
            .iter()
            .find(|h| h.target_message_id == unloaded_target.id)
            .copied()
            .expect("visible ReplyHeaderHit for unloaded target");
        let (rx, ry) = rect_center(hit.rect);
        click_at(app, rx, ry)
    };

    let reply_click_1 = click_reply(&mut app_reply);
    assert!(
        reply_click_1.contains(&UiAction::Core(CoreCommand::LoadOlderMessages {
            chat_id: ids.group_id,
        }))
    );
    let _ = app_reply.drain_pending_commands();

    // Error #1 cancels the first pending_reply_jump.
    snap_reply.status_banner = Some("Failed to load older messages: network error".to_string());
    snap_reply.status_banner_seq = 1;
    app_reply.apply_snapshot(snap_reply.clone());
    let _ = app_reply.drain_pending_commands();
    layout_once(&mut app_reply);

    // User retries clicking the reply header -> arms a fresh pending_reply_jump.
    let _ = click_reply(&mut app_reply);
    let _ = app_reply.drain_pending_commands();

    // Error #2 arrives with identical text and incremented status_banner_seq -> must cancel pending_reply_jump.
    snap_reply.status_banner_seq = 2;
    app_reply.apply_snapshot(snap_reply.clone());
    let _ = app_reply.drain_pending_commands();

    // Delivering an older page still missing target must NOT auto-chain LoadOlderMessages.
    snap_reply.messages = build_window(20, 86, unloaded_target.id);
    snap_reply.has_older_messages = true;
    app_reply.apply_snapshot(snap_reply);
    let cmds_after_second_err = app_reply.drain_pending_commands();
    assert!(
        !cmds_after_second_err
            .iter()
            .any(|c| matches!(c, CoreCommand::LoadOlderMessages { .. })),
        "second identical status_banner with incremented status_banner_seq must cancel pending_reply_jump"
    );
}
