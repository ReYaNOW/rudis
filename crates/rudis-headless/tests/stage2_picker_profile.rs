//! Visual headless PNG renders (QHD 2560x1440 @ 1.333x) and interaction tests
//! for Stage 2 Track 3 (GIF/Sticker/Emoji picker polish, favorites dedup,
//! Klipy attribution, user avatars across chat/sidebar/settings/calls, and
//! GIF metadata toggle).

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    CoreCommand, GifPreviewState, WsConnectionState,
};
use rudis_draw::{DrawList, Rect, TextureIds};
use rudis_headless::{HeadlessRenderer, render_ui_scene_png};
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    AttachmentDto, AttachmentKind, CallKind, CallParticipantState, CallStatus, ChatKind,
    ChatMemberDto, ChatMemberRole, FavoriteGifDto, GifCategoryDto, GifItemDto, MessageDto,
    StickerItemDto, UserDto, UserKind, UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ElementState, EmojiPickerTarget, GifSubTab, Modifiers, MouseButtonKind, PickerTab, SettingsTab,
    UiAction, UiApp, UiInputEvent, Viewport,
};
use uuid::Uuid;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SCALE: f32 = 1.333;

const AVATAR_HASH_ME: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff";
const AVATAR_HASH_OLEG: &str = "11223344556677889900aabbccddeeff0123456789abcdef0123456789abcdef";
const AVATAR_HASH_ALEX: &str = "99887766554433221100ffeeddccbbaa99887766554433221100ffeeddccbbaa";
const AVATAR_HASH_ALICE: &str = "deadbeefcafebabe0123456789abcdefdeadbeefcafebabe0123456789abcdef";

const SHARED_FAV_SHA256: &str = "4a7d1ed414474e4033ac29ccb8653d9b4a7d1ed414474e4033ac29ccb8653d9b";
const OTHER_FAV_SHA256_1: &str = "7f83b1657ff1fc53b92dc18148a1d65dfc2d4b1fa3d677284addd200126d9069";
const OTHER_FAV_SHA256_2: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn ts(hour: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 4, 20, hour, min, 0)
        .single()
        .expect("valid test timestamp")
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn make_text_and_icons() -> (TextSystem, IconRasterizer) {
    let ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let icons = IconRasterizer::new(SCALE);
    (ts, icons)
}

fn layout_once(app: &mut UiApp) {
    let (mut text, mut icons) = make_text_and_icons();
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut text,
        &mut icons,
        Viewport::new(WIDTH, HEIGHT, SCALE),
    );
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

/// Renders frame 1 into a live [`HeadlessRenderer`] (uploading all textures and computing
/// layout), applies an interactive step (such as scroll or hover), then renders frame 2
/// on the same GL context and writes the final PNG to `path`.
fn render_two_frame_scene_png(
    path: &Path,
    app: &mut UiApp,
    step: impl FnOnce(&mut UiApp),
) -> Result<Vec<u8>, String> {
    let mut renderer = HeadlessRenderer::new(WIDTH, HEIGHT)?;
    let (mut ts, mut icons) = make_text_and_icons();
    let vp = Viewport::new(WIDTH, HEIGHT, SCALE);

    let mut list1 = DrawList::new();
    app.render(&mut list1, &mut ts, &mut icons, vp);
    let _ = renderer.render(&list1)?;

    step(app);

    let mut list2 = DrawList::new();
    app.render(&mut list2, &mut ts, &mut icons, vp);
    renderer.render_to_png(&list2, path)
}

fn verify_png(path: &Path, rgba: &[u8]) {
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

#[inline]
fn premul_ch(c: u8, a: u8) -> u8 {
    ((u16::from(c) * u16::from(a) + 127) / 255) as u8
}

/// Generates a high-contrast 128x128 synthetic user avatar with a distinct
/// gradient and geometric emblem so custom avatars stand out clearly from initials.
fn make_user_avatar(c0: [u8; 3], c1: [u8; 3], accent: [u8; 3], pattern: u8) -> Arc<DecodedRgba> {
    let (w, h) = (128u32, 128u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    for y in 0..h {
        let ty = y as f32 / (h - 1) as f32;
        for x in 0..w {
            let tx = x as f32 / (w - 1) as f32;
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let t = (tx * 0.55 + ty * 0.45).clamp(0.0, 1.0);
            let mut rgb = [
                (c0[0] as f32 * (1.0 - t) + c1[0] as f32 * t) as u8,
                (c0[1] as f32 * (1.0 - t) + c1[1] as f32 * t) as u8,
                (c0[2] as f32 * (1.0 - t) + c1[2] as f32 * t) as u8,
            ];
            let mark = match pattern {
                // Bright diamond + outer ring
                0 => {
                    let manhattan = dx.abs() + dy.abs();
                    (manhattan < 26.0) || ((dist - 44.0).abs() < 4.5)
                }
                // Bold diagonal chevrons + inner disc
                1 => dist < 20.0 || (((dx.abs() - dy) as i32).abs() % 28 < 7),
                // Crisp diagonal bands + center square
                2 => {
                    (dx.abs() < 16.0 && dy.abs() < 16.0)
                        || ((x + y) / 16).is_multiple_of(2) && dist > 30.0
                }
                // Concentric rings
                _ => (dist as u32 / 14).is_multiple_of(2) && dist < 52.0,
            };
            if mark {
                rgb = accent;
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = rgb[0];
            rgba[idx + 1] = rgb[1];
            rgba[idx + 2] = rgb[2];
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba,
        frames: Vec::new(),
    })
}

/// Generates a colorful patterned RGBA image suitable for GIF/category previews.
fn make_patterned_rgba(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3], badge: [u8; 3]) -> Vec<u8> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let r_badge = (w.min(h) as f32) * 0.24;
    for y in 0..h {
        let ty = y as f32 / (h.max(1) - 1).max(1) as f32;
        for x in 0..w {
            let tx = x as f32 / (w.max(1) - 1).max(1) as f32;
            let t = (tx * 0.65 + ty * 0.35).clamp(0.0, 1.0);
            let stripe = if ((x / 16) + (y / 16)) % 2 == 0 {
                14i16
            } else {
                -10i16
            };
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let in_badge = (dx * dx + dy * dy).sqrt() < r_badge;
            let idx = ((y * w + x) * 4) as usize;
            for ch in 0..3 {
                let base = if in_badge {
                    badge[ch] as f32
                } else {
                    c0[ch] as f32 * (1.0 - t) + c1[ch] as f32 * t
                };
                rgba[idx + ch] = (base as i16 + stripe).clamp(0, 255) as u8;
            }
            rgba[idx + 3] = 255;
        }
    }
    rgba
}

fn make_animated_gif(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3], badge: [u8; 3]) -> Arc<DecodedRgba> {
    let rgba = make_patterned_rgba(w, h, c0, c1, badge);
    let frame0 = DecodedFrame {
        rgba: rgba.clone(),
        delay_ms: 90,
    };
    let frame1 = DecodedFrame {
        rgba: rgba.clone(),
        delay_ms: 90,
    };
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba,
        frames: vec![frame0, frame1],
    })
}

