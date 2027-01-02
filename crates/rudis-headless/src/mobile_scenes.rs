//! Stage 3 mobile headless UI scenes (`824×1830 @ 2.0`, `1830×824 @ 2.0`),
//! batch PNG export (`--scene mobile-all --out-dir <dir>`), EGL `GpuLost`
//! pixel-exact recovery verification, and 0 FPS / 120 Hz `OverScroller` tests.

use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use rudis_core::traits::{UiVideoFrame, VideoSlot};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AttachmentLoadState, CallParticipantView,
    SurvivalVideoStatus,
};
use rudis_draw::{DrawList, TextureIds};
use rudis_media::encode_thumbhash;
use rudis_proto::{
    AttachmentDto, AttachmentKind, CallKind, CallParticipantState, CallStatus,
    EffectiveNetworkMode, MessageDto, NetworkModePreference,
};
use rudis_text::{BitmapEmojiRaster, SystemFallbackFonts, TextSystem};
use rudis_ui::mobile::{
    ImeFieldId, MobileFrameCtx, MobileInsets, MobileOrientation, MobileUi, PickerTab, ScreenId,
};
use rudis_ui::{AuthTab, AvatarTextureCache, VideoTexturePool};
use uuid::Uuid;

use crate::mobile_harness::{
    ALEX_USER_ID, GROUP_CALL_ID, GROUP_CHAT_ID, ME_USER_ID, MobileHarnessClient, OLEG_USER_ID,
    sample_i420_video_frame,
};
use crate::{HeadlessRenderer, write_png};

/// Portrait mobile resolution (`412×915 dp @ 2.0`).
pub const MOBILE_PORTRAIT_WIDTH: u32 = 824;
pub const MOBILE_PORTRAIT_HEIGHT: u32 = 1830;
/// Landscape mobile resolution (`915×412 dp @ 2.0`).
pub const MOBILE_LANDSCAPE_WIDTH: u32 = 1830;
pub const MOBILE_LANDSCAPE_HEIGHT: u32 = 824;
pub const MOBILE_SCALE: f32 = 2.0;

/// Special batch scene name that renders all 8 mobile scenes into `--out-dir`.
pub const MOBILE_ALL_SCENE: &str = "mobile-all";

/// All individual mobile scene names and their output PNG filenames.
pub const MOBILE_SCENES: &[(&str, &str)] = &[
    ("mobile-auth", "mobile_auth.png"),
    ("mobile-chats-o1", "mobile_chats_o1.png"),
    ("mobile-chat", "mobile_chat.png"),
    ("mobile-picker", "mobile_picker.png"),
    ("mobile-call-live", "mobile_call_live.png"),
    ("mobile-call-landscape", "mobile_call_landscape.png"),
    ("mobile-settings", "mobile_settings.png"),
    ("mobile-gpu-lost", "mobile_gpu_lost.png"),
    (
        "mobile-stage4-survival-chat",
        "mobile_stage4_survival_chat.png",
    ),
    (
        "mobile-stage4-survival-call",
        "mobile_stage4_survival_call.png",
    ),
    (
        "mobile-stage4-settings-network",
        "mobile_stage4_settings_network.png",
    ),
];

const DEFAULT_INSETS: MobileInsets = MobileInsets::new(64, 48, 0);

/// Result of rendering a single mobile scene offscreen.
pub struct RenderedMobileScene {
    pub scene_name: &'static str,
    pub filename: &'static str,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Returns `true` if `name` is a registered mobile scene or `mobile-all`.
#[must_use]
pub fn is_mobile_scene(name: &str) -> bool {
    name == MOBILE_ALL_SCENE || MOBILE_SCENES.iter().any(|(scene, _)| *scene == name)
}

/// Returns the default PNG filename for an individual mobile scene.
#[must_use]
pub fn mobile_scene_filename(name: &str) -> Option<&'static str> {
    MOBILE_SCENES
        .iter()
        .find(|(scene, _)| *scene == name)
        .map(|(_, file)| *file)
}

