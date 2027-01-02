//! Offscreen EGL renderer and PNG capture harness for Rudis.
//!
//! Wraps [`HeadlessGl`], [`rudis_gl::GlExecutor`], [`rudis_draw::DrawList`],
//! and [`rudis_text`] so any `DrawList` can be rasterized at an arbitrary
//! `(width, height)` into RGBA8 pixels and written to PNG without a windowing
//! system.

pub mod egl;
pub mod layout_audit;
pub mod mobile_harness;
pub mod mobile_scenes;
pub mod stage2_scenes;
pub mod telemetry_scenes;
pub mod update_scenes;
#[cfg(all(test, target_os = "linux"))]
mod win_polish_scenes;

pub use egl::HeadlessGl;
pub use mobile_scenes::{
    MOBILE_ALL_SCENE, MOBILE_LANDSCAPE_HEIGHT, MOBILE_LANDSCAPE_WIDTH, MOBILE_PORTRAIT_HEIGHT,
    MOBILE_PORTRAIT_WIDTH, MOBILE_SCALE, MOBILE_SCENES, export_mobile_scenes, is_mobile_scene,
    mobile_scene_filename, render_mobile_scene_to_png,
};
pub use stage2_scenes::{scene_stage2_picker_start, scene_stage2_picker_update};
pub use telemetry_scenes::{
    sample_call_pipeline_telemetry, scene_call_context_menu_admin, scene_call_context_menu_dm_user,
    scene_call_left_filtered_self_mic, scene_settings_audio_controls,
    scene_settings_metrics_admin_combined, scene_settings_metrics_admin_scrolled,
    scene_settings_metrics_client_live, scene_settings_metrics_empty,
    scene_settings_metrics_filled, scene_settings_notifications_telemetry,
};
pub use update_scenes::{
    SceneFactory, UPDATE_SCENES, scene_update_downloading, scene_update_error,
    scene_update_mandatory, scene_update_manual_action, scene_update_optional,
};

use rudis_core::traits::{MediaDevice, UiVideoFrame, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AuthPhase, CallParticipantView, ChatSummaryView,
    ConnectionQuality, IncomingCallState, WsConnectionState,
};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_gl::GlExecutor;
use rudis_media::DecodedRgba;
use rudis_proto::{
    AdminOverviewDto, AdminSettingsDto, AttachmentDto, AttachmentKind, CallKind,
    CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, ChatKind, ChatMemberDto,
    ChatMemberRole, MessageDto, ReactionDto, ServerInfoDto, UserDto, UserKind, UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{AuthTab, EmojiPickerTarget, SettingsTab, UiApp, Viewport};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

struct ContextPair {
    // Field order: `exec` has no Drop; `gl` releases the EGL context cleanly.
    exec: GlExecutor,
    gl: HeadlessGl,
}

/// Offscreen renderer backed by surfaceless Mesa EGL and [`GlExecutor`].
pub struct HeadlessRenderer {
    inner: Option<ContextPair>,
}

impl HeadlessRenderer {
    /// Creates an offscreen renderer for a `width`x`height` pixel target.
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let gl = HeadlessGl::new(width, height)?;
        let exec = gl.executor()?;
        Ok(Self {
            inner: Some(ContextPair { exec, gl }),
        })
    }

    /// Current render target size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.inner.as_ref().map_or((0, 0), |pair| pair.gl.size())
    }

    /// `GL_VERSION` string of the active headless context.
    pub fn gl_version(&self) -> &str {
        self.inner
            .as_ref()
            .map_or("", |pair| pair.exec.gl_version())
    }

    /// Whether the active headless context is OpenGL ES (`true`) or Desktop GL (`false`).
    pub fn is_embedded(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|pair| pair.exec.is_embedded())
    }

    /// Recreates the EGL pbuffer and GL executor at a new `(width, height)`.
    ///
    /// Callers reusing a [`TextSystem`] across a resize must call
    /// [`TextSystem::reset_atlas`] so glyphs and icons re-upload into the new
    /// GL context.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        // Drop the old context before creating the new one so `Drop`'s
        // `eglMakeCurrent(null)` does not unbind the replacement context.
        self.inner = None;
        let gl = HeadlessGl::new(width, height)?;
        let exec = gl.executor()?;
        self.inner = Some(ContextPair { exec, gl });
        Ok(())
    }

    /// Executes `list` into the offscreen target and reads back top-left origin
    /// RGBA8 pixels (`width * height * 4` bytes).
    ///
    /// Returns an error if `list.viewport()` does not match [`Self::size`].
    pub fn render(&mut self, list: &DrawList) -> Result<Vec<u8>, String> {
        let (w, h) = list.viewport();
        if w == 0 || h == 0 {
            return Err("DrawList viewport must be non-zero".into());
        }
        let Some(pair) = self.inner.as_mut() else {
            return Err("headless renderer has no active GL context".into());
        };
        let (rw, rh) = pair.gl.size();
        if (w, h) != (rw, rh) {
            return Err(format!(
                "DrawList viewport {w}x{h} does not match renderer size {rw}x{rh}; call resize() first"
            ));
        }
        pair.exec.execute(list);
        Ok(pair.exec.read_rgba(w, h))
    }

    /// Executes `list`, reads back RGBA8 pixels, and writes them to `path` as PNG.
    pub fn render_to_png(&mut self, list: &DrawList, path: &Path) -> Result<Vec<u8>, String> {
        let rgba = self.render(list)?;
        let (w, h) = self.size();
        write_png(path, w, h, &rgba)?;
        Ok(rgba)
    }
}

/// Writes an RGBA8 frame (top row first) as PNG, creating parent directories.
pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "PNG image dimensions overflow".to_string())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(format!(
            "invalid RGBA buffer length {} for {width}x{height} image",
            rgba.len()
        ));
    }
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    Ok(())
}

/// Records the Stage 0 Rudis welcome card into `list` via `rudis-ui`.
pub fn build_welcome_card(
    width: u32,
    height: u32,
    scale: f32,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    list: &mut DrawList,
) {
    rudis_ui::draw_welcome_card(width, height, scale, ts, icons, list);
}

/// Renders a [`UiApp`] scene offscreen at `(width, height, scale)` and writes
/// the resulting RGBA8 image to `path` as PNG.
pub fn render_ui_scene_png(
    path: &Path,
    width: u32,
    height: u32,
    scale: f32,
    app: &mut UiApp,
) -> Result<Vec<u8>, String> {
    let mut renderer = HeadlessRenderer::new(width, height)?;
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(scale);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut ts,
        &mut icons,
        Viewport::new(width, height, scale),
    );
    renderer.render_to_png(&list, path)
}

/// Builds the Guest login (`Гость`) scene matching `02-auth-login.png`.
pub fn scene_auth_guest() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.wexy-dev.ru".to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Домашний сервер".to_string(),
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    let auth = app.auth_screen_mut();
    auth.set_tab(AuthTab::Guest);
    auth.server_url.set_value("https://chat.wexy-dev.ru");
    auth.invite_code.set_value("RUDIS-2026-HOME");
    auth.display_name.set_value("Макс");
    auth.display_name.set_focused(true);
    app
}

/// Builds the Login (`Войти`) scene matching `02-auth-login.png`.
pub fn scene_auth_login() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: rudis_core::DEFAULT_SERVER_URL.to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Домашний сервер".to_string(),
            require_invite_code: false,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    let auth = app.auth_screen_mut();
    auth.set_tab(AuthTab::Login);
    auth.server_url.set_value(rudis_core::DEFAULT_SERVER_URL);
    auth.username.set_value("reyan");
    auth.username.set_focused(false);
    auth.password.set_value("super-secret-pw");
    auth.password.set_focused(true);
    app
}

/// Builds the Register (`Регистрация`) auth scene with invite code field visible.
pub fn scene_auth_register() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.wexy-dev.ru".to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Домашний сервер".to_string(),
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    let auth = app.auth_screen_mut();
    auth.set_tab(AuthTab::Register);
    auth.server_url.set_value("https://chat.wexy-dev.ru");
    auth.invite_code.set_value("RUDIS-2026-HOME");
    auth.username.set_value("sergey");
    auth.display_name.set_value("Сергей");
    auth.password.set_value("super-secret-pw");
    app
}

/// Builds the Auth error + keyring warning scene.
pub fn scene_auth_error() -> UiApp {
    let mut app = scene_auth_login();
    let mut snap = app.snapshot().clone();
    snap.auth_error = Some(
        "Неверный логин или пароль. Проверьте введённые данные и повторите попытку.".to_string(),
    );
    snap.secret_store_warning = Some(
        "Системное хранилище секретов недоступно — сессия не сохранится после перезапуска"
            .to_string(),
    );
    app.apply_snapshot(snap);
    app
}

