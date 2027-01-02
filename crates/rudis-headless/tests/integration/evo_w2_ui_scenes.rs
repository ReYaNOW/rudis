//! Headless QHD (`2560x1440 @ 1.333`) visual verification scenes and checks
//! for Wave 2 UI states:
//! 1. Desktop chat with `outbox` items (`Sending` / "В очереди" and `Failed` /
//!    "Ошибка отправки" with "Повторить" button) -> `/tmp/rudis-evo-w2-ui/desktop-outbox.png`.
//! 2. Desktop `members_search` modal with active incoming DM call card rendered
//!    above it (E2E #6 z-order) -> `/tmp/rudis-evo-w2-ui/desktop-incoming-over-modal.png`.

use std::path::{Path, PathBuf};

use chrono::{TimeZone, Utc};
use rudis_core::ui_contract::{CoreCommand, IncomingCallState, OutboxItemView, OutboxStatus};
use rudis_draw::{DrawList, TextureIds};
use rudis_headless::layout_audit::audit_draw_list;
use rudis_headless::{render_ui_scene_png, scene_chat_filled, scene_chat_search};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ElementState, Modifiers, MouseButtonKind, UiAction, UiApp, UiCursor, UiInputEvent, Viewport,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;
const OUT_DIR: &str = "/tmp/rudis-evo-w2-ui";

fn out_dir() -> PathBuf {
    let dir = PathBuf::from(OUT_DIR);
    std::fs::create_dir_all(&dir).expect("create /tmp/rudis-evo-w2-ui");
    dir
}

fn verify_qhd_png(path: &Path, rgba: &[u8]) {
    assert_eq!(rgba.len(), (WIDTH * HEIGHT * 4) as usize);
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
    assert_eq!(info.width, WIDTH, "{}", path.display());
    assert_eq!(info.height, HEIGHT, "{}", path.display());
    assert_eq!(info.color_type, png::ColorType::Rgba, "{}", path.display());
}

fn render_draw_list(app: &mut UiApp) -> DrawList {
    let vp = Viewport::new(WIDTH, HEIGHT, SCALE);
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);
    list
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

#[test]
fn desktop_outbox_renders_qhd_png_and_retry_hit() {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let chat_id = snap
        .selected_chat_id
        .expect("scene_chat_filled must select a chat");

    let sending_id = Uuid::from_u128(0xE201);
    let failed_id = Uuid::from_u128(0xE202);
    let t1 = Utc
        .with_ymd_and_hms(2027, 1, 2, 12, 20, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let t2 = Utc
        .with_ymd_and_hms(2027, 1, 2, 12, 20, 15)
        .single()
        .unwrap_or_else(Utc::now);

    snap.outbox = vec![
        OutboxItemView {
            client_msg_id: sending_id,
            chat_id,
            body: "Проверяю отправку сообщения при нестабильном соединении".to_string(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
            created_at: t1,
            status: OutboxStatus::Sending,
        },
        OutboxItemView {
            client_msg_id: failed_id,
            chat_id,
            body: "Это сообщение не дошло — можно повторить отправку".to_string(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
            created_at: t2,
            status: OutboxStatus::Failed {
                error: "Таймаут сети: сервер не ответил".to_string(),
                retryable: true,
            },
        },
    ];
    snap.revision = snap.revision.saturating_add(1);
    app.apply_snapshot(snap);

    let png_path = out_dir().join("desktop-outbox.png");
    let rgba = render_ui_scene_png(&png_path, WIDTH, HEIGHT, SCALE, &mut app)
        .expect("render desktop-outbox.png");
    verify_qhd_png(&png_path, &rgba);

    let list = render_draw_list(&mut app);
    let vp = Viewport::new(WIDTH, HEIGHT, SCALE);
    let mut violations = Vec::new();
    audit_draw_list("desktop-outbox", vp, &list, &mut violations);
    assert!(
        violations.is_empty(),
        "desktop-outbox layout audit failed:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );

    let retry_hits = &app.chat_feed().layout().outbox_retry_hits;
    assert_eq!(
        retry_hits.len(),
        1,
        "only the failed outbox message should expose a retry button, got {retry_hits:?}"
    );
    assert_eq!(retry_hits[0].0, failed_id);
    let retry_r = retry_hits[0].1;
    let actions = click_at(
        &mut app,
        retry_r.x + retry_r.w * 0.5,
        retry_r.y + retry_r.h * 0.5,
    );
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::RetryOutbox {
            client_msg_id: failed_id,
        })),
        "clicking retry button must emit CoreCommand::RetryOutbox, got {actions:?}"
    );
}

#[test]
fn desktop_incoming_call_over_members_search_modal_renders_qhd_png_and_z_order() {
    let mut app = scene_chat_search();
    let mut snap = app.snapshot().clone();
    let call_id = Uuid::from_u128(0xE210);
    let t = Utc
        .with_ymd_and_hms(2027, 1, 2, 12, 25, 0)
        .single()
        .unwrap_or_else(Utc::now);

    snap.incoming_call = Some(IncomingCallState {
        call_id,
        chat_id: Uuid::from_u128(0x22),
        caller_id: Uuid::from_u128(0x04),
        caller_name: "Макс".to_string(),
        with_video: false,
        received_at: t,
    });
    snap.revision = snap.revision.saturating_add(1);
    app.apply_snapshot(snap);
    if !app.members_search().has_open_modal() {
        app.members_search_mut().open_search();
        app.members_search_mut().search_input.set_value("livekit");
    }
    assert!(
        app.members_search().has_open_modal(),
        "members_search modal must stay open under incoming DM call"
    );

    let png_path = out_dir().join("desktop-incoming-over-modal.png");
    let rgba = render_ui_scene_png(&png_path, WIDTH, HEIGHT, SCALE, &mut app)
        .expect("render desktop-incoming-over-modal.png");
    verify_qhd_png(&png_path, &rgba);

    let _ = render_draw_list(&mut app);
    let incoming = app.call_panel().incoming_layout().clone();
    assert!(
        incoming.card_rect.w > 100.0 && incoming.card_rect.h > 50.0,
        "incoming call card rect must be non-empty, got {:?}",
        incoming.card_rect
    );
    let decline_r = incoming.decline_rect;
    let cx = decline_r.x + decline_r.w * 0.5;
    let cy = decline_r.y + decline_r.h * 0.5;

    let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: cx, y_dp: cy });
    let _ = render_draw_list(&mut app);
    assert_eq!(app.desired_cursor(), UiCursor::Pointer);

    let actions = click_at(&mut app, cx, cy);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            UiAction::Core(CoreCommand::DeclineCall { call_id: id }) if *id == call_id
        )),
        "clicking incoming call decline button above members_search modal must emit DeclineCall, got {actions:?}"
    );
}