fn make_static_gif(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3], badge: [u8; 3]) -> Arc<DecodedRgba> {
    let rgba = make_patterned_rgba(w, h, c0, c1, badge);
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba,
        frames: Vec::new(),
    })
}

#[derive(Clone, Copy)]
enum StickerShape {
    Star5,
    SmileyCircle,
    WideDiamond,
    TallGem,
    Sparkle4,
    SunBurst,
}

struct StickerSpec {
    id: &'static str,
    title: &'static str,
    w: u32,
    h: u32,
    c0: [u8; 3],
    c1: [u8; 3],
    highlight: [u8; 3],
    shape: StickerShape,
}

/// Generates a premultiplied-alpha transparent sticker (`alpha = 0` outside the shape)
/// to verify transparency compositing and aspect-fit scaling in the 3-column sticker grid.
fn make_transparent_sticker(
    w: u32,
    h: u32,
    c0: [u8; 3],
    c1: [u8; 3],
    highlight: [u8; 3],
    shape: StickerShape,
) -> Arc<DecodedRgba> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let rx = (w as f32 * 0.44).max(1.0);
    let ry = (h as f32 * 0.44).max(1.0);

    for y in 0..h {
        for x in 0..w {
            let nx = (x as f32 + 0.5 - cx) / rx;
            let ny = (y as f32 + 0.5 - cy) / ry;
            let r = (nx * nx + ny * ny).sqrt();
            let angle = ny.atan2(nx);

            let (inside, is_detail) = match shape {
                StickerShape::Star5 => {
                    let wave = 0.68 + 0.32 * (angle * 5.0 - std::f32::consts::FRAC_PI_2).cos();
                    (r <= wave, r <= 0.25)
                }
                StickerShape::SmileyCircle => {
                    let eye_l = ((nx + 0.30).powi(2) + (ny + 0.22).powi(2)).sqrt() < 0.11;
                    let eye_r = ((nx - 0.30).powi(2) + (ny + 0.22).powi(2)).sqrt() < 0.11;
                    let smile = ny > 0.08 && (r - 0.52).abs() < 0.075 && nx.abs() < 0.48;
                    (r <= 0.96, eye_l || eye_r || smile)
                }
                StickerShape::WideDiamond => {
                    let d = nx.abs() + ny.abs();
                    (d <= 0.98, d <= 0.42)
                }
                StickerShape::TallGem => {
                    let oct = nx.abs().max(ny.abs()).max((nx.abs() + ny.abs()) * 0.72);
                    (oct <= 0.95, oct <= 0.45 && ny < 0.1)
                }
                StickerShape::Sparkle4 => {
                    let s = nx.abs().powf(0.65) + ny.abs().powf(0.65);
                    (s <= 0.96, r <= 0.26)
                }
                StickerShape::SunBurst => {
                    let rays = 0.76 + 0.22 * (angle * 10.0).cos();
                    (r <= rays, r <= 0.46)
                }
            };

            let idx = ((y * w + x) * 4) as usize;
            if inside {
                let t = ((nx + 1.0) * 0.3 + (ny + 1.0) * 0.2).clamp(0.0, 1.0);
                let rgb = if is_detail {
                    highlight
                } else {
                    [
                        (c0[0] as f32 * (1.0 - t) + c1[0] as f32 * t) as u8,
                        (c0[1] as f32 * (1.0 - t) + c1[1] as f32 * t) as u8,
                        (c0[2] as f32 * (1.0 - t) + c1[2] as f32 * t) as u8,
                    ]
                };
                let a = 255u8;
                rgba[idx] = premul_ch(rgb[0], a);
                rgba[idx + 1] = premul_ch(rgb[1], a);
                rgba[idx + 2] = premul_ch(rgb[2], a);
                rgba[idx + 3] = a;
            }
        }
    }

    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: true,
        rgba,
        frames: Vec::new(),
    })
}

struct Track3Ids {
    me_id: Uuid,
    oleg_id: Uuid,
    alex_id: Uuid,
    alice_id: Uuid,
    dm_oleg_id: Uuid,
    dm_alice_id: Uuid,
    group_id: Uuid,
    gif_att_id: Uuid,
    call_id: Uuid,
}

impl Track3Ids {
    fn fixed() -> Self {
        Self {
            me_id: Uuid::from_u128(0x3001),
            oleg_id: Uuid::from_u128(0x3002),
            alex_id: Uuid::from_u128(0x3003),
            alice_id: Uuid::from_u128(0x3004),
            dm_oleg_id: Uuid::from_u128(0x3101),
            dm_alice_id: Uuid::from_u128(0x3102),
            group_id: Uuid::from_u128(0x3103),
            gif_att_id: Uuid::from_u128(0x3201),
            call_id: Uuid::from_u128(0x3301),
        }
    }
}