fn chat_scene_base_snapshot(with_messages: bool) -> AppStateSnapshot {
    use chrono::{TimeZone, Utc};

    let t = |h, m| {
        Utc.with_ymd_and_hms(2026, 12, 30, h, m, 0)
            .single()
            .unwrap_or_else(Utc::now)
    };
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let maks_id = Uuid::from_u128(0x04);
    let group_id = Uuid::from_u128(0x10);
    let group2_id = Uuid::from_u128(0x11);
    let dm_oleg_id = Uuid::from_u128(0x20);
    let dm_alex_id = Uuid::from_u128(0x21);

    let mut chat_members = HashMap::new();
    chat_members.insert(
        group_id,
        vec![
            ChatMemberDto {
                user_id: me_id,
                username: Some("sergey".to_string()),
                display_name: "Сергей".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: t(9, 0),
                last_seen_at: Some(t(23, 59)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: oleg_id,
                username: Some("oleg".to_string()),
                display_name: "Олег".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: t(9, 5),
                last_seen_at: Some(t(23, 58)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: alex_id,
                username: Some("alex".to_string()),
                display_name: "Алексей".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: t(9, 10),
                last_seen_at: Some(t(23, 50)),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: maks_id,
                username: None,
                display_name: "Макс".to_string(),
                kind: UserKind::Guest,
                role: ChatMemberRole::Member,
                online: false,
                joined_at: t(10, 0),
                last_seen_at: Some(t(21, 15)),
                avatar_hash: None,
            },
        ],
    );

    let chats = vec![
        ChatSummaryView {
            id: group_id,
            kind: ChatKind::Group,
            title: "Игровая и код".to_string(),
            raw_title: Some("Игровая и код".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 4,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 12,
            last_read_seq: 12,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Олег: кинул билд в чат".to_string()),
            last_message_at: Some(t(23, 58)),
            active_call_id: None,
        },
        ChatSummaryView {
            id: group2_id,
            kind: ChatKind::Group,
            title: "Домашний сервер".to_string(),
            raw_title: Some("Домашний сервер".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 3,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 8,
            last_read_seq: 6,
            unread_count: 2,
            muted_until: None,
            last_message_preview: Some("HAProxy SNI поднят".to_string()),
            last_message_at: Some(t(23, 18)),
            active_call_id: None,
        },
        ChatSummaryView {
            id: dm_oleg_id,
            kind: ChatKind::Dm,
            title: "Олег".to_string(),
            raw_title: None,
            peer_user_id: Some(oleg_id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 5,
            last_read_seq: 4,
            unread_count: 1,
            muted_until: None,
            last_message_preview: Some("Го проверять macOS сборку?".to_string()),
            last_message_at: Some(t(23, 55)),
            active_call_id: None,
        },
        ChatSummaryView {
            id: dm_alex_id,
            kind: ChatKind::Dm,
            title: "Алексей".to_string(),
            raw_title: None,
            peer_user_id: Some(alex_id),
            peer_online: true,
            member_count: 2,
            my_role: Some(ChatMemberRole::Member),
            last_msg_seq: 3,
            last_read_seq: 3,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Ок, жду инвайт-код".to_string()),
            last_message_at: Some(t(21, 40)),
            active_call_id: None,
        },
    ];

    let msg1_id = Uuid::from_u128(0x100);
    let msg2_id = Uuid::from_u128(0x101);
    let msg3_id = Uuid::from_u128(0x102);
    let img_id = Uuid::from_u128(0x200);
    let file_id = Uuid::from_u128(0x201);
    let gif_id = Uuid::from_u128(0x202);

    let messages = if with_messages {
        vec![
            MessageDto {
                id: msg1_id,
                chat_id: group_id,
                seq: 11,
                sender_id: oleg_id,
                client_msg_id: Uuid::from_u128(0x110),
                reply_to_id: None,
                body: "Проверил звук через `TURN/TLS :443` с мобильного интернета — держит стабильно, без обрывов. Скинул скрин и архив логов:".to_string(),
                attachments: vec![
                    AttachmentDto {
                        id: img_id,
                        chat_id: group_id,
                        uploader_id: oleg_id,
                        kind: AttachmentKind::Image,
                        original_filename: "capture.webp".to_string(),
                        mime_type: "image/webp".to_string(),
                        size_bytes: 184 * 1024,
                        width: Some(2560),
                        height: Some(1440),
                        thumbhash: None,
                        sha256: None,
                        source_gif_key: None,
                        created_at: t(23, 58),
                    },
                    AttachmentDto {
                        id: file_id,
                        chat_id: group_id,
                        uploader_id: oleg_id,
                        kind: AttachmentKind::File,
                        original_filename: "macos-smoke-logs.zip".to_string(),
                        mime_type: "application/zip".to_string(),
                        size_bytes: 4_404_019,
                        width: None,
                        height: None,
                        thumbhash: None,
                        sha256: None,
                        source_gif_key: None,
                        created_at: t(23, 58),
                    },
                ],
                reactions: vec![
                    ReactionDto {
                        emoji: "🔥".to_string(),
                        user_ids: vec![me_id, alex_id],
                    },
                    ReactionDto {
                        emoji: "👍".to_string(),
                        user_ids: vec![oleg_id, alex_id, maks_id],
                    },
                ],
                created_at: t(23, 58),
                edited_at: None,
                deleted_at: None,
            },
            MessageDto {
                id: msg2_id,
                chat_id: group_id,
                seq: 12,
                sender_id: me_id,
                client_msg_id: Uuid::from_u128(0x111),
                reply_to_id: Some(msg1_id),
                body: "Отлично! Посмотри заодно конфиг на https://chat.example.com, там в **livekit.yaml** важно убрать диапазон портов:\n```yaml\nrtc:\n  udp_port: 7882\n  tcp_port: 7881\n```".to_string(),
                attachments: vec![],
                reactions: vec![],
                created_at: t(23, 59),
                edited_at: Some(t(23, 59)),
                deleted_at: None,
            },
            MessageDto {
                id: msg3_id,
                chat_id: group_id,
                seq: 13,
                sender_id: me_id,
                client_msg_id: Uuid::from_u128(0x112),
                reply_to_id: None,
                body: "И вот гифка с проверкой переподключения:".to_string(),
                attachments: vec![AttachmentDto {
                    id: gif_id,
                    chat_id: group_id,
                    uploader_id: me_id,
                    kind: AttachmentKind::Image,
                    original_filename: "reconnect-demo.gif".to_string(),
                    mime_type: "image/gif".to_string(),
                    size_bytes: 96 * 1024,
                    width: Some(480),
                    height: Some(270),
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: t(23, 59),
                }],
                reactions: vec![],
                created_at: t(23, 59),
                edited_at: None,
                deleted_at: None,
            },
        ]
    } else {
        vec![]
    };

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(UserDto {
            id: me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: t(8, 0),
            last_seen_at: Some(t(23, 59)),
            avatar_hash: None,
        }),
        chats,
        selected_chat_id: if with_messages { Some(group_id) } else { None },
        chat_members,
        messages,
        online_user_ids: HashSet::from([me_id, oleg_id, alex_id]),
        ..AppStateSnapshot::default()
    }
}

/// Builds the authenticated empty-chat scene (no chat selected).
pub fn scene_chat_empty() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(chat_scene_base_snapshot(false));
    app
}

/// Builds the populated chat scene with Cyrillic text, code block, reply quote,
/// image preview, file card, and emoji reactions.
pub fn scene_chat_filled() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(chat_scene_base_snapshot(true));
    app
}

/// Builds the chat scene with the in-chat search modal open and populated results.
pub fn scene_chat_search() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.search_results = snap.messages.clone();
    app.apply_snapshot(snap);
    app.members_search_mut().open_search();
    app.members_search_mut().search_input.set_value("livekit");
    app
}

/// Builds the chat scene with the 64-emoji vendored picker popover open.
pub fn scene_chat_emoji_picker() -> UiApp {
    let mut app = scene_chat_filled();
    app.chat_feed_mut()
        .open_emoji_picker(EmojiPickerTarget::Composer);
    app
}

/// Builds the chat scene with a visible server/client `status_banner` above the composer.
pub fn scene_chat_status_banner() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.status_banner =
        Some("Не удалось загрузить вложение: превышен лимит размера файла".to_string());
    snap.status_banner_seq = 1;
    app.apply_snapshot(snap);
    app
}

fn synthetic_gif_category_preview(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3]) -> Arc<DecodedRgba> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let w_denom = w.saturating_sub(1).max(1) as f32;
    let h_denom = h.saturating_sub(1).max(1) as f32;
    for y in 0..h {
        let ty = y as f32 / h_denom;
        for x in 0..w {
            let tx = x as f32 / w_denom;
            let t = (tx * 0.65 + ty * 0.35).clamp(0.0, 1.0);
            let stripe = if ((x / 12) + (y / 12)) % 2 == 0 {
                10i16
            } else {
                -8i16
            };
            let idx = ((y * w + x) * 4) as usize;
            for ch in 0..3 {
                let base = c0[ch] as f32 * (1.0 - t) + c1[ch] as f32 * t;
                rgba[idx + ch] = (base as i16 + stripe).clamp(0, 255) as u8;
            }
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

/// Builds the chat scene with the GIF picker open on the Categories sub-tab
/// and 6 populated category cards with synthetic previews.
pub fn scene_chat_gif_picker_categories() -> UiApp {
    use rudis_core::ui_contract::GifPreviewState;
    use rudis_proto::GifCategoryDto;
    use rudis_ui::GifSubTab;

    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.gif_configured = true;
    snap.gif_loading = false;
    snap.gif_categories_loaded = true;
    snap.gif_categories_loading = false;
    snap.gif_categories_error = None;
    snap.gif_favorites_loaded = true;

    let categories = [
        ("Реакции", "reactions", [235u8, 90, 70], [245u8, 165, 55]),
        ("Коты", "cats", [55, 165, 225], [105, 90, 235]),
        ("Смех", "laugh", [235, 190, 45], [235, 110, 50]),
        ("Любовь", "love", [225, 65, 130], [160, 55, 195]),
        ("Танцы", "dance", [45, 195, 145], [40, 135, 225]),
        ("Вау", "wow", [145, 75, 230], [235, 85, 155]),
    ];
    snap.gif_categories = categories
        .iter()
        .map(|(name, query, _, _)| GifCategoryDto {
            name: (*name).to_string(),
            query: (*query).to_string(),
            preview_url: format!("https://media.klipy.example/cat-{query}.webp"),
        })
        .collect();
    for (cat, (_, _, c0, c1)) in snap.gif_categories.iter().zip(categories) {
        snap.gif_previews.insert(
            cat.preview_url.clone(),
            GifPreviewState::ReadyStatic {
                first_frame: synthetic_gif_category_preview(180, 90, c0, c1),
                is_animated: false,
            },
        );
    }

    app.apply_snapshot(snap);
    let ready_snap = app.snapshot().clone();
    let _ = app.chat_feed_mut().open_gif_picker(&ready_snap);
    app.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Categories;
    app
}

fn sample_devices() -> (Vec<MediaDevice>, Vec<MediaDevice>, Vec<MediaDevice>) {
    (
        vec![
            MediaDevice {
                id: "mic-usb".to_string(),
                name: "USB Condenser Microphone (Default)".to_string(),
                is_default: true,
            },
            MediaDevice {
                id: "mic-headset".to_string(),
                name: "HyperX Cloud II Mic".to_string(),
                is_default: false,
            },
        ],
        vec![
            MediaDevice {
                id: "out-hyperx".to_string(),
                name: "HyperX Cloud II Wireless".to_string(),
                is_default: true,
            },
            MediaDevice {
                id: "out-hdmi".to_string(),
                name: "Monitor HDMI Audio".to_string(),
                is_default: false,
            },
        ],
        vec![MediaDevice {
            id: "cam-c920".to_string(),
            name: "Logitech C920 HD Pro (720p @ 30fps)".to_string(),
            is_default: true,
        }],
    )
}

fn synthetic_video_rgba(w: u32, h: u32) -> Arc<[u8]> {
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = (36 + (x * 90 / w.max(1))) as u8;
            let g = (42 + (y * 110 / h.max(1))) as u8;
            let b = (78 + ((x + y) * 70 / (w + h).max(1))) as u8;
            buf.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Arc::from(buf)
}

/// Builds the active call scene with 3 participants, speaking border, video frame,
/// and open 0–200% local volume popover (`01-main-chat-call.png`).
pub fn scene_call_active_grid() -> UiApp {
    use chrono::{TimeZone, Utc};

    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 55, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let group_id = Uuid::from_u128(0x10);
    let (audio_in, audio_out, cams) = sample_devices();
    snap.audio_inputs = audio_in;
    snap.audio_outputs = audio_out;
    snap.cameras = cams;
    snap.connection_quality = ConnectionQuality {
        rtt_ms: Some(14),
        jitter_ms: Some(3),
        loss_pct: 0.0,
        transport: "UDP mux".to_string(),
        ..ConnectionQuality::default()
    };
    snap.active_call = Some(ActiveCallState {
        call_id: Uuid::from_u128(0x900),
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: t,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: oleg_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: true,
                local_volume: 1.3,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(34),
                vad_threshold_db: Some(-40.0),
                mic_gain: Some(1.15),
            },
            CallParticipantView {
                user_id: alex_id,
                display_name: "Алексей".to_string(),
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
                rtt_ms: Some(42),
                vad_threshold_db: Some(-44.0),
                mic_gain: Some(1.0),
            },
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
                rtt_ms: Some(14),
                vad_threshold_db: Some(-38.0),
                mic_gain: Some(1.0),
            },
        ],
    });
    app.apply_snapshot(snap);
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(oleg_id),
        version: 1,
        width: 160,
        height: 90,
        premul_rgba: synthetic_video_rgba(160, 90),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });
    // Open Олег's volume popover anchored near the top-right of the call grid.
    app.call_panel_mut().open_volume_popover(
        oleg_id,
        "Олег".to_string(),
        rudis_draw::Rect::new(1520.0, 220.0, 68.0, 24.0),
    );
    app
}

