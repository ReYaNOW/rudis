//! Headless QHD (`2560x1440 @ 1.333`) verification of chat GIF rendering after
//! LRU eviction / recovery, saving `/tmp/rudis-evo-gif-check/chat_gifs.png` and
//! asserting decoded crisp pixels (not blurred ThumbHash fallback) inside both GIFs.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rudis_core::{
    AppState, AppStateSnapshot, AttachmentLoadState, AuthPhase, ChatSummaryView, CoreCommand,
    MAX_DECODED_IMAGE_COUNT, WsConnectionState,
};
use rudis_draw::{DrawList, Rect, TextureIds};
use rudis_headless::HeadlessRenderer;
use rudis_headless::layout_audit::audit_draw_list;
use rudis_media::{DecodedFrame, DecodedRgba, encode_thumbhash};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, MessageDto, UserDto, UserKind,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{UiApp, Viewport};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;
const MIN_PNG_BYTES: u64 = 15_000;

fn ts_at(min: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, min, 0).unwrap()
}

fn make_user(id: Uuid, username: &str, display_name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: ts_at(0),
        last_seen_at: Some(ts_at(20)),
        avatar_hash: None,
    }
}

/// Builds a crisp 2-frame striped pattern GIF (`DecodedRgba`) whose colors are unmistakable
/// compared to the dark-indigo ThumbHash placeholder.
fn make_crisp_gif(w: u32, h: u32, primary_rgb: [u8; 3], accent_rgb: [u8; 3]) -> Arc<DecodedRgba> {
    let mut frame0 = vec![0u8; (w * h * 4) as usize];
    let mut frame1 = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            let checker = ((x / 24) + (y / 24)) % 2 == 0;
            let c0 = if checker { primary_rgb } else { accent_rgb };
            let c1 = if checker { accent_rgb } else { primary_rgb };
            frame0[off..off + 4].copy_from_slice(&[c0[0], c0[1], c0[2], 255]);
            frame1[off..off + 4].copy_from_slice(&[c1[0], c1[1], c1[2], 255]);
        }
    }
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba: frame0.clone(),
        frames: vec![
            DecodedFrame {
                rgba: frame0,
                delay_ms: 120,
            },
            DecodedFrame {
                rgba: frame1,
                delay_ms: 120,
            },
        ],
    })
}