fn build_track3_snapshot(ids: &Track3Ids) -> AppStateSnapshot {
    let mut chat_members = HashMap::new();
    let me_member = |role| ChatMemberDto {
        user_id: ids.me_id,
        username: Some("sergey".to_string()),
        display_name: "Сергей".to_string(),
        kind: UserKind::Registered,
        role,
        online: true,
        joined_at: ts(9, 0),
        last_seen_at: Some(ts(20, 15)),
        avatar_hash: Some(AVATAR_HASH_ME.to_string()),
    };
    let oleg_member = ChatMemberDto {
        user_id: ids.oleg_id,
        username: Some("oleg".to_string()),
        display_name: "Олег".to_string(),
        kind: UserKind::Registered,
        role: ChatMemberRole::Member,
        online: true,
        joined_at: ts(9, 5),
        last_seen_at: Some(ts(20, 14)),
        avatar_hash: Some(AVATAR_HASH_OLEG.to_string()),
    };
    let alex_member = ChatMemberDto {
        user_id: ids.alex_id,
        username: Some("alex".to_string()),
        display_name: "Алексей".to_string(),
        kind: UserKind::Registered,
        role: ChatMemberRole::Member,
        online: true,
        joined_at: ts(9, 10),
        last_seen_at: Some(ts(20, 12)),
        avatar_hash: Some(AVATAR_HASH_ALEX.to_string()),
    };
    let alice_member = ChatMemberDto {
        user_id: ids.alice_id,
        username: Some("alice".to_string()),
        display_name: "Алиса".to_string(),
        kind: UserKind::Registered,
        role: ChatMemberRole::Member,
        online: true,
        joined_at: ts(9, 15),
        last_seen_at: Some(ts(20, 10)),
        avatar_hash: Some(AVATAR_HASH_ALICE.to_string()),
    };

    chat_members.insert(
        ids.dm_oleg_id,
        vec![me_member(ChatMemberRole::Member), oleg_member.clone()],
    );
    chat_members.insert(
        ids.dm_alice_id,
        vec![me_member(ChatMemberRole::Member), alice_member.clone()],
    );
    chat_members.insert(
        ids.group_id,
        vec![
            me_member(ChatMemberRole::Owner),
            oleg_member.clone(),
            alex_member.clone(),
            alice_member.clone(),
        ],
    );

    let chats = vec![
        ChatSummaryView {
            id: ids.dm_oleg_id,
            kind: ChatKind::Dm,
            title: "Олег".to_string(),
            raw_title: None,
            peer_user_id: Some(ids.oleg_id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 3,
            last_read_seq: 3,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("GIF: very-long-celebration-dance-party...".to_string()),
            last_message_at: Some(ts(20, 14)),
            active_call_id: None,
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
            last_msg_seq: 5,
            last_read_seq: 4,
            unread_count: 1,
            muted_until: None,
            last_message_preview: Some("Зацени новые стикеры в пикере!".to_string()),
            last_message_at: Some(ts(20, 10)),
            active_call_id: None,
        },
        ChatSummaryView {
            id: ids.group_id,
            kind: ChatKind::Group,
            title: "Команда Rudis".to_string(),
            raw_title: Some("Команда Rudis".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 4,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 18,
            last_read_seq: 18,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Алексей: го созвон через 5 минут".to_string()),
            last_message_at: Some(ts(19, 55)),
            active_call_id: None,
        },
    ];

    let messages = vec![
        MessageDto {
            id: Uuid::from_u128(0x3401),
            chat_id: ids.dm_oleg_id,
            seq: 1,
            sender_id: ids.oleg_id,
            client_msg_id: Uuid::from_u128(0x3501),
            reply_to_id: None,
            body: "Привет! Обновил аватарки и проверил новый пикер гифок и стикеров.".to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts(20, 10),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: Uuid::from_u128(0x3402),
            chat_id: ids.dm_oleg_id,
            seq: 2,
            sender_id: ids.me_id,
            client_msg_id: Uuid::from_u128(0x3502),
            reply_to_id: None,
            body: "Круто, смотри как выглядит гифка в ленте и с ховером:".to_string(),
            attachments: vec![AttachmentDto {
                id: ids.gif_att_id,
                chat_id: ids.dm_oleg_id,
                uploader_id: ids.me_id,
                kind: AttachmentKind::Image,
                original_filename: "very-long-celebration-dance-party-reaction-loop-2026.gif"
                    .to_string(),
                mime_type: "image/gif".to_string(),
                size_bytes: 1_248_576,
                width: Some(498),
                height: Some(281),
                thumbhash: None,
                sha256: Some(SHARED_FAV_SHA256.to_string()),
                source_gif_key: Some("klipy:1".to_string()),
                created_at: ts(20, 14),
            }],
            reactions: vec![],
            created_at: ts(20, 14),
            edited_at: None,
            deleted_at: None,
        },
    ];

    let mut avatar_images = HashMap::new();
    avatar_images.insert(
        (ids.me_id, AVATAR_HASH_ME.to_string()),
        make_user_avatar([245, 110, 65], [190, 45, 135], [255, 232, 130], 0),
    );
    avatar_images.insert(
        (ids.oleg_id, AVATAR_HASH_OLEG.to_string()),
        make_user_avatar([28, 175, 185], [42, 85, 215], [220, 250, 255], 1),
    );
    avatar_images.insert(
        (ids.alex_id, AVATAR_HASH_ALEX.to_string()),
        make_user_avatar([35, 175, 95], [140, 210, 55], [240, 255, 210], 2),
    );
    avatar_images.insert(
        (ids.alice_id, AVATAR_HASH_ALICE.to_string()),
        make_user_avatar([135, 70, 235], [240, 90, 145], [255, 220, 245], 3),
    );

    let chat_gif_decoded =
        make_animated_gif(498, 281, [52, 135, 235], [155, 65, 220], [250, 200, 75]);
    let mut decoded_images = HashMap::new();
    decoded_images.insert(ids.gif_att_id, Arc::clone(&chat_gif_decoded));

    // 6 trending GIFs: 3 ReadyAnimated + 3 ReadyStatic { is_animated: true }
    // (verifying first-frame previews draw immediately without "..." placeholders).
    let gif_items = vec![
        GifItemDto {
            id: "1".to_string(),
            title: "Танцующий кот".to_string(),
            gif_url: "https://media.klipy.example/gif-1.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-1-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
        GifItemDto {
            id: "2".to_string(),
            title: "Запуск ракеты".to_string(),
            gif_url: "https://media.klipy.example/gif-2.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-2-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
        GifItemDto {
            id: "3".to_string(),
            title: "Утренний кофе".to_string(),
            gif_url: "https://media.klipy.example/gif-3.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-3-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
        GifItemDto {
            id: "4".to_string(),
            title: "Аплодисменты".to_string(),
            gif_url: "https://media.klipy.example/gif-4.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-4-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
        GifItemDto {
            id: "5".to_string(),
            title: "Космический кот".to_string(),
            gif_url: "https://media.klipy.example/gif-5.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-5-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
        GifItemDto {
            id: "6".to_string(),
            title: "Победный танец".to_string(),
            gif_url: "https://media.klipy.example/gif-6.gif".to_string(),
            preview_url: "https://media.klipy.example/gif-6-preview.webp".to_string(),
            width: 320,
            height: 200,
        },
    ];

    let mut gif_previews = HashMap::new();
    gif_previews.insert(
        gif_items[0].preview_url.clone(),
        GifPreviewState::ReadyAnimated(make_animated_gif(
            180,
            110,
            [235, 85, 110],
            [250, 175, 70],
            [255, 240, 170],
        )),
    );
    gif_previews.insert(
        gif_items[1].preview_url.clone(),
        GifPreviewState::ReadyStatic {
            first_frame: make_static_gif(180, 110, [55, 185, 145], [55, 120, 235], [210, 250, 240]),
            is_animated: true,
        },
    );
    gif_previews.insert(
        gif_items[2].preview_url.clone(),
        GifPreviewState::ReadyAnimated(make_animated_gif(
            180,
            110,
            [145, 85, 235],
            [230, 80, 175],
            [255, 215, 245],
        )),
    );
    gif_previews.insert(
        gif_items[3].preview_url.clone(),
        GifPreviewState::ReadyStatic {
            first_frame: make_static_gif(180, 110, [225, 145, 55], [135, 70, 50], [255, 225, 150]),
            is_animated: true,
        },
    );
    gif_previews.insert(
        gif_items[4].preview_url.clone(),
        GifPreviewState::ReadyAnimated(make_animated_gif(
            180,
            110,
            [40, 95, 215],
            [25, 195, 215],
            [195, 245, 255],
        )),
    );
    gif_previews.insert(
        gif_items[5].preview_url.clone(),
        GifPreviewState::ReadyStatic {
            first_frame: make_static_gif(180, 110, [65, 190, 90], [220, 200, 55], [245, 255, 190]),
            is_animated: true,
        },
    );

    // Attachment preview key for the duplicated favorite GIF entry.
    gif_previews.insert(
        format!("att:{}", ids.gif_att_id),
        GifPreviewState::ReadyAnimated(chat_gif_decoded),
    );

    // 6 GIF categories with distinct preview images.
    let gif_categories = vec![
        GifCategoryDto {
            name: "Реакции".to_string(),
            query: "reactions".to_string(),
            preview_url: "https://media.klipy.example/cat-reactions.webp".to_string(),
        },
        GifCategoryDto {
            name: "Коты".to_string(),
            query: "cats".to_string(),
            preview_url: "https://media.klipy.example/cat-cats.webp".to_string(),
        },
        GifCategoryDto {
            name: "Смех".to_string(),
            query: "laugh".to_string(),
            preview_url: "https://media.klipy.example/cat-laugh.webp".to_string(),
        },
        GifCategoryDto {
            name: "Любовь".to_string(),
            query: "love".to_string(),
            preview_url: "https://media.klipy.example/cat-love.webp".to_string(),
        },
        GifCategoryDto {
            name: "Танцы".to_string(),
            query: "dance".to_string(),
            preview_url: "https://media.klipy.example/cat-dance.webp".to_string(),
        },
        GifCategoryDto {
            name: "Вау".to_string(),
            query: "wow".to_string(),
            preview_url: "https://media.klipy.example/cat-wow.webp".to_string(),
        },
    ];
    let cat_palettes = [
        ([235u8, 90, 70], [245u8, 165, 55], [255u8, 220, 120]),
        ([55, 165, 225], [105, 90, 235], [205, 230, 255]),
        ([235, 190, 45], [235, 110, 50], [255, 245, 180]),
        ([225, 65, 130], [160, 55, 195], [255, 195, 225]),
        ([45, 195, 145], [40, 135, 225], [190, 250, 230]),
        ([145, 75, 230], [235, 85, 155], [245, 210, 255]),
    ];
    for (cat, (c0, c1, badge)) in gif_categories.iter().zip(cat_palettes) {
        gif_previews.insert(
            cat.preview_url.clone(),
            GifPreviewState::ReadyStatic {
                first_frame: make_static_gif(180, 90, c0, c1, badge),
                is_animated: false,
            },
        );
    }

    // 4 raw favorites where entries 0 ("klipy:1") and 1 ("att:<uuid>") share `content_sha256`.
    // The picker must deduplicate them down to 3 visible cards.
    let gif_favorites = vec![
        FavoriteGifDto {
            gif_key: "klipy:1".to_string(),
            title: "Танцующий кот".to_string(),
            attachment_id: None,
            gif_url: gif_items[0].gif_url.clone(),
            preview_url: gif_items[0].preview_url.clone(),
            width: 320,
            height: 200,
            content_sha256: Some(SHARED_FAV_SHA256.to_string()),
            created_at: ts(20, 14),
        },
        FavoriteGifDto {
            gif_key: format!("att:{}", ids.gif_att_id),
            title: "Танцующий кот (дубль из чата)".to_string(),
            attachment_id: Some(ids.gif_att_id),
            gif_url: String::new(),
            preview_url: String::new(),
            width: 498,
            height: 281,
            content_sha256: Some(SHARED_FAV_SHA256.to_string()),
            created_at: ts(20, 12),
        },
        FavoriteGifDto {
            gif_key: "klipy:2".to_string(),
            title: "Запуск ракеты".to_string(),
            attachment_id: None,
            gif_url: gif_items[1].gif_url.clone(),
            preview_url: gif_items[1].preview_url.clone(),
            width: 320,
            height: 200,
            content_sha256: Some(OTHER_FAV_SHA256_1.to_string()),
            created_at: ts(20, 10),
        },
        FavoriteGifDto {
            gif_key: "klipy:3".to_string(),
            title: "Утренний кофе".to_string(),
            attachment_id: None,
            gif_url: gif_items[2].gif_url.clone(),
            preview_url: gif_items[2].preview_url.clone(),
            width: 320,
            height: 200,
            content_sha256: Some(OTHER_FAV_SHA256_2.to_string()),
            created_at: ts(20, 8),
        },
    ];

    // 6 transparent RGBA stickers (varied aspect ratios to exercise aspect-fit in 3 columns).
    let sticker_specs = [
        StickerSpec {
            id: "stk-star",
            title: "Золотая звезда",
            w: 160,
            h: 160,
            c0: [255, 215, 65],
            c1: [245, 135, 35],
            highlight: [255, 250, 210],
            shape: StickerShape::Star5,
        },
        StickerSpec {
            id: "stk-smile",
            title: "Весёлый смайл",
            w: 160,
            h: 160,
            c0: [255, 105, 135],
            c1: [235, 60, 110],
            highlight: [255, 248, 245],
            shape: StickerShape::SmileyCircle,
        },
        StickerSpec {
            id: "stk-wide",
            title: "Широкий кристалл",
            w: 180,
            h: 110,
            c0: [50, 215, 235],
            c1: [65, 110, 245],
            highlight: [220, 252, 255],
            shape: StickerShape::WideDiamond,
        },
        StickerSpec {
            id: "stk-tall",
            title: "Изумрудный щит",
            w: 110,
            h: 180,
            c0: [60, 220, 125],
            c1: [35, 155, 95],
            highlight: [220, 255, 235],
            shape: StickerShape::TallGem,
        },
        StickerSpec {
            id: "stk-sparkle",
            title: "Искра",
            w: 160,
            h: 160,
            c0: [185, 95, 255],
            c1: [245, 85, 195],
            highlight: [255, 235, 255],
            shape: StickerShape::Sparkle4,
        },
        StickerSpec {
            id: "stk-sun",
            title: "Солнце",
            w: 160,
            h: 160,
            c0: [255, 170, 50],
            c1: [245, 85, 45],
            highlight: [255, 240, 150],
            shape: StickerShape::SunBurst,
        },
    ];

    let mut sticker_items = Vec::with_capacity(sticker_specs.len());
    for spec in sticker_specs {
        let preview_url = format!("https://media.klipy.example/{}-preview.webp", spec.id);
        let sticker_url = format!("https://media.klipy.example/{}.webp", spec.id);
        let decoded =
            make_transparent_sticker(spec.w, spec.h, spec.c0, spec.c1, spec.highlight, spec.shape);
        gif_previews.insert(
            preview_url.clone(),
            GifPreviewState::ReadyStatic {
                first_frame: decoded,
                is_animated: false,
            },
        );
        sticker_items.push(StickerItemDto {
            id: spec.id.to_string(),
            title: spec.title.to_string(),
            sticker_url,
            preview_url,
            width: spec.w,
            height: spec.h,
        });
    }

    let directory_users = vec![
        UserSummaryDto {
            id: ids.oleg_id,
            username: Some("oleg".to_string()),
            display_name: "Олег".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(ts(20, 14)),
            avatar_hash: Some(AVATAR_HASH_OLEG.to_string()),
        },
        UserSummaryDto {
            id: ids.alex_id,
            username: Some("alex".to_string()),
            display_name: "Алексей".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(ts(20, 12)),
            avatar_hash: Some(AVATAR_HASH_ALEX.to_string()),
        },
        UserSummaryDto {
            id: ids.alice_id,
            username: Some("alice".to_string()),
            display_name: "Алиса".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(ts(20, 10)),
            avatar_hash: Some(AVATAR_HASH_ALICE.to_string()),
        },
    ];

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: ids.me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: ts(8, 0),
            last_seen_at: Some(ts(20, 15)),
            avatar_hash: Some(AVATAR_HASH_ME.to_string()),
        }),
        directory_users,
        chats,
        selected_chat_id: Some(ids.dm_oleg_id),
        chat_members,
        messages,
        decoded_images,
        online_user_ids: HashSet::from([ids.me_id, ids.oleg_id, ids.alex_id, ids.alice_id]),
        gif_configured: true,
        gif_loading: false,
        gif_items,
        gif_has_next: true,
        gif_next_page: 2,
        gif_categories,
        gif_categories_loaded: true,
        gif_favorites,
        gif_favorites_loaded: true,
        gif_previews,
        sticker_configured: true,
        sticker_items,
        sticker_has_next: true,
        sticker_next_page: 2,
        avatar_images,
        ..AppStateSnapshot::default()
    }
}

#[test]
fn headless_stage2_picker_profile_scenes_qhd() {
    let out_dir = PathBuf::from("/tmp/rudis-stage2-s3-png");
    std::fs::create_dir_all(&out_dir).expect("create /tmp/rudis-stage2-s3-png");

    let ids = Track3Ids::fixed();
    let base_snap = build_track3_snapshot(&ids);

    // 1. GIF picker -> Trending (mix of ReadyAnimated + ReadyStatic, Powered by KLIPY,
    //    background chat GIF without metadata strip and without hover star).
    let mut app_01 = UiApp::new();
    app_01.apply_snapshot(base_snap.clone());
    let _ = app_01.chat_feed_mut().open_gif_picker(&base_snap);
    app_01.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Trending;
    let path_01 = out_dir.join("01-gif-picker-trending-klipy.png");
    let rgba_01 = render_ui_scene_png(&path_01, WIDTH, HEIGHT, SCALE, &mut app_01)
        .expect("render 01-gif-picker-trending-klipy.png");
    verify_png(&path_01, &rgba_01);
    assert_eq!(app_01.chat_feed().picker.layout.gif_cards.len(), 6);
    assert!(app_01.chat_feed().picker.layout.klipy_footer_rect.is_some());

    // 2. GIF picker -> Categories (2-column grid with decoded previews + white labels + KLIPY).
    let mut app_02 = UiApp::new();
    app_02.apply_snapshot(base_snap.clone());
    let _ = app_02.chat_feed_mut().open_gif_picker(&base_snap);
    app_02.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Categories;
    let path_02 = out_dir.join("02-gif-picker-categories.png");
    let rgba_02 = render_ui_scene_png(&path_02, WIDTH, HEIGHT, SCALE, &mut app_02)
        .expect("render 02-gif-picker-categories.png");
    verify_png(&path_02, &rgba_02);
    assert_eq!(app_02.chat_feed().picker.layout.gif_categories.len(), 6);

    // 3. GIF picker -> Favorites with duplicate `content_sha256` entries (`klipy:1` + `att:<id>`).
    //    UI must deduplicate 4 snapshot entries down to 3 cards.
    let mut app_03 = UiApp::new();
    app_03.apply_snapshot(base_snap.clone());
    let _ = app_03.chat_feed_mut().open_gif_picker(&base_snap);
    app_03.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Favorites;
    let path_03 = out_dir.join("03-gif-picker-favorites-dedup.png");
    let rgba_03 = render_ui_scene_png(&path_03, WIDTH, HEIGHT, SCALE, &mut app_03)
        .expect("render 03-gif-picker-favorites-dedup.png");
    verify_png(&path_03, &rgba_03);
    assert_eq!(
        base_snap.gif_favorites.len(),
        4,
        "snapshot must carry 4 raw favorite entries including a sha256 duplicate"
    );
    assert_eq!(
        app_03.chat_feed().picker.layout.gif_cards.len(),
        3,
        "picker Favorites grid must deduplicate matching content_sha256 to 3 cards"
    );
    let rendered_keys: Vec<&str> = app_03
        .chat_feed()
        .picker
        .layout
        .gif_cards
        .iter()
        .map(|c| c.gif_key.as_str())
        .collect();
    assert_eq!(rendered_keys, vec!["klipy:1", "klipy:2", "klipy:3"]);

    // 4. Sticker picker (3-column grid, transparent RGBA stickers, aspect-fit + KLIPY).
    let mut app_04 = UiApp::new();
    app_04.apply_snapshot(base_snap.clone());
    app_04.chat_feed_mut().emoji_picker = Some(EmojiPickerTarget::Composer);
    let _ = app_04
        .chat_feed_mut()
        .picker
        .prepare_open(PickerTab::Stickers, Some(&base_snap));
    let path_04 = out_dir.join("04-sticker-picker.png");
    let rgba_04 = render_ui_scene_png(&path_04, WIDTH, HEIGHT, SCALE, &mut app_04)
        .expect("render 04-sticker-picker.png");
    verify_png(&path_04, &rgba_04);
    assert_eq!(app_04.chat_feed().picker.layout.sticker_cards.len(), 6);
    assert!(app_04.chat_feed().picker.layout.klipy_footer_rect.is_some());

    // 5. Emoji picker scrolled all the way to the bottom (`Scroll` + `settle_animations`).
    let mut app_05 = UiApp::new();
    app_05.apply_snapshot(base_snap.clone());
    app_05
        .chat_feed_mut()
        .open_emoji_picker(EmojiPickerTarget::Composer);
    let path_05 = out_dir.join("05-emoji-picker-bottom-scroll.png");
    let rgba_05 = render_two_frame_scene_png(&path_05, &mut app_05, |app| {
        let vp = app.chat_feed().picker.layout.scroll_viewport_rect;
        let (sx, sy) = rect_center(vp);
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 100_000.0,
            x_dp: sx,
            y_dp: sy,
        });
        app.settle_animations();
        let max_scroll = app.chat_feed().picker.emoji_scroll.max_scroll_dp();
        let current = app.chat_feed().picker.emoji_scroll.offset_dp(SCALE);
        assert!(
            max_scroll > 20.0,
            "emoji picker must be scrollable, max_scroll={max_scroll}"
        );
        assert!(
            (current - max_scroll).abs() <= 1.0,
            "emoji picker must settle at bottom: current={current}, max={max_scroll}"
        );
    })
    .expect("render 05-emoji-picker-bottom-scroll.png");
    verify_png(&path_05, &rgba_05);

    // 6. Chat with user avatars (feed, DM sidebar, bottom profile bar, DM header),
    //    `show_gif_metadata = true` (bottom metadata strip visible), and cursor hovered
    //    over the GIF card (★ badge visible).
    let mut snap_06 = base_snap.clone();
    snap_06.settings.show_gif_metadata = true;
    let mut app_06 = UiApp::new();
    app_06.apply_snapshot(snap_06);
    let path_06 = out_dir.join("06-chat-gif-hover-and-metadata.png");
    let rgba_06 = render_two_frame_scene_png(&path_06, &mut app_06, |app| {
        let gif_rect = app
            .chat_feed()
            .layout()
            .image_hits
            .iter()
            .find(|(id, _)| *id == ids.gif_att_id)
            .map(|(_, r)| *r)
            .expect("GIF attachment rect in chat feed");
        let (hx, hy) = rect_center(gif_rect);
        let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: hx, y_dp: hy });
    })
    .expect("render 06-chat-gif-hover-and-metadata.png");
    verify_png(&path_06, &rgba_06);

    // 7. Settings -> Profile with 64dp circular user avatar, "Сменить аватар" and "Удалить",
    //    and profile fields below without overlap.
    let mut app_07 = UiApp::new();
    app_07.apply_snapshot(base_snap.clone());
    let _ = app_07
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &base_snap);
    let path_07 = out_dir.join("07-settings-profile-avatar.png");
    let rgba_07 = render_ui_scene_png(&path_07, WIDTH, HEIGHT, SCALE, &mut app_07)
        .expect("render 07-settings-profile-avatar.png");
    verify_png(&path_07, &rgba_07);
    let prof_layout = app_07.settings_modal().layout();
    let av_r = prof_layout
        .profile_avatar_rect
        .expect("profile avatar rect");
    let up_r = prof_layout
        .profile_avatar_upload_rect
        .expect("profile avatar upload rect");
    let del_r = prof_layout
        .profile_avatar_delete_rect
        .expect("profile avatar delete rect");
    let name_r = prof_layout.profile_name_rect.expect("profile name rect");
    assert!((av_r.w - 64.0).abs() <= 1.5 && (av_r.h - 64.0).abs() <= 1.5);
    assert!(
        name_r.y > av_r.bottom() && name_r.y > up_r.bottom() && name_r.y > del_r.bottom(),
        "profile name input must sit below avatar and action buttons"
    );

    // 8. Settings -> Notifications & tray with "Показывать метаданные под GIF" toggle visible.
    let mut snap_08 = base_snap.clone();
    snap_08.settings.show_gif_metadata = true;
    let mut app_08 = UiApp::new();
    app_08.apply_snapshot(snap_08.clone());
    let _ = app_08
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap_08);
    let path_08 = out_dir.join("08-settings-notifications-gif-toggle.png");
    let rgba_08 = render_ui_scene_png(&path_08, WIDTH, HEIGHT, SCALE, &mut app_08)
        .expect("render 08-settings-notifications-gif-toggle.png");
    verify_png(&path_08, &rgba_08);
    assert!(
        app_08
            .settings_modal()
            .layout()
            .toggle_gif_metadata_rect
            .is_some(),
        "NotificationsTray must render the GIF metadata toggle"
    );

    // 9. Active call with non-video participant tiles displaying custom user avatars.
    let mut snap_09 = base_snap.clone();
    snap_09.selected_chat_id = Some(ids.group_id);
    snap_09.active_call = Some(ActiveCallState {
        call_id: ids.call_id,
        chat_id: ids.group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: ts(20, 0),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: ids.oleg_id,
                display_name: "Олег".to_string(),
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: ids.alex_id,
                display_name: "Алексей".to_string(),
                state: CallParticipantState::Joined,
                muted: true,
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: ids.me_id,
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
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });
    let mut app_09 = UiApp::new();
    app_09.apply_snapshot(snap_09);
    let path_09 = out_dir.join("09-call-user-avatars.png");
    let rgba_09 = render_ui_scene_png(&path_09, WIDTH, HEIGHT, SCALE, &mut app_09)
        .expect("render 09-call-user-avatars.png");
    verify_png(&path_09, &rgba_09);

    let bufs = [
        &rgba_01, &rgba_02, &rgba_03, &rgba_04, &rgba_05, &rgba_06, &rgba_07, &rgba_08, &rgba_09,
    ];
    for i in 0..bufs.len() {
        for j in (i + 1)..bufs.len() {
            assert_ne!(bufs[i], bufs[j], "scenes {i} and {j} must differ visually");
        }
    }
}