/// Builds the incoming DM call floating overlay scene.
pub fn scene_call_incoming_dm() -> UiApp {
    use chrono::{TimeZone, Utc};

    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 59, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let (audio_in, audio_out, cams) = sample_devices();
    snap.audio_inputs = audio_in;
    snap.audio_outputs = audio_out;
    snap.cameras = cams;
    snap.incoming_call = Some(IncomingCallState {
        call_id: Uuid::from_u128(0x901),
        chat_id: Uuid::from_u128(0x22),
        caller_id: Uuid::from_u128(0x04),
        caller_name: "Макс".to_string(),
        with_video: false,
        received_at: t,
    });
    app.apply_snapshot(snap);
    app
}

/// Builds the group chat scene with an active joinable group call banner.
pub fn scene_call_group_banner() -> UiApp {
    use chrono::{TimeZone, Utc};

    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 56, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let group_id = Uuid::from_u128(0x10);
    let oleg_id = Uuid::from_u128(0x02);
    let alex_id = Uuid::from_u128(0x03);
    let (audio_in, audio_out, cams) = sample_devices();
    snap.audio_inputs = audio_in;
    snap.audio_outputs = audio_out;
    snap.cameras = cams;
    snap.active_calls_by_chat.insert(
        group_id,
        CallSummaryDto {
            id: Uuid::from_u128(0x902),
            chat_id: group_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: oleg_id,
            started_at: t,
            participants: vec![
                CallParticipantDto {
                    user_id: oleg_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    joined_at: Some(t),
                },
                CallParticipantDto {
                    user_id: alex_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(t),
                },
            ],
        },
    );
    app.apply_snapshot(snap);
    app
}

/// Builds the Settings -> Audio & Video modal scene with Linux PipeWire/PulseAudio devices.
fn linux_audio_devices_snapshot(selected_in: Option<&str>, selected_out: Option<&str>) -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.audio_inputs = vec![
        MediaDevice {
            id: "pulse:source:alsa_input.usb-Blue_Yeti-00.mono-fallback".to_string(),
            name: "Yeti Stereo Microphone Mono".to_string(),
            is_default: true,
        },
        MediaDevice {
            id: "pulse:source:easyeffects_source".to_string(),
            name: "Easy Effects Source".to_string(),
            is_default: false,
        },
        MediaDevice {
            id: "pulse:source:alsa_input.pci-0000_00_1f.3.analog-stereo".to_string(),
            name: "Built-in Audio Analog Stereo".to_string(),
            is_default: false,
        },
    ];
    snap.audio_outputs = vec![
        MediaDevice {
            id: "pulse:sink:alsa_output.pci-0000_01_00.1.hdmi-stereo".to_string(),
            name: "AD104 High Definition Audio Controller Digital Stereo (HDMI) [Mi Monitor]"
                .to_string(),
            is_default: true,
        },
        MediaDevice {
            id: "pulse:sink:easyeffects_sink".to_string(),
            name: "Easy Effects Sink".to_string(),
            is_default: false,
        },
        MediaDevice {
            id: "pulse:sink:alsa_output.usb-HyperX_Cloud-00.analog-stereo".to_string(),
            name: "HyperX Cloud II Analog Stereo".to_string(),
            is_default: false,
        },
    ];
    snap.cameras = vec![MediaDevice {
        id: "cam-0".to_string(),
        name: "HD Pro Webcam C920".to_string(),
        is_default: true,
    }];
    snap.settings.selected_audio_input = selected_in.map(str::to_string);
    snap.settings.selected_audio_output = selected_out.map(str::to_string);
    snap.settings.vad_threshold = -38.0;
    snap.settings.voice_mode = VoiceMode::Vad {
        threshold_db: -38.0,
    };
    snap.local_mic_level = 0.56;
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    app
}

fn open_audio_dropdown_for_scene(app: &mut UiApp, open_output: bool) {
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(1.333);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut ts,
        &mut icons,
        Viewport::new(2560, 1440, 1.333),
    );
    let target = if open_output {
        app.settings_modal().layout().audio_out_rect
    } else {
        app.settings_modal().layout().audio_in_rect
    };
    if let Some(r) = target {
        let cx = r.x + r.w * 0.5;
        let cy = r.y + r.h * 0.5;
        let _ = app.handle_event(rudis_ui::UiInputEvent::MouseButton {
            button: rudis_ui::MouseButtonKind::Left,
            state: rudis_ui::ElementState::Pressed,
            x_dp: cx,
            y_dp: cy,
            modifiers: rudis_ui::Modifiers::default(),
        });
    }
}

/// Settings -> Audio & Video with open input dropdown ("Система" + Linux PipeWire/PulseAudio sources).
pub fn scene_settings_audio_in_dropdown() -> UiApp {
    let mut app = linux_audio_devices_snapshot(None, Some("pulse:sink:easyeffects_sink"));
    open_audio_dropdown_for_scene(&mut app, false);
    app
}

/// Settings -> Audio & Video with open output dropdown ("Система" + long HDMI name + Easy Effects Sink).
pub fn scene_settings_audio_out_dropdown() -> UiApp {
    let mut app = linux_audio_devices_snapshot(
        None,
        Some("pulse:sink:alsa_output.pci-0000_01_00.1.hdmi-stereo"),
    );
    open_audio_dropdown_for_scene(&mut app, true);
    app
}

/// Settings -> Audio & Video with long HDMI output selected and "Система" input selected.
pub fn scene_settings_audio_long_selected() -> UiApp {
    linux_audio_devices_snapshot(
        None,
        Some("pulse:sink:alsa_output.pci-0000_01_00.1.hdmi-stereo"),
    )
}

/// Builds the Settings -> Audio & Video modal scene (`03-settings-admin.png` left).
pub fn scene_settings_audio_video() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let (audio_in, audio_out, cams) = sample_devices();
    snap.audio_inputs = audio_in;
    snap.audio_outputs = audio_out;
    snap.cameras = cams;
    snap.settings.vad_threshold = -38.0;
    snap.settings.voice_mode = VoiceMode::Vad {
        threshold_db: -38.0,
    };
    snap.local_mic_level = 0.56;
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::AudioVideo, &snap);
    app
}