/// Encodes a dark-magenta ThumbHash intentionally distinct from the bright decoded GIFs.
fn make_distinct_thumbhash(rgb: [u8; 3]) -> Vec<u8> {
    let mut rgba = vec![0u8; 16 * 16 * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    encode_thumbhash(&rgba, 16, 16).expect("encode thumbhash")
}

fn pixel_at(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * WIDTH + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

fn color_l1(a: [u8; 4], b: [u8; 3]) -> u32 {
    u32::from(a[0].abs_diff(b[0])) + u32::from(a[1].abs_diff(b[1])) + u32::from(a[2].abs_diff(b[2]))
}

#[test]
fn chat_gifs_recover_after_eviction_and_render_crisp_qhd_png() {
    let me_id = Uuid::from_u128(100);
    let peer_id = Uuid::from_u128(200);
    let chat_id = Uuid::from_u128(300);

    let emerald_primary = [32, 214, 152];
    let emerald_accent = [20, 148, 108];
    let amber_primary = [242, 168, 42];
    let amber_accent = [214, 102, 46];
    let thumbhash_dark_purple = [72, 24, 96];

    let gif1_decoded = make_crisp_gif(320, 200, emerald_primary, emerald_accent);
    let gif2_decoded = make_crisp_gif(320, 200, amber_primary, amber_accent);
    let thumb_bytes = make_distinct_thumbhash(thumbhash_dark_purple);

    let gif1_att = AttachmentDto {
        id: Uuid::from_u128(401),
        chat_id,
        uploader_id: peer_id,
        kind: AttachmentKind::Image,
        original_filename: "emerald_wave.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 420_000,
        width: Some(320),
        height: Some(200),
        thumbhash: Some(thumb_bytes.clone()),
        sha256: None,
        source_gif_key: None,
        created_at: ts_at(10),
    };
    let gif2_att = AttachmentDto {
        id: Uuid::from_u128(402),
        chat_id,
        uploader_id: me_id,
        kind: AttachmentKind::Image,
        original_filename: "amber_pulse.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 510_000,
        width: Some(320),
        height: Some(200),
        thumbhash: Some(thumb_bytes),
        sha256: None,
        source_gif_key: None,
        created_at: ts_at(12),
    };

    let messages = vec![
        MessageDto {
            id: Uuid::from_u128(501),
            chat_id,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::from_u128(601),
            reply_to_id: None,
            body: "Первая GIF (переживает вытеснение из LRU и восстанавливается)".to_string(),
            attachments: vec![gif1_att.clone()],
            reactions: Vec::new(),
            created_at: ts_at(10),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: Uuid::from_u128(502),
            chat_id,
            seq: 2,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(602),
            reply_to_id: None,
            body: "Вторая GIF (остаётся чёткой и анимированной рядом в том же чате)".to_string(),
            attachments: vec![gif2_att.clone()],
            reactions: Vec::new(),
            created_at: ts_at(12),
            edited_at: None,
            deleted_at: None,
        },
    ];

    let mut store = AppState::new();
    let make_snap = |store: &AppState| AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "sergey", "Сергей")),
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
            last_msg_seq: 2,
            last_read_seq: 2,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("GIF".to_string()),
            last_message_at: Some(ts_at(12)),
            active_call_id: None,
        }],
        messages: messages.clone(),
        decoded_images: store.snapshot().decoded_images,
        attachment_states: store.attachment_states.clone(),
        ..AppStateSnapshot::default()
    };

    let mut app = UiApp::new();
    // 1) Initial load: both GIFs decoded.
    store.cache_decoded_image(gif1_att.id, Arc::clone(&gif1_decoded));
    store.cache_decoded_image(gif2_att.id, Arc::clone(&gif2_decoded));
    store.attachment_states.insert(
        gif1_att.id,
        AttachmentLoadState::Ready {
            local_path: Some("att/gif1".to_string()),
        },
    );
    store.attachment_states.insert(
        gif2_att.id,
        AttachmentLoadState::Ready {
            local_path: Some("att/gif2".to_string()),
        },
    );
    app.apply_snapshot(make_snap(&store));
    let _ = app.drain_pending_commands();

    // 2) Evict gif1 by filling LRU beyond MAX_DECODED_IMAGE_COUNT while keeping gif2 fresh.
    for _ in 0..MAX_DECODED_IMAGE_COUNT {
        store.cache_decoded_image(
            Uuid::new_v4(),
            Arc::new(DecodedRgba {
                w: 1,
                h: 1,
                has_alpha: false,
                rgba: vec![1, 2, 3, 255],
                frames: Vec::new(),
            }),
        );
    }
    store.cache_decoded_image(gif2_att.id, Arc::clone(&gif2_decoded));
    assert!(!store.snapshot().decoded_images.contains_key(&gif1_att.id));

    // 3) Sync evicted snapshot -> UI must automatically re-request gif1 despite Ready state.
    app.apply_snapshot(make_snap(&store));
    let recovery_cmds = app.drain_pending_commands();
    assert!(
        recovery_cmds.iter().any(|c| matches!(
            c,
            CoreCommand::RequestImagePreview { attachment_id } if *attachment_id == gif1_att.id
        )),
        "UI must request recovery preview for evicted gif1, got {recovery_cmds:?}"
    );

    // 4) Fulfill recovery decode in AppState and apply recovered snapshot.
    store.cache_decoded_image(gif1_att.id, Arc::clone(&gif1_decoded));
    app.apply_snapshot(make_snap(&store));
    let _ = app.drain_pending_commands();

    // 5) Render once at 2560x1440 @ 1.333, audit the exact DrawList, and save PNG.
    let vp = Viewport::new(WIDTH, HEIGHT, SCALE);
    let mut renderer = HeadlessRenderer::new(WIDTH, HEIGHT).expect("create HeadlessRenderer");
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(SCALE);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);
    let mut violations = Vec::new();
    audit_draw_list("chat_gifs_recovered", vp, &list, &mut violations);
    assert!(
        violations.is_empty(),
        "layout audit failed:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );

    // 6) Execute the same DrawList into /tmp/rudis-evo-gif-check/chat_gifs.png.
    let out_dir = PathBuf::from("/tmp/rudis-evo-gif-check");
    std::fs::create_dir_all(&out_dir).expect("create /tmp/rudis-evo-gif-check");
    let png_path = out_dir.join("chat_gifs.png");
    let rgba = renderer
        .render_to_png(&list, &png_path)
        .expect("render chat_gifs.png");

    let meta = std::fs::metadata(&png_path).expect("chat_gifs.png metadata");
    assert!(
        meta.len() > MIN_PNG_BYTES,
        "PNG too small: {} bytes",
        meta.len()
    );
    let decoder = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(&png_path).expect("open chat_gifs.png"),
    ));
    let reader = decoder.read_info().expect("read PNG header");
    assert_eq!(reader.info().width, WIDTH);
    assert_eq!(reader.info().height, HEIGHT);

    // 7) Verify both GIF image rects contain crisp decoded GIF pixels, NOT dark-purple ThumbHash.
    let hits = &app.chat_feed().layout().image_hits;
    let rect_for = |id: Uuid| -> Rect {
        hits.iter()
            .find_map(|&(att_id, r)| (att_id == id).then_some(r))
            .unwrap_or_else(|| panic!("missing rendered image hit rect for {id}"))
    };
    let check_gif_pixels = |rect: Rect, primary: [u8; 3], accent: [u8; 3], label: &str| {
        // Sample interior away from rounded corners and the top-left GIF badge.
        let x0 = ((rect.x + rect.w * 0.35) * SCALE).round() as u32;
        let x1 = ((rect.x + rect.w * 0.85) * SCALE).round() as u32;
        let y0 = ((rect.y + rect.h * 0.35) * SCALE).round() as u32;
        let y1 = ((rect.y + rect.h * 0.85) * SCALE).round() as u32;
        assert!(x1 > x0 && y1 > y0, "{label}: invalid sample box");

        let mut primary_hits = 0usize;
        let mut accent_hits = 0usize;
        let mut thumbhash_hits = 0usize;
        for y in (y0..y1).step_by(3) {
            for x in (x0..x1).step_by(3) {
                let px = pixel_at(&rgba, x, y);
                if color_l1(px, primary) < 30 {
                    primary_hits += 1;
                } else if color_l1(px, accent) < 30 {
                    accent_hits += 1;
                } else if color_l1(px, thumbhash_dark_purple) < 40 {
                    thumbhash_hits += 1;
                }
            }
        }
        assert!(
            primary_hits > 50 && accent_hits > 50,
            "{label}: expected crisp checkerboard decoded pixels (primary={primary_hits}, accent={accent_hits}, thumbhash={thumbhash_hits})"
        );
        assert_eq!(
            thumbhash_hits, 0,
            "{label}: must render decoded GIF pixels, not ThumbHash placeholder"
        );
    };

    check_gif_pixels(
        rect_for(gif1_att.id),
        emerald_primary,
        emerald_accent,
        "recovered gif1",
    );
    check_gif_pixels(
        rect_for(gif2_att.id),
        amber_primary,
        amber_accent,
        "animated gif2",
    );
}