#[test]
fn sidebar_profile_avatar_click_opens_settings_profile() {
    let ids = Track3Ids::fixed();
    let snap = build_track3_snapshot(&ids);
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    assert!(!app.settings_modal().is_open());
    let profile_rect = app.sidebar().layout().profile_rect;
    assert!(profile_rect.w > 36.0 && profile_rect.h > 24.0);

    // Click directly on the circular user avatar on the left side of the bottom profile bar.
    let av_x = profile_rect.x + 18.0;
    let av_y = profile_rect.y + profile_rect.h * 0.5;
    let _ = click_at(&mut app, av_x, av_y);

    assert!(
        app.settings_modal().is_open(),
        "clicking own avatar in sidebar profile bar must open settings modal"
    );
    assert_eq!(
        app.settings_modal().active_tab(),
        SettingsTab::Profile,
        "clicking own avatar in sidebar profile bar must open Settings -> Profile"
    );
}

#[test]
fn reopening_unconfigured_picker_dispatches_gif_and_sticker_loads() {
    let ids = Track3Ids::fixed();
    let mut snap = build_track3_snapshot(&ids);
    snap.gif_configured = false;
    snap.gif_categories_loaded = true;
    snap.sticker_configured = false;

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    layout_once(&mut app);

    let gif_btn = app.chat_feed().layout().gif_btn_rect;
    let (gx, gy) = rect_center(gif_btn);

    // First open -> close -> second open must STILL retry LoadGifTrending + LoadGifCategories.
    let first_open = click_at(&mut app, gx, gy);
    assert!(
        first_open.contains(&UiAction::Core(CoreCommand::LoadGifTrending)),
        "first open with gif_configured=false must emit LoadGifTrending, got {first_open:?}"
    );
    assert!(
        first_open.contains(&UiAction::Core(CoreCommand::LoadGifCategories)),
        "first open with gif_configured=false must emit LoadGifCategories, got {first_open:?}"
    );
    assert!(app.chat_feed().emoji_picker.is_some());

    // Close picker via GIF button toggle.
    layout_once(&mut app);
    let _ = click_at(&mut app, gx, gy);
    assert!(app.chat_feed().emoji_picker.is_none());

    // Reopen picker -> must re-dispatch LoadGifTrending + LoadGifCategories.
    layout_once(&mut app);
    let reopen_actions = click_at(&mut app, gx, gy);
    assert!(
        reopen_actions.contains(&UiAction::Core(CoreCommand::LoadGifTrending)),
        "reopening picker with gif_configured=false must emit LoadGifTrending: {reopen_actions:?}"
    );
    assert!(
        reopen_actions.contains(&UiAction::Core(CoreCommand::LoadGifCategories)),
        "reopening picker with gif_configured=false must emit LoadGifCategories: \
         {reopen_actions:?}"
    );

    // Switch to Stickers tab with sticker_configured=false -> must emit LoadStickerTrending.
    layout_once(&mut app);
    let stickers_tab = app
        .chat_feed()
        .picker
        .layout
        .tab_stickers_rect
        .expect("stickers top tab rect");
    let (sx, sy) = rect_center(stickers_tab);
    let sticker_actions = click_at(&mut app, sx, sy);
    assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Stickers);
    assert!(
        sticker_actions.contains(&UiAction::Core(CoreCommand::LoadStickerTrending)),
        "Stickers tab with sticker_configured=false must emit LoadStickerTrending: \
         {sticker_actions:?}"
    );
}