/// Builds the Settings -> Admin modal scene (`03-settings-admin.png` right).
pub fn scene_settings_admin() -> UiApp {
    use chrono::{TimeZone, Utc};

    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 50, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let me_id = Uuid::from_u128(0x01);
    let oleg_id = Uuid::from_u128(0x02);
    let maks_id = Uuid::from_u128(0x04);
    snap.admin_overview = Some(AdminOverviewDto {
        settings: AdminSettingsDto {
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            updated_at: t,
        },
        static_invite_code: "RUDIS-2026-HOME".to_string(),
        total_users: 6,
        active_users: 6,
        online_users: 3,
        active_calls: 1,
        storage_bytes: 412 * 1024 * 1024,
    });
    snap.admin_users = vec![
        UserDto {
            id: me_id,
            username: Some("reyan".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: t,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
        UserDto {
            id: oleg_id,
            username: Some("oleg".to_string()),
            display_name: "Олег".to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: t,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
        UserDto {
            id: maks_id,
            username: None,
            display_name: "Макс".to_string(),
            kind: UserKind::Guest,
            is_admin: false,
            disabled_at: None,
            created_at: t,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
    ];
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Admin, &snap);
    app
}

fn synthetic_decoded_rgba(w: u32, h: u32) -> DecodedRgba {
    let cap = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    let mut rgba = Vec::with_capacity(cap);
    for y in 0..h {
        for x in 0..w {
            let r = (28 + (x * 110 / w.max(1))) as u8;
            let g = (48 + (y * 120 / h.max(1))) as u8;
            let b = (92 + ((x + y) * 80 / (w + h).max(1))) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    DecodedRgba {
        w,
        h,
        has_alpha: false,
        rgba,
        frames: Vec::new(),
    }
}

/// Builds the populated chat scene with an open reply banner and sidebar muted/deafened indicators.
pub fn scene_chat_muted_deafened() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.local_muted = true;
    snap.local_deafened = true;
    app.apply_snapshot(snap);
    app.chat_feed_mut().reply_to = Some(Uuid::from_u128(0x100));
    app
}

/// Builds the chat scene with the full-screen image lightbox open for a 1600x900 (16:9) image.
pub fn scene_chat_lightbox() -> UiApp {
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    let img_id = Uuid::from_u128(0x200);
    for msg in &mut snap.messages {
        for att in &mut msg.attachments {
            if att.id == img_id {
                att.width = Some(1600);
                att.height = Some(900);
            }
        }
    }
    snap.decoded_images
        .insert(img_id, Arc::new(synthetic_decoded_rgba(1600, 900)));
    app.apply_snapshot(snap);
    app.chat_feed_mut().image_viewer_attachment = Some(img_id);
    app
}

/// Builds the Settings -> Profile modal scene.
pub fn scene_settings_profile() -> UiApp {
    let mut app = scene_chat_filled();
    let snap = app.snapshot().clone();
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Profile, &snap);
    app
}

/// Builds the Settings -> Notifications & Tray modal scene.
pub fn scene_settings_notifications() -> UiApp {
    let mut app = scene_chat_filled();
    let snap = app.snapshot().clone();
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::NotificationsTray, &snap);
    app
}

/// Builds the Settings -> Admin modal scene with a 48-character static invite code
/// and a freshly generated one-time invite code.
pub fn scene_settings_admin_long_invite() -> UiApp {
    let mut app = scene_settings_admin();
    let mut snap = app.snapshot().clone();
    if let Some(overview) = snap.admin_overview.as_mut() {
        overview.static_invite_code =
            "RUDIS-2026-HOME-STATIC-INVITE-CODE-48CH-01234567".to_string();
    }
    snap.last_created_invite_plaintext = Some("RUDIS-ONCE-9F4A-7C2E-8B1D-3A6F".to_string());
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Admin, &snap);
    app
}

/// Builds the chat scene with the Create Group modal open and populated directory users.
pub fn scene_create_group_modal() -> UiApp {
    use chrono::{TimeZone, Utc};

    let t = Utc
        .with_ymd_and_hms(2026, 12, 30, 23, 50, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.directory_users = vec![
        UserSummaryDto {
            id: Uuid::from_u128(0x02),
            username: Some("oleg".to_string()),
            display_name: "Олег".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
        UserSummaryDto {
            id: Uuid::from_u128(0x03),
            username: Some("alex".to_string()),
            display_name: "Алексей".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
        UserSummaryDto {
            id: Uuid::from_u128(0x04),
            username: None,
            display_name: "Макс".to_string(),
            kind: UserKind::Guest,
            online: false,
            last_seen_at: Some(t),
            avatar_hash: None,
        },
    ];
    app.apply_snapshot(snap);
    app.members_search_mut().open_create_group();
    app.members_search_mut().title_input.set_value("Команда");
    app
}

/// Builds the Stage 4 Survival chat scene: unloaded GIF with thumbhash + size badge,
/// image with resumable download progress, and file card with download progress.
pub fn scene_stage4_survival_chat() -> UiApp {
    use chrono::{TimeZone, Utc};
    use rudis_core::AttachmentLoadState;
    use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode, NetworkModePreference};

    let mut app = scene_chat_filled();
    let mut snap = app.snapshot().clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    if let Some(chat_id) = snap.selected_chat_id {
        let gif_id = Uuid::from_u128(0x5401);
        let img_prog_id = Uuid::from_u128(0x5402);
        let file_prog_id = Uuid::from_u128(0x5403);
        let t = Utc
            .with_ymd_and_hms(2027, 1, 2, 12, 15, 0)
            .single()
            .unwrap_or_else(Utc::now);

        let rgba = vec![0x66u8; 4 * 4 * 4];
        let thumb = rudis_media::encode_thumbhash(&rgba, 4, 4).ok();

        snap.attachment_states.insert(
            img_prog_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(47),
            },
        );
        snap.attachment_states.insert(
            file_prog_id,
            AttachmentLoadState::Loading {
                progress_pct: Some(65),
            },
        );

        let next_seq = snap
            .messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let peer_id = Uuid::from_u128(0x02);
        snap.messages.push(MessageDto {
            id: Uuid::from_u128(0x5410),
            chat_id,
            seq: next_seq,
            sender_id: peer_id,
            body: "Режим 12–15 КБ/с: загрузка медиа по тапу и докачка файлов".to_string(),
            client_msg_id: Uuid::from_u128(0x5411),
            reply_to_id: None,
            attachments: vec![
                AttachmentDto {
                    id: gif_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::Image,
                    mime_type: "image/gif".to_string(),
                    original_filename: "demo.gif".to_string(),
                    size_bytes: 1_468_006,
                    width: Some(320),
                    height: Some(200),
                    thumbhash: thumb.clone(),
                    sha256: None,
                    source_gif_key: None,
                    created_at: t,
                },
                AttachmentDto {
                    id: img_prog_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::Image,
                    mime_type: "image/webp".to_string(),
                    original_filename: "screenshot.webp".to_string(),
                    size_bytes: 640_000,
                    width: Some(320),
                    height: Some(200),
                    thumbhash: thumb,
                    sha256: None,
                    source_gif_key: None,
                    created_at: t,
                },
                AttachmentDto {
                    id: file_prog_id,
                    chat_id,
                    uploader_id: peer_id,
                    kind: AttachmentKind::File,
                    mime_type: "application/zip".to_string(),
                    original_filename: "logs-2027-01-02.zip".to_string(),
                    size_bytes: 3_250_000,
                    width: None,
                    height: None,
                    thumbhash: None,
                    sha256: None,
                    source_gif_key: None,
                    created_at: t,
                },
            ],
            reactions: vec![],
            created_at: t,
            edited_at: None,
            deleted_at: None,
        });
    }

    app.apply_snapshot(snap);
    app
}

/// Builds the Stage 4 Survival active call scene with `TileScreen` badge and `Звук демки` button.
pub fn scene_stage4_survival_call() -> UiApp {
    use rudis_core::SurvivalVideoStatus;
    use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};

    let mut app = scene_call_active_grid();
    let mut snap = app.snapshot().clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.survival_video_status = SurvivalVideoStatus::TileScreen;
    snap.screen_audio_override = false;
    if let Some(call) = snap.active_call.as_mut() {
        let me_id = snap.me.as_ref().map(|u| u.id);
        if let Some(peer) = call
            .participants
            .iter_mut()
            .find(|p| me_id != Some(p.user_id))
        {
            peer.screen_sharing = true;
            peer.screen_audio_active = true;
            peer.screen_width = 1280;
            peer.screen_height = 720;
            peer.screen_fps = 15;
        }
    }
    app.apply_snapshot(snap);
    app
}

/// Builds the Stage 4 Survival call scene with video paused for voice (`SuspendedForVoice`).
pub fn scene_stage4_survival_video_paused() -> UiApp {
    use rudis_core::SurvivalVideoStatus;
    use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};

    let mut app = scene_call_active_grid();
    let mut snap = app.snapshot().clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.survival_video_status = SurvivalVideoStatus::SuspendedForVoice;
    snap.screen_audio_override = false;
    if let Some(call) = snap.active_call.as_mut() {
        for p in &mut call.participants {
            p.screen_sharing = false;
            p.screen_audio_active = false;
        }
    }
    app.apply_snapshot(snap);
    app
}

/// Builds the Stage 4 Settings -> Network («Сеть») modal scene (admin user, all 7 tabs visible).
pub fn scene_stage4_settings_network() -> UiApp {
    use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};

    let mut app = scene_settings_admin();
    let mut snap = app.snapshot().clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.hw_h264_disabled = true;
    app.apply_snapshot(snap.clone());
    let _ = app
        .settings_modal_mut()
        .open_on_tab(SettingsTab::Network, &snap);
    app
}

/// All named scenes accepted by [`build_named_scene`] and `rudis-headless --scene`.
pub const NAMED_SCENES: &[&str] = &[
    "chat",
    "settings-audio",
    "settings-admin",
    "lightbox",
    "call",
    "auth-guest",
    "auth-login",
    "auth-register",
    "auth-error",
    "chat-empty",
    "chat-filled",
    "chat-search",
    "chat-emoji-picker",
    "call-incoming",
    "call-group-banner",
    "settings-profile",
    "settings-audio-in-dropdown",
    "settings-audio-out-dropdown",
    "settings-audio-long-selected",
    "settings-notifications",
    "settings-notifications-telemetry",
    "settings-metrics-filled",
    "settings-metrics-empty",
    "settings-audio-controls",
    "call-left-filtered-self-mic",
    "call-context-menu-admin",
    "call-context-menu-dm-user",
    "settings-metrics-client-live",
    "settings-metrics-admin-combined",
    "settings-metrics-admin-scrolled",
    "create-group",
    "update-optional",
    "update-mandatory",
    "update-downloading",
    "update-error",
    "update-manual-action",
    "stage2-picker-start",
    "stage2-picker-update",
    "chat-status-banner",
    "chat-gif-picker-categories",
    "stage4-survival-chat",
    "stage4-survival-call",
    "stage4-survival-video-paused",
    "stage4-settings-network",
];