fn new_headless_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn attach_live_call_state(base: &AppStateSnapshot) -> AppStateSnapshot {
    let mut snap = base.clone();
    let started_at = Utc::now() - Duration::seconds(42);
    snap.connection_quality.rtt_ms = Some(24);
    snap.call_pipeline_telemetry.network_rtt_ms = Some(24);
    snap.active_call = Some(ActiveCallState {
        call_id: GROUP_CALL_ID,
        chat_id: GROUP_CHAT_ID,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at,
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: true,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: ME_USER_ID,
                display_name: "Сергей".to_owned(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(18),
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: OLEG_USER_ID,
                display_name: "Олег".to_owned(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: true,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(24),
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: ALEX_USER_ID,
                display_name: "Алексей".to_owned(),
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
                rtt_ms: Some(31),
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });
    snap
}

fn live_call_video_frames(version: u64) -> Vec<UiVideoFrame> {
    vec![
        sample_i420_video_frame(VideoSlot::Remote(OLEG_USER_ID), version, 640, 360),
        sample_i420_video_frame(VideoSlot::LocalPreview, version, 320, 180),
    ]
}

struct MobileRenderEnv {
    renderer: HeadlessRenderer,
    text: TextSystem,
    avatars: AvatarTextureCache,
    videos: VideoTexturePool,
}

impl MobileRenderEnv {
    fn new(width: u32, height: u32) -> Result<Self, String> {
        Ok(Self {
            renderer: HeadlessRenderer::new(width, height)?,
            text: new_headless_text_system(),
            avatars: AvatarTextureCache::new(),
            videos: VideoTexturePool::new(),
        })
    }

    fn render_frame(
        &mut self,
        ui: &mut MobileUi,
        snapshot: &AppStateSnapshot,
        video_frames: &[UiVideoFrame],
        frame_time_nanos: u64,
    ) -> Result<(Vec<u8>, rudis_ui::mobile::MobileOutput), String> {
        let viewport_px = self.renderer.size();
        let mut list = DrawList::new();
        let out = ui.frame(MobileFrameCtx {
            snapshot,
            video_frames,
            list: &mut list,
            text: &mut self.text,
            avatars: &mut self.avatars,
            videos: &mut self.videos,
            viewport_px,
            scale: MOBILE_SCALE,
            frame_time_nanos,
        });
        let rgba = self.renderer.render(&list)?;
        Ok((rgba, out))
    }
}

struct PreparedMobileSnapshots {
    auth: AppStateSnapshot,
    synced: AppStateSnapshot,
    chat_media: AppStateSnapshot,
    live_call: AppStateSnapshot,
    base_url: String,
}

impl PreparedMobileSnapshots {
    fn from_real_runtime() -> Result<Self, String> {
        let client = MobileHarnessClient::start()?;
        let base_url = client.base_url().to_owned();
        let auth = client.probe_server_info()?;
        let synced = client.login_and_sync()?;
        let chat_media = client.load_group_chat_with_media()?;
        let live_call = attach_live_call_state(&chat_media);
        Ok(Self {
            auth,
            synced,
            chat_media,
            live_call,
            base_url,
        })
    }
}

fn render_scene_auth(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    ui.auth_mut().set_tab(AuthTab::Login);
    ui.on_ime_text(ImeFieldId::AuthServerUrl, snaps.base_url.clone());
    ui.on_ime_text(ImeFieldId::AuthUsername, "sergey".to_owned());
    ui.on_ime_text(ImeFieldId::AuthPassword, "stage3-secret".to_owned());
    let (rgba, _) = env.render_frame(&mut ui, &snaps.auth, &[], 10_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-auth",
        filename: "mobile_auth.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_chats_o1(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    // Use chat_media snapshot so avatars are decoded while active calls remain in synced/chat_media.
    let mut snap = snaps.chat_media.clone();
    snap.active_calls_by_chat = snaps.synced.active_calls_by_chat.clone();
    let (rgba, _) = env.render_frame(&mut ui, &snap, &[], 20_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-chats-o1",
        filename: "mobile_chats_o1.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_chat(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    // First frame syncs Auth -> Chats, then push Chat screen.
    let _ = env.render_frame(&mut ui, &snaps.chat_media, &[], 30_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));
    let (rgba, _) = env.render_frame(&mut ui, &snaps.chat_media, &[], 40_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-chat",
        filename: "mobile_chat.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_picker(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    let _ = env.render_frame(&mut ui, &snaps.chat_media, &[], 50_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));
    ui.picker_mut().open_composer(PickerTab::Emoji);
    ui.ime_mut().set_picker_open(true);
    let (rgba, _) = env.render_frame(&mut ui, &snaps.chat_media, &[], 60_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-picker",
        filename: "mobile_picker.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_call_live(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    let _ = env.render_frame(&mut ui, &snaps.live_call, &[], 70_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Call);
    let frames = live_call_video_frames(7);
    let (rgba, _) = env.render_frame(&mut ui, &snaps.live_call, &frames, 80_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-call-live",
        filename: "mobile_call_live.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_call_landscape(
    snaps: &PreparedMobileSnapshots,
) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_LANDSCAPE_WIDTH, MOBILE_LANDSCAPE_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(MobileInsets::new(0, 24, 0));
    let mut landscape_snap = snaps.live_call.clone();
    if let Some(call) = landscape_snap.active_call.as_mut()
        && let Some(oleg) = call
            .participants
            .iter_mut()
            .find(|p| p.user_id == OLEG_USER_ID)
    {
        oleg.screen_sharing = true;
    }
    let _ = env.render_frame(&mut ui, &landscape_snap, &[], 90_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    let frames = vec![
        sample_i420_video_frame(VideoSlot::RemoteScreen(OLEG_USER_ID), 9, 1280, 720),
        sample_i420_video_frame(VideoSlot::LocalPreview, 9, 320, 180),
    ];
    let (rgba, out) = env.render_frame(&mut ui, &landscape_snap, &frames, 100_000_000)?;
    if out.orientation != MobileOrientation::LandscapeAllowed {
        return Err(format!(
            "expected LandscapeAllowed in mobile-call-landscape, got {:?}",
            out.orientation
        ));
    }
    Ok(RenderedMobileScene {
        scene_name: "mobile-call-landscape",
        filename: "mobile_call_landscape.png",
        width: MOBILE_LANDSCAPE_WIDTH,
        height: MOBILE_LANDSCAPE_HEIGHT,
        rgba,
    })
}

fn render_scene_settings(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);
    let _ = env.render_frame(&mut ui, &snaps.chat_media, &[], 110_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Settings);
    let (rgba, _) = env.render_frame(&mut ui, &snaps.chat_media, &[], 120_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-settings",
        filename: "mobile_settings.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_stage4_survival_chat(
    snaps: &PreparedMobileSnapshots,
) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);

    let mut snap = snaps.chat_media.clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.decoded_images.clear();

    // Synthesize a warm gradient thumbhash placeholder (16x16 premultiplied RGBA).
    let mut thumb_rgba = vec![0u8; 16 * 16 * 4];
    for y in 0..16_usize {
        for x in 0..16_usize {
            let idx = (y * 16 + x) * 4;
            thumb_rgba[idx] = (60 + x * 10) as u8;
            thumb_rgba[idx + 1] = (90 + y * 8) as u8;
            thumb_rgba[idx + 2] = 170;
            thumb_rgba[idx + 3] = 255;
        }
    }
    let thumbhash = encode_thumbhash(&thumb_rgba, 16, 16).ok();

    let next_seq = snap
        .messages
        .iter()
        .filter(|m| m.chat_id == GROUP_CHAT_ID)
        .map(|m| m.seq)
        .max()
        .unwrap_or(10)
        + 1;
    let gif_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0004_0001);
    let loading_img_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0004_0002);
    let file_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0004_0003);
    let now = Utc::now();

    snap.messages.push(MessageDto {
        id: Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0004_0101),
        chat_id: GROUP_CHAT_ID,
        seq: next_seq,
        sender_id: OLEG_USER_ID,
        body: "Режим 12–15 КБ/с: медиа грузятся по тапу".to_owned(),
        client_msg_id: Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0004_0201),
        reply_to_id: None,
        created_at: now - Duration::seconds(20),
        edited_at: None,
        deleted_at: None,
        attachments: vec![
            AttachmentDto {
                id: gif_id,
                chat_id: GROUP_CHAT_ID,
                uploader_id: OLEG_USER_ID,
                kind: AttachmentKind::Image,
                original_filename: "demo.gif".to_owned(),
                mime_type: "image/gif".to_owned(),
                size_bytes: 1_468_006,
                width: Some(320),
                height: Some(200),
                thumbhash: thumbhash.clone(),
                sha256: None,
                source_gif_key: Some("klipy:demo".to_owned()),
                created_at: now - Duration::seconds(20),
            },
            AttachmentDto {
                id: loading_img_id,
                chat_id: GROUP_CHAT_ID,
                uploader_id: OLEG_USER_ID,
                kind: AttachmentKind::Image,
                original_filename: "screen.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 512_000,
                width: Some(320),
                height: Some(180),
                thumbhash,
                sha256: None,
                source_gif_key: None,
                created_at: now - Duration::seconds(18),
            },
            AttachmentDto {
                id: file_id,
                chat_id: GROUP_CHAT_ID,
                uploader_id: OLEG_USER_ID,
                kind: AttachmentKind::File,
                original_filename: "logs-stage4.tar.zst".to_owned(),
                mime_type: "application/zstd".to_owned(),
                size_bytes: 2_048_000,
                width: None,
                height: None,
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: now - Duration::seconds(16),
            },
        ],
        reactions: Vec::new(),
    });
    snap.attachment_states.insert(
        loading_img_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(64),
        },
    );
    snap.attachment_states.insert(
        file_id,
        AttachmentLoadState::Loading {
            progress_pct: Some(38),
        },
    );
    snap.revision = snap.revision.saturating_add(1);

    let _ = env.render_frame(&mut ui, &snap, &[], 130_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));
    let (rgba, _) = env.render_frame(&mut ui, &snap, &[], 140_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-stage4-survival-chat",
        filename: "mobile_stage4_survival_chat.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_stage4_survival_call(
    snaps: &PreparedMobileSnapshots,
) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);

    let mut snap = snaps.live_call.clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;
    snap.survival_video_status = SurvivalVideoStatus::TileScreen;
    snap.screen_audio_override = false;
    if let Some(call) = snap.active_call.as_mut()
        && let Some(oleg) = call
            .participants
            .iter_mut()
            .find(|p| p.user_id == OLEG_USER_ID)
    {
        oleg.screen_sharing = true;
    }

    let _ = env.render_frame(&mut ui, &snap, &[], 150_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Call);
    let frames = vec![
        sample_i420_video_frame(VideoSlot::RemoteScreen(OLEG_USER_ID), 11, 1280, 720),
        sample_i420_video_frame(VideoSlot::LocalPreview, 11, 320, 180),
    ];
    let (rgba, _) = env.render_frame(&mut ui, &snap, &frames, 160_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-stage4-survival-call",
        filename: "mobile_stage4_survival_call.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

fn render_scene_stage4_settings_network(
    snaps: &PreparedMobileSnapshots,
) -> Result<RenderedMobileScene, String> {
    let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
    let mut ui = MobileUi::new();
    ui.on_insets(DEFAULT_INSETS);

    let mut snap = snaps.chat_media.clone();
    snap.network_mode_pref = NetworkModePreference::LowBandwidth;
    snap.effective_network_mode = EffectiveNetworkMode::Survival;

    let _ = env.render_frame(&mut ui, &snap, &[], 170_000_000)?;
    ui.stack_mut().push_screen(ScreenId::Settings);
    let (rgba, _) = env.render_frame(&mut ui, &snap, &[], 180_000_000)?;
    Ok(RenderedMobileScene {
        scene_name: "mobile-stage4-settings-network",
        filename: "mobile_stage4_settings_network.png",
        width: MOBILE_PORTRAIT_WIDTH,
        height: MOBILE_PORTRAIT_HEIGHT,
        rgba,
    })
}

/// Executes the full `GpuLost` context-destruction and recovery check across
/// text, emoji, avatar, photo attachment (`ImageTextureCache`), and I420 video
/// (`VideoTexturePool`) without incrementing `frame.version`.
fn run_gpu_lost_recovery(snaps: &PreparedMobileSnapshots) -> Result<RenderedMobileScene, String> {
    const FIXED_VIDEO_VERSION: u64 = 42;
    let frames = live_call_video_frames(FIXED_VIDEO_VERSION);

    // Re-anchor `active_call.started_at` immediately before each Call render so the elapsed
    // call timer (`MM:SS`) stays fixed at `00:42` even when EGL teardown/recreation spans a
    // wall-clock second boundary (including subsecond offsets from snapshot creation).
    // Retry once if a single render call was preempted long enough to tick the header subtitle.
    let mut last_err = None;
    for _ in 0..2 {
        let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
        let mut ui = MobileUi::new();
        ui.on_insets(DEFAULT_INSETS);

        // Phase 1: Render Chat (text + emoji + avatar + photo attachment) and Call
        // (text + emoji + avatar + I420 video slot) on the first EGL context.
        let _ = env.render_frame(&mut ui, &snaps.chat_media, &[], 130_000_000)?;
        ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));
        let (before_chat, _) = env.render_frame(&mut ui, &snaps.chat_media, &[], 140_000_000)?;
        if !is_non_uniform_rgba(&before_chat) {
            return Err("chat frame before GpuLost must not be uniform/black".to_owned());
        }
        if ui.images().is_empty() {
            return Err(
                "expected photo attachment uploaded to ImageTextureCache before GpuLost".to_owned(),
            );
        }
        ui.stack_mut().push_screen(ScreenId::Call);
        let mut call_snap = snaps.live_call.clone();
        if let Some(call) = call_snap.active_call.as_mut() {
            call.started_at = Utc::now() - Duration::seconds(42);
        }
        let (before_call, _) = env.render_frame(&mut ui, &call_snap, &frames, 150_000_000)?;
        let subtitle_before = ui.call().layout().header_subtitle.clone();

        // Phase 2: Destroy HeadlessGl + GlExecutor (via resize), then reset all GPU caches cleanly.
        env.renderer
            .resize(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)?;
        ui.on_gpu_lost(&mut env.text, &mut env.avatars, &mut env.videos);
        if !ui.images().is_empty() || ui.images().pending_free_count() != 0 {
            return Err(format!(
                "ImageTextureCache not cleanly reset on GpuLost: len={} pending_frees={}",
                ui.images().len(),
                ui.images().pending_free_count()
            ));
        }

        // Phase 3: Re-render the exact same Call (unchanged frame.version == 42) and Chat screens.
        if let Some(call) = call_snap.active_call.as_mut() {
            call.started_at = Utc::now() - Duration::seconds(42);
        }
        let (after_call, _) = env.render_frame(&mut ui, &call_snap, &frames, 150_000_000)?;
        let subtitle_after = ui.call().layout().header_subtitle.clone();
        if before_call != after_call {
            if subtitle_before != subtitle_after {
                last_err = Some(format!(
                    "call header subtitle ticked during GpuLost check ({subtitle_before} -> {subtitle_after})"
                ));
                continue;
            }
            let diff_px = count_differing_pixels(&before_call, &after_call);
            return Err(format!(
                "GpuLost call recovery mismatch: {diff_px} differing pixels with unchanged frame.version={FIXED_VIDEO_VERSION}"
            ));
        }

        let _ = ui.stack_mut().pop_screen();
        let (after_chat, _) = env.render_frame(&mut ui, &snaps.chat_media, &[], 140_000_000)?;
        if before_chat != after_chat {
            let diff_px = count_differing_pixels(&before_chat, &after_chat);
            return Err(format!(
                "GpuLost chat recovery mismatch (text/emoji/avatar/photo): {diff_px} differing pixels"
            ));
        }

        return Ok(RenderedMobileScene {
            scene_name: "mobile-gpu-lost",
            filename: "mobile_gpu_lost.png",
            width: MOBILE_PORTRAIT_WIDTH,
            height: MOBILE_PORTRAIT_HEIGHT,
            rgba: after_call,
        });
    }
    Err(last_err.unwrap_or_else(|| "GpuLost recovery failed".to_owned()))
}