#[test]
fn profile_avatar_upload_button_emits_pick_avatar_image() {
    let ids = Track3Ids::fixed();

    // Case 1: existing avatar ("Сменить аватар").
    let snap_with_avatar = build_track3_snapshot(&ids);
    let mut app_with = UiApp::new();
    app_with.apply_snapshot(snap_with_avatar.clone());
    let _ = app_with
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap_with_avatar);
    layout_once(&mut app_with);

    let change_rect = app_with
        .settings_modal()
        .layout()
        .profile_avatar_upload_rect
        .expect("change avatar button rect");
    let (cx, cy) = rect_center(change_rect);
    let change_actions = click_at(&mut app_with, cx, cy);
    assert!(
        change_actions.contains(&UiAction::PickAvatarImage),
        "clicking 'Сменить аватар' must emit UiAction::PickAvatarImage, got {change_actions:?}"
    );

    // Case 2: no avatar ("Загрузить аватар").
    let mut snap_no_avatar = build_track3_snapshot(&ids);
    if let Some(me) = snap_no_avatar.me.as_mut() {
        me.avatar_hash = None;
    }
    let mut app_without = UiApp::new();
    app_without.apply_snapshot(snap_no_avatar.clone());
    let _ = app_without
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap_no_avatar);
    layout_once(&mut app_without);

    let upload_rect = app_without
        .settings_modal()
        .layout()
        .profile_avatar_upload_rect
        .expect("upload avatar button rect");
    assert!(
        app_without
            .settings_modal()
            .layout()
            .profile_avatar_delete_rect
            .is_none(),
        "delete button must be hidden when user has no avatar"
    );
    let (ux, uy) = rect_center(upload_rect);
    let upload_actions = click_at(&mut app_without, ux, uy);
    assert!(
        upload_actions.contains(&UiAction::PickAvatarImage),
        "clicking 'Загрузить аватар' must emit UiAction::PickAvatarImage, got {upload_actions:?}"
    );
}