/// Resolves a CLI scene name into a configured [`UiApp`] ready for offscreen rendering.
pub fn build_named_scene(name: &str) -> Result<UiApp, String> {
    match name {
        "chat" => Ok(scene_chat_muted_deafened()),
        "settings-audio" => Ok(scene_settings_audio_video()),
        "settings-admin" => Ok(scene_settings_admin_long_invite()),
        "lightbox" => Ok(scene_chat_lightbox()),
        "call" => Ok(scene_call_active_grid()),
        "auth-guest" => Ok(scene_auth_guest()),
        "auth-login" => Ok(scene_auth_login()),
        "auth-register" => Ok(scene_auth_register()),
        "auth-error" => Ok(scene_auth_error()),
        "chat-empty" => Ok(scene_chat_empty()),
        "chat-filled" => Ok(scene_chat_filled()),
        "chat-search" => Ok(scene_chat_search()),
        "chat-emoji-picker" => Ok(scene_chat_emoji_picker()),
        "call-incoming" => Ok(scene_call_incoming_dm()),
        "call-group-banner" => Ok(scene_call_group_banner()),
        "settings-profile" => Ok(scene_settings_profile()),
        "settings-audio-in-dropdown" => Ok(scene_settings_audio_in_dropdown()),
        "settings-audio-out-dropdown" => Ok(scene_settings_audio_out_dropdown()),
        "settings-audio-long-selected" => Ok(scene_settings_audio_long_selected()),
        "settings-notifications" => Ok(scene_settings_notifications()),
        "settings-notifications-telemetry" => Ok(scene_settings_notifications_telemetry()),
        "settings-metrics-filled" => Ok(scene_settings_metrics_filled()),
        "settings-metrics-empty" => Ok(scene_settings_metrics_empty()),
        "settings-audio-controls" => Ok(scene_settings_audio_controls()),
        "call-left-filtered-self-mic" => Ok(scene_call_left_filtered_self_mic()),
        "call-context-menu-admin" => Ok(scene_call_context_menu_admin()),
        "call-context-menu-dm-user" => Ok(scene_call_context_menu_dm_user()),
        "settings-metrics-client-live" => Ok(scene_settings_metrics_client_live()),
        "settings-metrics-admin-combined" => Ok(scene_settings_metrics_admin_combined()),
        "settings-metrics-admin-scrolled" => Ok(scene_settings_metrics_admin_scrolled()),
        "create-group" => Ok(scene_create_group_modal()),
        "update-optional" => Ok(scene_update_optional()),
        "update-mandatory" => Ok(scene_update_mandatory()),
        "update-downloading" => Ok(scene_update_downloading()),
        "update-error" => Ok(scene_update_error()),
        "update-manual-action" => Ok(scene_update_manual_action()),
        "stage2-picker-start" => Ok(scene_stage2_picker_start()),
        "stage2-picker-update" => Ok(scene_stage2_picker_update()),
        "chat-status-banner" => Ok(scene_chat_status_banner()),
        "chat-gif-picker-categories" => Ok(scene_chat_gif_picker_categories()),
        "stage4-survival-chat" => Ok(scene_stage4_survival_chat()),
        "stage4-survival-call" => Ok(scene_stage4_survival_call()),
        "stage4-survival-video-paused" => Ok(scene_stage4_survival_video_paused()),
        "stage4-settings-network" => Ok(scene_stage4_settings_network()),
        other => Err(format!(
            "unknown scene '{other}'; expected one of: {}",
            NAMED_SCENES.join(", ")
        )),
    }
}

/// Renders the Stage 0 welcome card offscreen and returns RGBA8 pixels.
pub fn render_welcome_card(width: u32, height: u32, scale: f32) -> Result<Vec<u8>, String> {
    let mut renderer = HeadlessRenderer::new(width, height)?;
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(scale);
    let mut list = DrawList::new();
    build_welcome_card(width, height, scale, &mut ts, &mut icons, &mut list);
    renderer.render(&list)
}