fn count_differing_pixels(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0.iter())
        .filter(|(pa, pb)| pa != pb)
        .count()
}

fn is_non_uniform_rgba(rgba: &[u8]) -> bool {
    let [first, rest @ ..] = rgba.as_chunks::<4>().0 else {
        return false;
    };
    rest.iter().any(|px| px != first)
}

fn dispatch_mobile_scene(
    scene_name: &str,
    snaps: &PreparedMobileSnapshots,
) -> Result<RenderedMobileScene, String> {
    match scene_name {
        "mobile-auth" => render_scene_auth(snaps),
        "mobile-chats-o1" => render_scene_chats_o1(snaps),
        "mobile-chat" => render_scene_chat(snaps),
        "mobile-picker" => render_scene_picker(snaps),
        "mobile-call-live" => render_scene_call_live(snaps),
        "mobile-call-landscape" => render_scene_call_landscape(snaps),
        "mobile-settings" => render_scene_settings(snaps),
        "mobile-gpu-lost" => run_gpu_lost_recovery(snaps),
        "mobile-stage4-survival-chat" => render_scene_stage4_survival_chat(snaps),
        "mobile-stage4-survival-call" => render_scene_stage4_survival_call(snaps),
        "mobile-stage4-settings-network" => render_scene_stage4_settings_network(snaps),
        other => Err(format!(
            "unknown mobile scene '{other}'; expected one of: {}, {MOBILE_ALL_SCENE}",
            MOBILE_SCENES
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Renders a single mobile scene by name and writes it to `out_path` as PNG.
pub fn render_mobile_scene_to_png(scene_name: &str, out_path: &Path) -> Result<Vec<u8>, String> {
    if out_path.as_os_str().is_empty() {
        return Err("output PNG path must not be empty".to_owned());
    }
    if mobile_scene_filename(scene_name).is_none() {
        return Err(format!(
            "unknown mobile scene '{scene_name}'; expected one of: {}",
            MOBILE_SCENES
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let snaps = PreparedMobileSnapshots::from_real_runtime()?;
    let rendered = dispatch_mobile_scene(scene_name, &snaps)?;
    write_png(out_path, rendered.width, rendered.height, &rendered.rgba)?;
    Ok(rendered.rgba)
}

/// Batch-renders all 8 Stage 3 mobile scenes into `out_dir` using a single real
/// `CoreRuntime` + local `axum` harness session.
pub fn export_mobile_scenes(out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    if out_dir.as_os_str().is_empty() || out_dir.to_str().is_some_and(|s| s.trim().is_empty()) {
        return Err("out_dir must not be empty".to_owned());
    }
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;

    let snaps = PreparedMobileSnapshots::from_real_runtime()?;
    let mut written = Vec::with_capacity(MOBILE_SCENES.len());
    for &(scene_name, _) in MOBILE_SCENES {
        let rendered = dispatch_mobile_scene(scene_name, &snaps)?;
        let path = out_dir.join(rendered.filename);
        write_png(&path, rendered.width, rendered.height, &rendered.rgba)?;
        written.push(path);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobile_harness::TempDirGuard;
    #[cfg(target_os = "linux")]
    use rudis_ui::mobile::{TouchAction, TouchInput};

    #[cfg(target_os = "linux")]
    #[test]
    fn mobile_gpu_lost_pixel_exact_recovery() {
        let snaps = PreparedMobileSnapshots::from_real_runtime().expect("prepare snapshots");
        let rendered = run_gpu_lost_recovery(&snaps).expect("GpuLost recovery must be pixel-exact");
        assert_eq!(rendered.width, MOBILE_PORTRAIT_WIDTH);
        assert_eq!(rendered.height, MOBILE_PORTRAIT_HEIGHT);
        assert!(
            is_non_uniform_rgba(&rendered.rgba),
            "recovered GpuLost frame must not be uniform/black"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mobile_idle_zero_fps_and_120hz_overscroller_fling() {
        let snaps = PreparedMobileSnapshots::from_real_runtime().expect("prepare snapshots");
        let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)
            .expect("mobile render env");
        let mut ui = MobileUi::new();
        ui.on_insets(DEFAULT_INSETS);

        // Sync Auth -> Chats, then open Chat with 26 messages.
        let (_, _) = env
            .render_frame(&mut ui, &snaps.chat_media, &[], 10_000_000)
            .expect("initial frame");
        ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));

        let mut now_ns: u64 = 20_000_000;
        let (_, out_idle) = env
            .render_frame(&mut ui, &snaps.chat_media, &[], now_ns)
            .expect("chat idle frame");
        assert_eq!(
            out_idle.next_frame_ms, None,
            "stabilized mobile chat screen must request 0 FPS (None)"
        );
        assert!(
            ui.chat().max_scroll_px() > 400,
            "chat feed must be scrollable for OverScroller fling test, max_scroll_px={}",
            ui.chat().max_scroll_px()
        );

        // Simulate a fast downward swipe (scrolling up from pinned bottom) to trigger OverScroller fling.
        let step_120hz_ns: u64 = 8_333_333;
        now_ns += step_120hz_ns;
        ui.on_touch(TouchInput {
            action: TouchAction::Down,
            pointer_id: 0,
            x: 412.0,
            y: 420.0,
            time_nanos: now_ns,
        });
        for i in 1..=5_u64 {
            now_ns += step_120hz_ns;
            ui.on_touch(TouchInput {
                action: TouchAction::Move,
                pointer_id: 0,
                x: 412.0,
                y: 420.0 + (i as f32) * 95.0,
                time_nanos: now_ns,
            });
        }
        now_ns += step_120hz_ns;
        ui.on_touch(TouchInput {
            action: TouchAction::Up,
            pointer_id: 0,
            x: 412.0,
            y: 420.0 + 5.0 * 95.0,
            time_nanos: now_ns,
        });

        assert!(
            ui.scroller().is_active(),
            "fast swipe release must activate 120 Hz OverScroller fling"
        );

        let mut positions = Vec::new();
        let mut active_frames = 0_u32;
        let mut settled = false;
        for _ in 0..360 {
            now_ns += step_120hz_ns;
            let (_, out) = env
                .render_frame(&mut ui, &snaps.chat_media, &[], now_ns)
                .expect("fling frame");
            positions.push(ui.chat().scroll_y_px());
            if out.next_frame_ms == Some(0) {
                active_frames += 1;
            } else if out.next_frame_ms.is_none() {
                settled = true;
                break;
            }
        }

        assert!(
            active_frames >= 5,
            "expected at least 5 active 120 Hz fling frames, got {active_frames}"
        );
        assert!(
            settled,
            "OverScroller fling must eventually settle to 0 FPS"
        );

        // Scroll position must decrease monotonically (moving upward from max_scroll_px toward 0).
        for pair in positions.windows(2) {
            assert!(
                pair[1] <= pair[0] + 1e-3,
                "fling scroll position must move monotonically: prev={} next={}",
                pair[0],
                pair[1]
            );
        }
        let first_pos = positions.first().copied().unwrap_or(0.0);
        let last_pos = positions.last().copied().unwrap_or(0.0);
        assert!(
            first_pos - last_pos > 50.0,
            "fling must cover meaningful distance: start={first_pos} end={last_pos}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mobile_all_scenes_export_pngs() {
        let dir = TempDirGuard::new("rudis-mobile-scenes-test").expect("temp dir");
        let written = export_mobile_scenes(dir.path()).expect("export all mobile scenes");
        assert_eq!(written.len(), MOBILE_SCENES.len());

        for (path, &(scene_name, filename)) in written.iter().zip(MOBILE_SCENES.iter()) {
            assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(filename));
            let file = std::fs::File::open(path).expect("open exported png");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let mut reader = decoder.read_info().expect("read png header");
            let info = reader.info();
            let (exp_w, exp_h) = if scene_name == "mobile-call-landscape" {
                (MOBILE_LANDSCAPE_WIDTH, MOBILE_LANDSCAPE_HEIGHT)
            } else {
                (MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)
            };
            assert_eq!((info.width, info.height), (exp_w, exp_h), "{scene_name}");
            let mut buf = vec![0_u8; reader.output_buffer_size().expect("buf size")];
            let frame_info = reader.next_frame(&mut buf).expect("decode png");
            assert!(
                is_non_uniform_rgba(&buf[..frame_info.buffer_size()]),
                "{scene_name} must render visible content"
            );
        }
    }

    #[test]
    fn mobile_negative_invalid_scene_and_empty_out_dir() {
        let empty_res = export_mobile_scenes(Path::new(""));
        assert!(empty_res.is_err(), "empty out_dir must return Err");

        let ws_res = export_mobile_scenes(Path::new("   "));
        assert!(ws_res.is_err(), "whitespace out_dir must return Err");

        let dir = TempDirGuard::new("rudis-mobile-neg-test").expect("temp dir");
        let bad_scene =
            render_mobile_scene_to_png("mobile-unknown-scene", &dir.path().join("x.png"));
        assert!(bad_scene.is_err(), "unknown mobile scene must return Err");

        let empty_out = render_mobile_scene_to_png("mobile-auth", Path::new(""));
        assert!(empty_out.is_err(), "empty output PNG path must return Err");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_mobile_stage4_scenes_render_valid_pngs() {
        let dir = TempDirGuard::new("rudis-stage4-mobile-scenes-test").expect("temp dir");
        let snaps = PreparedMobileSnapshots::from_real_runtime().expect("prepare snapshots");
        for &(scene_name, filename) in &[
            (
                "mobile-stage4-survival-chat",
                "mobile_stage4_survival_chat.png",
            ),
            (
                "mobile-stage4-survival-call",
                "mobile_stage4_survival_call.png",
            ),
            (
                "mobile-stage4-settings-network",
                "mobile_stage4_settings_network.png",
            ),
        ] {
            let rendered =
                dispatch_mobile_scene(scene_name, &snaps).expect("render stage4 mobile scene");
            let path = dir.path().join(filename);
            write_png(&path, rendered.width, rendered.height, &rendered.rgba)
                .expect("write stage4 mobile png");
            let file = std::fs::File::open(&path).expect("open stage4 png");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let mut reader = decoder.read_info().expect("read png info");
            let info = reader.info();
            assert_eq!(
                (info.width, info.height),
                (MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT),
                "{scene_name}"
            );
            let mut buf = vec![0_u8; reader.output_buffer_size().expect("buf size")];
            let frame_info = reader.next_frame(&mut buf).expect("decode png");
            assert!(
                is_non_uniform_rgba(&buf[..frame_info.buffer_size()]),
                "{scene_name} must render visible content"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_mobile_evo_w2_outbox_and_uploads_renders_valid_png() {
        use rudis_core::ui_contract::{OutboxItemView, OutboxStatus};

        let snaps = PreparedMobileSnapshots::from_real_runtime().expect("prepare snapshots");
        let mut env = MobileRenderEnv::new(MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)
            .expect("mobile render env");
        let mut ui = MobileUi::new();
        ui.on_insets(DEFAULT_INSETS);

        let mut snap = snaps.chat_media.clone();
        let now = Utc::now();
        let sending_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_000E_2101);
        let failed_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_000E_2102);
        let upload_img_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_000E_2111);
        let upload_file_id = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_000E_2112);

        snap.outbox = vec![
            OutboxItemView {
                client_msg_id: sending_id,
                chat_id: GROUP_CHAT_ID,
                body: "Отправляется с телефона в слабой сети".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
                created_at: now - Duration::seconds(10),
                status: OutboxStatus::Sending,
            },
            OutboxItemView {
                client_msg_id: failed_id,
                chat_id: GROUP_CHAT_ID,
                body: "Не удалось отправить — нажми «Повторить»".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
                created_at: now - Duration::seconds(5),
                status: OutboxStatus::Failed {
                    error: "Нет связи с сервером".to_owned(),
                    retryable: true,
                },
            },
        ];
        snap.pending_uploads = vec![
            AttachmentDto {
                id: upload_img_id,
                chat_id: GROUP_CHAT_ID,
                uploader_id: ME_USER_ID,
                kind: AttachmentKind::Image,
                original_filename: "photo-2027.jpg".to_owned(),
                mime_type: "image/jpeg".to_owned(),
                size_bytes: 245_760,
                width: Some(1280),
                height: Some(720),
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: now - Duration::seconds(3),
            },
            AttachmentDto {
                id: upload_file_id,
                chat_id: GROUP_CHAT_ID,
                uploader_id: ME_USER_ID,
                kind: AttachmentKind::File,
                original_filename: "report-w2.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                size_bytes: 1_048_576,
                width: None,
                height: None,
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: now - Duration::seconds(2),
            },
        ];
        snap.revision = snap.revision.saturating_add(1);

        let _ = env
            .render_frame(&mut ui, &snap, &[], 130_000_000)
            .expect("initial frame");
        ui.stack_mut().push_screen(ScreenId::Chat(GROUP_CHAT_ID));
        let (rgba, _) = env
            .render_frame(&mut ui, &snap, &[], 140_000_000)
            .expect("chat outbox + pending_uploads frame");

        assert!(
            ui.chat().layout().pending_uploads_rect.is_some(),
            "mobile chat must render pending_uploads tray"
        );
        assert_eq!(
            ui.chat().layout().pending_upload_remove_rects.len(),
            2,
            "pending_uploads tray must render remove buttons for both attachments"
        );
        let failed_row = ui
            .chat()
            .layout()
            .rendered_rows
            .iter()
            .find(|r| r.message_id == failed_id)
            .expect("failed outbox row must be rendered");
        assert!(
            failed_row.outbox_retry_rect.is_some(),
            "failed outbox row must render retry button"
        );

        let out_dir = PathBuf::from("/tmp/rudis-evo-w2-ui");
        std::fs::create_dir_all(&out_dir).expect("create /tmp/rudis-evo-w2-ui");
        let path = out_dir.join("mobile-outbox-and-uploads.png");
        write_png(&path, MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT, &rgba)
            .expect("write mobile-outbox-and-uploads.png");

        let file = std::fs::File::open(&path).expect("open mobile-outbox-and-uploads.png");
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().expect("read png info");
        let info = reader.info();
        assert_eq!(
            (info.width, info.height),
            (MOBILE_PORTRAIT_WIDTH, MOBILE_PORTRAIT_HEIGHT)
        );
        let mut buf = vec![0_u8; reader.output_buffer_size().expect("buf size")];
        let frame_info = reader.next_frame(&mut buf).expect("decode png");
        assert!(
            is_non_uniform_rgba(&buf[..frame_info.buffer_size()]),
            "mobile-outbox-and-uploads must render visible content"
        );
    }
}