#[test]
fn profile_avatar_delete_button_emits_delete_my_avatar() {
    let ids = Track3Ids::fixed();
    let snap = build_track3_snapshot(&ids);
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap);
    layout_once(&mut app);

    let delete_rect = app
        .settings_modal()
        .layout()
        .profile_avatar_delete_rect
        .expect("delete avatar button rect");
    let (dx, dy) = rect_center(delete_rect);
    let actions = click_at(&mut app, dx, dy);
    assert!(
        actions.contains(&UiAction::Core(CoreCommand::DeleteMyAvatar)),
        "clicking 'Удалить' in Profile must emit CoreCommand::DeleteMyAvatar, got {actions:?}"
    );
}

#[test]
fn sticker_picker_card_click_sends_sticker_and_closes_picker() {
    let ids = Track3Ids::fixed();
    let snap = build_track3_snapshot(&ids);
    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    app.chat_feed_mut().emoji_picker = Some(EmojiPickerTarget::Composer);
    let _ = app
        .chat_feed_mut()
        .picker
        .prepare_open(PickerTab::Stickers, Some(&snap));
    layout_once(&mut app);

    let first_sticker = app
        .chat_feed()
        .picker
        .layout
        .sticker_cards
        .first()
        .cloned()
        .expect("first sticker card hit");
    let (sx, sy) = rect_center(first_sticker.rect);
    let actions = click_at(&mut app, sx, sy);

    assert!(
        actions.contains(&UiAction::Core(CoreCommand::SendSticker {
            chat_id: ids.dm_oleg_id,
            sticker_url: first_sticker.sticker_url.clone(),
            title: first_sticker.title.clone(),
            reply_to_id: None,
        })),
        "clicking a sticker card must emit CoreCommand::SendSticker, got {actions:?}"
    );
    assert!(
        app.chat_feed().emoji_picker.is_none(),
        "clicking a sticker card must close the picker"
    );
}