/// Renders the Stage 0 welcome card offscreen and writes it to `path` as PNG.
pub fn write_welcome_card_png(
    path: &Path,
    width: u32,
    height: u32,
    scale: f32,
) -> Result<Vec<u8>, String> {
    let rgba = render_welcome_card(width, height, scale)?;
    write_png(path, width, height, &rgba)?;
    Ok(rgba)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rudis_draw::{Rect, TextureId, palette};
    use std::collections::HashSet;

    #[test]
    fn smoke_render_png() {
        let path = std::env::temp_dir().join("rudis-stage0-smoke.png");
        let (w, h, scale) = (960, 540, 2.0);
        let rgba = write_welcome_card_png(&path, w, h, scale).expect("render welcome card PNG");
        assert_eq!(rgba.len(), (w * h * 4) as usize);

        // Pixels must be non-black and non-uniform (bg, surface, accent, text, icons).
        let mut distinct = HashSet::new();
        let mut bright_pixels = 0usize;
        for px in rgba.as_chunks::<4>().0 {
            if distinct.len() < 32 {
                distinct.insert([px[0], px[1], px[2]]);
            }
            if px[0] > 180 || px[1] > 180 || px[2] > 180 {
                bright_pixels += 1;
            }
        }
        assert!(
            distinct.len() >= 8,
            "expected rich multi-colour render, found only {} distinct RGB values",
            distinct.len()
        );
        assert!(
            bright_pixels > 500,
            "expected bright text/icon pixels, found {bright_pixels}"
        );

        // Verify the file on disk is a valid RGBA8 PNG matching the rendered buffer.
        let file = std::fs::File::open(&path).expect("open written PNG");
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().expect("decode PNG header");
        let info = reader.info();
        assert_eq!(info.width, w);
        assert_eq!(info.height, h);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        let mut decoded = vec![0u8; reader.output_buffer_size().expect("png output buffer size")];
        let out = reader.next_frame(&mut decoded).expect("decode PNG frame");
        assert_eq!(&decoded[..out.buffer_size()], rgba.as_slice());
    }

    #[test]
    fn solid_and_rounded_rect_pixels() {
        let (w, h) = (64, 64);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        assert_eq!(renderer.size(), (w, h));
        assert!(
            renderer.gl_version().contains("OpenGL ES 3"),
            "expected GLES 3 context, got {}",
            renderer.gl_version()
        );
        assert!(renderer.is_embedded());

        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.rounded_rect(Rect::new(8.0, 8.0, 48.0, 48.0), [12.0; 4], palette::ACCENT);
        let rgba = renderer.render(&list).expect("render");
        let px = |x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 1);
        assert!(near(px(32, 32), palette::ACCENT.to_rgba8()));
        assert!(near(px(2, 2), palette::BG.to_rgba8()));
        // Corner of the rounded rect is background due to 12px radius.
        assert!(near(px(8, 8), palette::BG.to_rgba8()));
    }

    #[test]
    fn texture_sub_image_update_same_size() {
        let (w, h) = (32, 32);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        let tex = TextureId(7);
        let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
        let uv = [0.0, 0.0, 1.0, 1.0];
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 2);

        // Initial upload (tex_image_2d): 4x4 solid red.
        let red_pixels = [255u8, 0, 0, 255].repeat(4 * 4);
        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &red_pixels);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba1 = renderer.render(&list).expect("render initial texture");
        let i = ((16 * w + 16) * 4) as usize;
        assert!(
            near(
                [rgba1[i], rgba1[i + 1], rgba1[i + 2], rgba1[i + 3]],
                [255, 0, 0, 255]
            ),
            "expected red pixel, got {:?}",
            &rgba1[i..i + 4]
        );

        // Same-size update (tex_sub_image_2d hot path): 4x4 solid green.
        let green_pixels = [0u8, 255, 0, 255].repeat(4 * 4);
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &green_pixels);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba2 = renderer.render(&list).expect("render updated texture");
        assert!(
            near(
                [rgba2[i], rgba2[i + 1], rgba2[i + 2], rgba2[i + 3]],
                [0, 255, 0, 255]
            ),
            "expected green pixel after sub-image update, got {:?}",
            &rgba2[i..i + 4]
        );
    }

    #[test]
    fn texture_reallocate_on_resize() {
        let (w, h) = (32, 32);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        let tex = TextureId(9);
        let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
        let uv = [0.0, 0.0, 1.0, 1.0];
        let px = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 2);

        // Initial 2x2 solid red texture.
        let red_2x2 = [255u8, 0, 0, 255].repeat(2 * 2);
        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 2, 2, &red_2x2);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba1 = renderer.render(&list).expect("render 2x2 texture");
        assert!(near(px(&rgba1, 16, 16), [255, 0, 0, 255]));

        // Resize to 4x4: left half blue, right half yellow.
        let mut split_4x4 = Vec::with_capacity(4 * 4 * 4);
        for _y in 0..4 {
            for x in 0..4 {
                if x < 2 {
                    split_4x4.extend_from_slice(&[0, 0, 255, 255]);
                } else {
                    split_4x4.extend_from_slice(&[255, 255, 0, 255]);
                }
            }
        }
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &split_4x4);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba2 = renderer.render(&list).expect("render resized 4x4 texture");
        assert!(
            near(px(&rgba2, 4, 16), [0, 0, 255, 255]),
            "expected blue on left half after resize, got {:?}",
            px(&rgba2, 4, 16)
        );
        assert!(
            near(px(&rgba2, 28, 16), [255, 255, 0, 255]),
            "expected yellow on right half after resize, got {:?}",
            px(&rgba2, 28, 16)
        );

        // Follow-up same-size 4x4 update (proves cached dimensions updated to 4x4).
        let cyan_4x4 = [0u8, 255, 255, 255].repeat(4 * 4);
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &cyan_4x4);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba3 = renderer
            .render(&list)
            .expect("render post-resize sub-image update");
        assert!(near(px(&rgba3, 4, 16), [0, 255, 255, 255]));
        assert!(near(px(&rgba3, 28, 16), [0, 255, 255, 255]));
    }

    #[test]
    fn headless_render_auth_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-task15-scenes");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 3] = [
            ("auth-guest.png", scene_auth_guest()),
            ("auth-login.png", scene_auth_login()),
            ("auth-error.png", scene_auth_error()),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        // Each auth scene must produce visibly distinct pixels.
        assert_ne!(rendered_buffers[0], rendered_buffers[1]);
        assert_ne!(rendered_buffers[1], rendered_buffers[2]);
        assert_ne!(rendered_buffers[0], rendered_buffers[2]);
    }

    #[test]
    fn headless_render_chat_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-task16-scenes");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 4] = [
            ("chat-empty.png", scene_chat_empty()),
            ("chat-filled-cyrillic-code-media.png", scene_chat_filled()),
            ("chat-search-modal.png", scene_chat_search()),
            ("chat-emoji-picker.png", scene_chat_emoji_picker()),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        // All 4 chat scenes must produce visibly distinct frames.
        for i in 0..rendered_buffers.len() {
            for j in (i + 1)..rendered_buffers.len() {
                assert_ne!(
                    rendered_buffers[i], rendered_buffers[j],
                    "chat scenes {i} and {j} must be visually distinct"
                );
            }
        }
    }

    #[test]
    fn headless_render_call_and_settings_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-task17-scenes");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 5] = [
            ("call-active-grid-volume.png", scene_call_active_grid()),
            ("call-incoming-dm.png", scene_call_incoming_dm()),
            ("call-group-banner.png", scene_call_group_banner()),
            ("settings-audio-video.png", scene_settings_audio_video()),
            ("settings-admin.png", scene_settings_admin()),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        // All 5 call & settings scenes must produce visibly distinct frames.
        for i in 0..rendered_buffers.len() {
            for j in (i + 1)..rendered_buffers.len() {
                assert_ne!(
                    rendered_buffers[i], rendered_buffers[j],
                    "call/settings scenes {i} and {j} must be visually distinct"
                );
            }
        }
    }

    fn make_headless_text_and_icons() -> (TextSystem, IconRasterizer) {
        let ts = TextSystem::new(
            Box::new(SystemFallbackFonts::headless()),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        );
        let icons = IconRasterizer::new(1.333);
        (ts, icons)
    }

    #[test]
    fn composer_top_border_matches_profile_bar_line() {
        use rudis_ui::{PROFILE_BAR_HEIGHT_DP, Viewport, round_px, snap_dp};

        assert_eq!(PROFILE_BAR_HEIGHT_DP, 52.0);
        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();

        let mut app = scene_chat_filled();
        app.chat_feed_mut().composer.set_value("");
        app.chat_feed_mut().reply_to = None;
        app.chat_feed_mut().editing_message_id = None;
        app.chat_feed_mut().local_error = None;
        app.render(&mut list, &mut ts, &mut icons, vp);

        let sidebar_panel = app.sidebar().layout().panel_rect;
        let profile_bar_y = snap_dp(sidebar_panel.bottom() - PROFILE_BAR_HEIGHT_DP, vp.scale);
        let composer_rect = app.chat_feed().layout().composer_rect;
        assert_eq!(
            round_px(composer_rect.y, vp.scale),
            round_px(profile_bar_y, vp.scale),
            "single-line composer top border must align pixel-for-pixel with left profile bar"
        );
        assert!(
            (composer_rect.h - PROFILE_BAR_HEIGHT_DP).abs() <= 1.0,
            "single-line composer height should match 52dp, got {}",
            composer_rect.h
        );

        // Multiline content grows composer upward without clipping.
        app.chat_feed_mut()
            .composer
            .set_value("Первая строка\nВторая строка\nТретья строка");
        app.render(&mut list, &mut ts, &mut icons, vp);
        let multi_rect = app.chat_feed().layout().composer_rect;
        assert!(
            multi_rect.h > PROFILE_BAR_HEIGHT_DP + 20.0,
            "multiline composer should grow upward, got h={}",
            multi_rect.h
        );
        assert!(
            multi_rect.y < composer_rect.y,
            "multiline composer should expand upward"
        );
    }

    #[test]
    fn left_sidebar_drag_resize_clamps_and_persists_settings() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, SIDEBAR_MAX_W, SIDEBAR_MIN_W, UiAction,
            UiCursor, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.render(&mut list, &mut ts, &mut icons, vp);

        let initial_x = app.sidebar().layout().panel_rect.right();
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: initial_x,
            y_dp: 300.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: initial_x,
            y_dp: 300.0,
            modifiers: Modifiers::default(),
        });

        // Clamp to min width.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: 80.0,
            y_dp: 300.0,
        });
        assert_eq!(app.sidebar_width_dp(), SIDEBAR_MIN_W);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        // Clamp to max width.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: 700.0,
            y_dp: 300.0,
        });
        assert_eq!(app.sidebar_width_dp(), SIDEBAR_MAX_W);

        // Drag to 360dp and release -> emits UpdateClientSettings.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: 360.0,
            y_dp: 300.0,
        });
        let actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: 360.0,
            y_dp: 300.0,
            modifiers: Modifiers::default(),
        });
        let updated = actions.iter().find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s),
            _ => None,
        });
        let settings = updated.expect("expected UpdateClientSettings on left divider release");
        assert_eq!(settings.sidebar_width_dp, Some(360.0));

        app.render(&mut list, &mut ts, &mut icons, vp);
        assert!((app.sidebar().layout().panel_rect.w - 360.0).abs() <= 1.0);
    }

    #[test]
    fn right_members_drag_resize_clamps_and_persists_settings() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, MEMBERS_MAX_W, MEMBERS_MIN_W, Modifiers, MouseButtonKind, UiAction,
            UiCursor, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let vw = vp.width_dp();
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.members_search_mut().panel_open = true;
        app.render(&mut list, &mut ts, &mut icons, vp);

        let initial_x = app.members_search().panel_layout().panel_rect.x;
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: initial_x,
            y_dp: 300.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: initial_x,
            y_dp: 300.0,
            modifiers: Modifiers::default(),
        });

        // Clamp to min width.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: vw - 80.0,
            y_dp: 300.0,
        });
        assert_eq!(app.members_width_dp(), MEMBERS_MIN_W);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        // Clamp to max width.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: vw - 600.0,
            y_dp: 300.0,
        });
        assert_eq!(app.members_width_dp(), MEMBERS_MAX_W);

        // Drag to 310dp and release -> emits UpdateClientSettings.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: vw - 310.0,
            y_dp: 300.0,
        });
        let actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: vw - 310.0,
            y_dp: 300.0,
            modifiers: Modifiers::default(),
        });
        let updated = actions.iter().find_map(|a| match a {
            UiAction::Core(CoreCommand::UpdateClientSettings(s)) => Some(s),
            _ => None,
        });
        let settings = updated.expect("expected UpdateClientSettings on right divider release");
        assert_eq!(settings.members_width_dp, Some(310.0));

        app.render(&mut list, &mut ts, &mut icons, vp);
        assert!((app.members_search().panel_layout().panel_rect.w - 310.0).abs() <= 1.0);
    }

    #[test]
    fn resize_divider_cursor_ew_resize_on_hover_and_drag() {
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, UiCursor, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.members_search_mut().panel_open = true;
        app.render(&mut list, &mut ts, &mut icons, vp);

        let left_border = app.sidebar().layout().panel_rect.right();
        let right_border = app.members_search().panel_layout().panel_rect.x;

        // Away from dividers -> not EwResize.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: left_border + 50.0,
            y_dp: 200.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_ne!(app.desired_cursor(), UiCursor::EwResize);

        // Within ±4dp of left divider -> EwResize.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: left_border - 3.0,
            y_dp: 200.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        // Within ±4dp of right divider -> EwResize.
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: right_border + 3.0,
            y_dp: 200.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);

        // During drag -> stays EwResize even when moving quickly.
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: right_border,
            y_dp: 200.0,
            modifiers: Modifiers::default(),
        });
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: right_border - 40.0,
            y_dp: 200.0,
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::EwResize);
    }

    fn make_colored_gif_decoded(w: u32, h: u32, c0: [u8; 3], c1: [u8; 3]) -> Arc<DecodedRgba> {
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let ty = y as f32 / (h.max(1) - 1).max(1) as f32;
            for x in 0..w {
                let tx = x as f32 / (w.max(1) - 1).max(1) as f32;
                let t = (tx * 0.6 + ty * 0.4).clamp(0.0, 1.0);
                let idx = ((y * w + x) * 4) as usize;
                let stripe = if ((x / 12) + (y / 12)) % 2 == 0 {
                    12i16
                } else {
                    -8i16
                };
                for ch in 0..3 {
                    let base = c0[ch] as f32 * (1.0 - t) + c1[ch] as f32 * t;
                    rgba[idx + ch] = (base as i16 + stripe).clamp(0, 255) as u8;
                }
                rgba[idx + 3] = 255;
            }
        }
        let frame0 = rudis_media::DecodedFrame {
            rgba: rgba.clone(),
            delay_ms: 100,
        };
        let frame1 = rudis_media::DecodedFrame {
            rgba: rgba.clone(),
            delay_ms: 100,
        };
        Arc::new(DecodedRgba {
            w,
            h,
            has_alpha: false,
            rgba,
            frames: vec![frame0, frame1],
        })
    }

    fn populate_test_gif_catalog(app: &mut UiApp) {
        use rudis_core::ui_contract::GifPreviewState;
        use rudis_proto::{FavoriteGifDto, GifItemDto};

        let mut snap = app.snapshot().clone();
        snap.gif_configured = true;
        snap.gif_loading = false;
        snap.gif_favorites_loaded = true;
        let items = vec![
            GifItemDto {
                id: "klipy-cat".to_string(),
                title: "Dancing Cat".to_string(),
                gif_url: "https://media.klipy.example/cat.gif".to_string(),
                preview_url: "https://media.klipy.example/cat-preview.gif".to_string(),
                width: 320,
                height: 200,
            },
            GifItemDto {
                id: "klipy-party".to_string(),
                title: "Party Parrot".to_string(),
                gif_url: "https://media.klipy.example/party.gif".to_string(),
                preview_url: "https://media.klipy.example/party-preview.gif".to_string(),
                width: 320,
                height: 200,
            },
            GifItemDto {
                id: "klipy-rocket".to_string(),
                title: "Rocket Launch".to_string(),
                gif_url: "https://media.klipy.example/rocket.gif".to_string(),
                preview_url: "https://media.klipy.example/rocket-preview.gif".to_string(),
                width: 320,
                height: 200,
            },
            GifItemDto {
                id: "klipy-coffee".to_string(),
                title: "Morning Coffee".to_string(),
                gif_url: "https://media.klipy.example/coffee.gif".to_string(),
                preview_url: "https://media.klipy.example/coffee-preview.gif".to_string(),
                width: 320,
                height: 200,
            },
        ];
        snap.gif_previews.insert(
            items[0].preview_url.clone(),
            GifPreviewState::ReadyAnimated(make_colored_gif_decoded(
                160,
                100,
                [235, 95, 115],
                [250, 175, 80],
            )),
        );
        snap.gif_previews.insert(
            items[1].preview_url.clone(),
            GifPreviewState::ReadyAnimated(make_colored_gif_decoded(
                160,
                100,
                [72, 185, 145],
                [65, 130, 235],
            )),
        );
        snap.gif_previews.insert(
            items[2].preview_url.clone(),
            GifPreviewState::ReadyAnimated(make_colored_gif_decoded(
                160,
                100,
                [135, 92, 235],
                [225, 85, 175],
            )),
        );
        snap.gif_previews.insert(
            items[3].preview_url.clone(),
            GifPreviewState::ReadyAnimated(make_colored_gif_decoded(
                160,
                100,
                [215, 145, 70],
                [115, 75, 55],
            )),
        );
        snap.gif_favorites = vec![FavoriteGifDto {
            gif_key: "klipy:klipy-cat".to_string(),
            title: "Dancing Cat".to_string(),
            attachment_id: None,
            gif_url: items[0].gif_url.clone(),
            preview_url: items[0].preview_url.clone(),
            width: 320,
            height: 200,
            content_sha256: None,
            created_at: chrono::Utc::now(),
        }];
        snap.gif_items = items;
        app.apply_snapshot(snap);
    }

    #[test]
    fn gif_button_opens_picker_and_requests_trending_and_favorites() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, PickerTab, UiAction, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.render(&mut list, &mut ts, &mut icons, vp);

        let gif_btn = app.chat_feed().layout().gif_btn_rect;
        assert!(gif_btn.w >= 33.0 && gif_btn.h >= 33.0);

        let actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: gif_btn.x + gif_btn.w * 0.5,
            y_dp: gif_btn.y + gif_btn.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert_eq!(
            app.chat_feed().emoji_picker,
            Some(EmojiPickerTarget::Composer)
        );
        assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Gifs);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadGifTrending))),
            "opening GIF picker should dispatch LoadGifTrending"
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::LoadGifFavorites))),
            "opening GIF picker should dispatch LoadGifFavorites"
        );

        // Clicking GIF button again closes the picker.
        app.render(&mut list, &mut ts, &mut icons, vp);
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: gif_btn.x + gif_btn.w * 0.5,
            y_dp: gif_btn.y + gif_btn.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert!(app.chat_feed().emoji_picker.is_none());
    }

    #[test]
    fn picker_switches_tabs_and_gif_subtabs() {
        use rudis_ui::{
            ElementState, GifSubTab, Modifiers, MouseButtonKind, PickerTab, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        populate_test_gif_catalog(&mut app);
        app.render(&mut list, &mut ts, &mut icons, vp);

        let gif_btn = app.chat_feed().layout().gif_btn_rect;
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: gif_btn.x + 10.0,
            y_dp: gif_btn.y + 10.0,
            modifiers: Modifiers::default(),
        });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Gifs);
        assert_eq!(app.chat_feed().picker.gif_sub_tab, GifSubTab::Trending);

        // Switch GIF subtab: Trending -> Favorites.
        let fav_tab = app
            .chat_feed()
            .picker
            .layout
            .subtab_favorites_rect
            .expect("favorites subtab rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: fav_tab.x + 10.0,
            y_dp: fav_tab.y + 10.0,
            modifiers: Modifiers::default(),
        });
        assert_eq!(app.chat_feed().picker.gif_sub_tab, GifSubTab::Favorites);

        // Switch back: Favorites -> Trending.
        let trend_tab = app
            .chat_feed()
            .picker
            .layout
            .subtab_trending_rect
            .expect("trending subtab rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: trend_tab.x + 10.0,
            y_dp: trend_tab.y + 10.0,
            modifiers: Modifiers::default(),
        });
        assert_eq!(app.chat_feed().picker.gif_sub_tab, GifSubTab::Trending);

        // Switch top tab: Gifs -> Emojis -> Gifs.
        let emoji_tab = app
            .chat_feed()
            .picker
            .layout
            .tab_emojis_rect
            .expect("emojis top tab rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: emoji_tab.x + 20.0,
            y_dp: emoji_tab.y + 15.0,
            modifiers: Modifiers::default(),
        });
        assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Emojis);

        app.render(&mut list, &mut ts, &mut icons, vp);
        let gifs_tab = app
            .chat_feed()
            .picker
            .layout
            .tab_gifs_rect
            .expect("gifs top tab rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: gifs_tab.x + 20.0,
            y_dp: gifs_tab.y + 15.0,
            modifiers: Modifiers::default(),
        });
        assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Gifs);
    }

    #[test]
    fn gif_picker_card_click_sends_gif_and_star_toggles_favorite() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, UiAction, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        populate_test_gif_catalog(&mut app);
        let snap = app.snapshot().clone();
        let _ = app.chat_feed_mut().open_gif_picker(&snap);
        app.render(&mut list, &mut ts, &mut icons, vp);

        let second = app
            .chat_feed()
            .picker
            .layout
            .gif_cards
            .get(1)
            .cloned()
            .expect("second GIF card");

        // Click star -> ToggleFavoriteGif, does NOT send GIF, picker stays open.
        let star_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: second.star_rect.x + second.star_rect.w * 0.5,
            y_dp: second.star_rect.y + second.star_rect.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert!(
            star_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::ToggleFavoriteGif { gif_key, .. })
                    if gif_key == "klipy:klipy-party"
            )),
            "clicking star must emit ToggleFavoriteGif, got {star_actions:?}"
        );
        assert!(
            !star_actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::SendGif { .. }))),
            "clicking star must NOT send GIF"
        );
        assert!(app.chat_feed().emoji_picker.is_some());

        // Click card body -> SendGif and closes picker.
        let send_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: second.rect.x + 20.0,
            y_dp: second.rect.y + second.rect.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert!(
            send_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::SendGif { gif_url: Some(u), .. })
                    if u == "https://media.klipy.example/party.gif"
            )),
            "clicking GIF card must emit SendGif, got {send_actions:?}"
        );
        assert!(app.chat_feed().emoji_picker.is_none());
    }

    #[test]
    fn chat_gif_attachment_star_toggles_favorite_without_opening_lightbox() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, UiAction, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.render(&mut list, &mut ts, &mut icons, vp);

        let gif_star = app
            .chat_feed()
            .layout()
            .gif_star_hits
            .first()
            .cloned()
            .expect("GIF attachment star hit in chat feed");
        let actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: gif_star.rect.x + gif_star.rect.w * 0.5,
            y_dp: gif_star.rect.y + gif_star.rect.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert!(
            actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::ToggleFavoriteGif {
                    gif_key,
                    attachment_id: Some(att_id),
                    ..
                }) if gif_key == &format!("att:{att_id}") && *att_id == gif_star.attachment_id
            )),
            "clicking ★ on chat GIF must emit ToggleFavoriteGif, got {actions:?}"
        );
        assert!(
            app.chat_feed().image_viewer_attachment.is_none(),
            "clicking ★ on chat GIF must NOT open image lightbox"
        );
    }

    #[test]
    fn emoji_picker_russian_search_and_recent_emojis_update() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, Modifiers, MouseButtonKind, UiAction, UiInputEvent, Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.chat_feed_mut()
            .open_emoji_picker(EmojiPickerTarget::Composer);
        app.render(&mut list, &mut ts, &mut icons, vp);

        // Focus search input and type Russian query "огонь".
        let sr = app
            .chat_feed()
            .picker
            .layout
            .search_input_rect
            .expect("picker search rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: sr.x + 10.0,
            y_dp: sr.y + 10.0,
            modifiers: Modifiers::default(),
        });
        let _ = app.handle_event(UiInputEvent::Text("огонь".to_string()));
        app.render(&mut list, &mut ts, &mut icons, vp);

        let cells = &app.chat_feed().layout().emoji_cells;
        assert!(
            cells.iter().any(|(e, _)| *e == "🔥"),
            "Russian search 'огонь' must match 🔥"
        );
        assert!(
            !cells.iter().any(|(e, _)| *e == "😀"),
            "Russian search 'огонь' must filter out unrelated emojis"
        );

        let (_, fire_rect) = cells
            .iter()
            .copied()
            .find(|(e, _)| *e == "🔥")
            .expect("🔥 cell");
        let actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: fire_rect.x + fire_rect.w * 0.5,
            y_dp: fire_rect.y + fire_rect.h * 0.5,
            modifiers: Modifiers::default(),
        });
        assert!(app.chat_feed().composer.value().contains('🔥'));
        assert!(
            actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::UpdateClientSettings(s))
                    if s.recent_emojis.first().map(String::as_str) == Some("🔥")
            )),
            "picking emoji must update recent_emojis via UpdateClientSettings, got {actions:?}"
        );
    }

    #[test]
    fn render_ui_panels_and_gif_picker_qhd() {
        use rudis_core::ui_contract::GifPreviewState;
        use rudis_proto::FavoriteGifDto;
        use rudis_ui::{GifSubTab, UiInputEvent};

        let out_dir = std::path::PathBuf::from("/tmp/rudis-ui-panels-gif-png");
        std::fs::create_dir_all(&out_dir).expect("create PNG output dir");
        let (w, h, scale) = (2560u32, 1440u32, 1.333f32);
        let vp = Viewport::new(w, h, scale);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();

        // 1. Default compact 52dp composer aligned with left profile bar.
        let mut app1 = scene_chat_filled();
        app1.chat_feed_mut().composer.set_value("");
        app1.members_search_mut().panel_open = true;

        // 2. Resized panels (~360dp left, ~195dp right) with divider hover highlight.
        let mut app2 = scene_chat_filled();
        app2.members_search_mut().panel_open = true;
        let mut snap2 = app2.snapshot().clone();
        snap2.settings.sidebar_width_dp = Some(360.0);
        snap2.settings.members_width_dp = Some(195.0);
        app2.apply_snapshot(snap2);
        app2.render(&mut list, &mut ts, &mut icons, vp);
        let left_div_x = app2.sidebar().layout().panel_rect.right();
        let _ = app2.handle_event(UiInputEvent::MouseMove {
            x_dp: left_div_x,
            y_dp: 360.0,
        });

        // 3. Open GIF picker on Trending with colored decoded GIFs + stars (one favorited).
        let mut app3 = scene_chat_filled();
        app3.members_search_mut().panel_open = true;
        populate_test_gif_catalog(&mut app3);
        let snap3 = app3.snapshot().clone();
        let _ = app3.chat_feed_mut().open_gif_picker(&snap3);

        // 4. Open GIF picker on Favorites + chat GIF attachment with gold ★.
        let mut app4 = scene_chat_filled();
        app4.members_search_mut().panel_open = true;
        populate_test_gif_catalog(&mut app4);
        let gif_att_id = Uuid::from_u128(0x202);
        let chat_gif_decoded = make_colored_gif_decoded(320, 180, [52, 145, 235], [140, 85, 240]);
        let mut snap4 = app4.snapshot().clone();
        snap4
            .decoded_images
            .insert(gif_att_id, Arc::clone(&chat_gif_decoded));
        let att_key = format!("att:{gif_att_id}");
        snap4.gif_previews.insert(
            att_key.clone(),
            GifPreviewState::ReadyAnimated(chat_gif_decoded),
        );
        snap4.gif_favorites.push(FavoriteGifDto {
            gif_key: att_key,
            title: "reconnect-demo.gif".to_string(),
            attachment_id: Some(gif_att_id),
            gif_url: String::new(),
            preview_url: String::new(),
            width: 480,
            height: 270,
            content_sha256: None,
            created_at: chrono::Utc::now(),
        });
        app4.apply_snapshot(snap4);
        let snap4_ready = app4.snapshot().clone();
        let _ = app4.chat_feed_mut().open_gif_picker(&snap4_ready);
        app4.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Favorites;

        // 5. Open Emoji picker with "Часто используемые", categories, and search bar.
        let mut app5 = scene_chat_filled();
        app5.members_search_mut().panel_open = true;
        let mut snap5 = app5.snapshot().clone();
        snap5.settings.recent_emojis = vec![
            "🔥".to_string(),
            "👍".to_string(),
            "😂".to_string(),
            "❤️".to_string(),
            "🚀".to_string(),
            "🎉".to_string(),
        ];
        app5.apply_snapshot(snap5);
        app5.chat_feed_mut()
            .open_emoji_picker(EmojiPickerTarget::Composer);

        let scenes: [(&str, UiApp); 5] = [
            ("01-default-compact-composer.png", app1),
            ("02-resized-panels-hover.png", app2),
            ("03-gif-picker-trending.png", app3),
            ("04-gif-picker-favorites-and-chat-star.png", app4),
            ("05-emoji-picker-recent.png", app5),
        ];

        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);
            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );
        }
    }

    #[test]
    fn gif_favorites_search_stays_local_without_network_command() {
        use rudis_core::ui_contract::CoreCommand;
        use rudis_ui::{
            ElementState, GifSubTab, KeyCode, Modifiers, MouseButtonKind, UiAction, UiInputEvent,
            Viewport,
        };

        let vp = Viewport::new(2560, 1440, 1.333);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        populate_test_gif_catalog(&mut app);
        let snap = app.snapshot().clone();
        let _ = app.chat_feed_mut().open_gif_picker(&snap);
        app.chat_feed_mut().picker.gif_sub_tab = GifSubTab::Favorites;
        app.render(&mut list, &mut ts, &mut icons, vp);

        let sr = app
            .chat_feed()
            .picker
            .layout
            .search_input_rect
            .expect("picker search rect");
        let _ = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: sr.x + 10.0,
            y_dp: sr.y + 10.0,
            modifiers: Modifiers::default(),
        });
        let text_actions = app.handle_event(UiInputEvent::Text("cat".to_string()));
        assert!(
            app.chat_feed().picker.pending_gif_search_at.is_none(),
            "typing on Favorites must not arm debounced network SearchGifs"
        );
        let enter_actions = app.handle_event(UiInputEvent::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::default(),
            physical_key: None,
        });
        let _ = app.tick_animations(0.5);
        let drained = app.drain_pending_commands();
        assert!(
            !text_actions
                .iter()
                .chain(enter_actions.iter())
                .any(|a| matches!(a, UiAction::Core(CoreCommand::SearchGifs { .. }))),
            "Favorites search must not emit SearchGifs via actions"
        );
        assert!(
            !drained
                .iter()
                .any(|c| matches!(c, CoreCommand::SearchGifs { .. })),
            "Favorites search must not emit SearchGifs via pending_commands"
        );
    }

    #[test]
    fn narrow_viewport_center_column_stays_within_window_bounds() {
        use rudis_ui::Viewport;

        let vp = Viewport::new(400, 720, 1.0);
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        let mut app = scene_chat_filled();
        app.members_search_mut().panel_open = true;
        app.render(&mut list, &mut ts, &mut icons, vp);

        let sidebar_rect = app.sidebar().layout().panel_rect;
        let composer_rect = app.chat_feed().layout().composer_rect;
        assert!(
            sidebar_rect.right() <= 400.0 + 0.5,
            "sidebar right {} exceeds 400dp viewport",
            sidebar_rect.right()
        );
        assert!(
            composer_rect.right() <= 400.0 + 0.5,
            "composer right {} exceeds 400dp viewport",
            composer_rect.right()
        );
    }

    #[test]
    fn headless_render_telemetry_settings_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-telemetry-ui");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 3] = [
            (
                "settings-notifications-telemetry.png",
                scene_settings_notifications_telemetry(),
            ),
            (
                "settings-metrics-filled.png",
                scene_settings_metrics_filled(),
            ),
            ("settings-metrics-empty.png", scene_settings_metrics_empty()),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        assert_ne!(rendered_buffers[0], rendered_buffers[1]);
        assert_ne!(rendered_buffers[1], rendered_buffers[2]);
        assert_ne!(rendered_buffers[0], rendered_buffers[2]);
    }

    #[test]
    fn headless_render_linux_audio_settings_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-linux-audio-ui");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 3] = [
            (
                "01-settings-audio-in-dropdown.png",
                scene_settings_audio_in_dropdown(),
            ),
            (
                "02-settings-audio-out-dropdown.png",
                scene_settings_audio_out_dropdown(),
            ),
            (
                "03-settings-audio-long-selected.png",
                scene_settings_audio_long_selected(),
            ),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        assert_ne!(rendered_buffers[0], rendered_buffers[1]);
        assert_ne!(rendered_buffers[1], rendered_buffers[2]);
        assert_ne!(rendered_buffers[0], rendered_buffers[2]);

        // Verify clicking "Система" (row 0) in open output dropdown emits audio_out: None.
        let mut app = scene_settings_audio_out_dropdown();
        let (mut ts, mut icons) = make_headless_text_and_icons();
        let mut list = DrawList::new();
        app.render(&mut list, &mut ts, &mut icons, Viewport::new(w, h, scale));
        let first_item = app.settings_modal().layout().dropdown_items[0].clone();
        assert_eq!(first_item.1, None, "first row must be Система (None)");
        let cx = first_item.2.x + first_item.2.w * 0.5;
        let cy = first_item.2.y + first_item.2.h * 0.5;
        let actions = app.handle_event(rudis_ui::UiInputEvent::MouseButton {
            button: rudis_ui::MouseButtonKind::Left,
            state: rudis_ui::ElementState::Pressed,
            x_dp: cx,
            y_dp: cy,
            modifiers: rudis_ui::Modifiers::default(),
        });
        assert!(
            actions.contains(&rudis_ui::UiAction::Core(
                rudis_core::CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: None,
                    camera: None,
                }
            )),
            "expected SelectDevices with audio_out: None, got {actions:?}"
        );
    }

    #[test]
    fn headless_stage4_scenes_render_valid_2560x1440_pngs_and_pass_layout_audit() {
        let w = 2560u32;
        let h = 1440u32;
        let scale = 1.333f32;
        let vp = Viewport::new(w, h, scale);
        let out_dir = std::env::temp_dir().join("rudis-stage4-scenes");
        std::fs::create_dir_all(&out_dir).expect("create stage4 scenes dir");

        let scene_names = [
            "stage4-survival-chat",
            "stage4-survival-call",
            "stage4-survival-video-paused",
            "stage4-settings-network",
        ];

        for name in scene_names {
            let mut app = build_named_scene(name).unwrap_or_else(|e| panic!("scene {name}: {e}"));
            let path = out_dir.join(format!("{name}.png"));
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {name}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize, "{name} rgba len");

            let meta = std::fs::metadata(&path).expect("PNG metadata");
            assert!(meta.len() > 10_000, "{name} PNG too small: {}", meta.len());
            let file = std::fs::File::open(&path).expect("open PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{name} width");
            assert_eq!(info.height, h, "{name} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);

            // Run layout audit on the rendered DrawList.
            let (mut ts, mut icons) = make_headless_text_and_icons();
            let mut list = DrawList::new();
            app.render(&mut list, &mut ts, &mut icons, vp);
            let mut violations = Vec::new();
            layout_audit::audit_draw_list(name, vp, &list, &mut violations);
            assert!(
                violations.is_empty(),
                "{name} failed layout audit with {} violation(s): {violations:#?}",
                violations.len()
            );

            if name == "stage4-settings-network" {
                let layout = app.settings_modal().layout();
                assert_eq!(
                    layout.nav_tabs.len(),
                    7,
                    "admin settings must display all 7 tabs including Network"
                );
                for pair in layout.nav_tabs.windows(2) {
                    assert!(
                        pair[0].1.bottom() <= pair[1].1.y,
                        "settings nav tabs overlap: {:?} vs {:?}",
                        pair[0],
                        pair[1]
                    );
                    assert!(pair[1].1.bottom() <= layout.card_rect.bottom());
                }
            }
        }
    }
}
