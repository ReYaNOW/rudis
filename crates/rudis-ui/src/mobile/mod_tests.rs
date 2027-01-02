use std::sync::Arc;

use rudis_core::traits::VideoSlot;
use rudis_draw::{DrawCmd, TextureId};

use super::image_cache::MOBILE_IMAGE_TEX_BASE;
use super::*;

#[test]
fn test_mobile_ui_idle_returns_zero_fps_redraw_none() {
    let mut ui = MobileUi::new();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    let out = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 10_000_000,
    });

    assert_eq!(out.next_frame_ms, None, "idle mobile UI must request 0 FPS");
    assert_eq!(out.orientation, MobileOrientation::Portrait);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
}

#[test]
fn test_image_texture_cache_enforces_16mb_budget_and_gpu_reset() {
    let mut cache = ImageTextureCache::new();
    let mut list = DrawList::new();

    // Each 1024x1024 RGBA texture is 4 MiB; 5 uploads => 20 MiB > 16 MiB budget.
    let pixels = vec![0xFF_u8; 1024 * 1024 * 4];
    let mut ids = Vec::new();
    for _ in 0..5 {
        let id = Uuid::new_v4();
        ids.push(id);
        let tid = cache.get_or_upload(
            ImageCacheKey::Attachment {
                id,
                max_dim: VIEWER_PX,
            },
            1024,
            1024,
            &pixels,
            &mut list,
        );
        assert!(tid.is_some());
    }

    assert!(cache.bytes_used() <= MOBILE_IMAGE_GPU_BUDGET_BYTES);
    assert_eq!(cache.len(), 4);
    assert_eq!(cache.pending_free_count(), 1);

    // Flush emits FreeTexture and clears pending_frees.
    cache.flush_pending_frees(&mut list);
    assert_eq!(cache.pending_free_count(), 0);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::FreeTexture(_)))
    );

    // Evict one more, then reset_gpu drops pending_frees without emitting FreeTexture.
    let extra = Uuid::new_v4();
    let _ = cache.get_or_upload(
        ImageCacheKey::Attachment {
            id: extra,
            max_dim: VIEWER_PX,
        },
        1024,
        1024,
        &pixels,
        &mut list,
    );
    assert_eq!(cache.pending_free_count(), 1);

    cache.reset_gpu();
    assert!(cache.is_empty());
    assert_eq!(cache.bytes_used(), 0);
    assert_eq!(cache.pending_free_count(), 0);
}

#[test]
fn test_image_texture_cache_get_or_upload_with_skips_decode_on_hit() {
    // Budget fits exactly two 4x4 RGBA textures (64 bytes each => 128 bytes).
    let mut cache = ImageTextureCache::with_budget(128);
    let mut list = DrawList::new();
    let k1 = ImageCacheKey::Attachment {
        id: Uuid::new_v4(),
        max_dim: 0,
    };
    let k2 = ImageCacheKey::Attachment {
        id: Uuid::new_v4(),
        max_dim: 0,
    };
    let k3 = ImageCacheKey::Attachment {
        id: Uuid::new_v4(),
        max_dim: 0,
    };

    let mut decode_calls = 0usize;
    let tid1 = cache.get_or_upload_with(k1.clone(), &mut list, || {
        decode_calls += 1;
        Some((4, 4, vec![0xAA_u8; 4 * 4 * 4]))
    });
    assert!(tid1.is_some());
    assert_eq!(decode_calls, 1);

    let tid2 = cache.get_or_upload_with(k2.clone(), &mut list, || {
        decode_calls += 1;
        Some((4, 4, vec![0xBB_u8; 4 * 4 * 4]))
    });
    assert!(tid2.is_some());
    assert_eq!(decode_calls, 2);

    let uploads_after_misses = list
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture { .. }))
        .count();
    assert_eq!(uploads_after_misses, 2);

    // Cache hit on k1 must NOT invoke the decode closure and must refresh LRU.
    let tid1_hit = cache.get_or_upload_with(k1.clone(), &mut list, || {
        decode_calls += 1;
        Some((4, 4, vec![0xCC_u8; 4 * 4 * 4]))
    });
    assert_eq!(tid1_hit, tid1);
    assert_eq!(decode_calls, 2, "decode closure must not run on cache hit");

    let uploads_after_hit = list
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture { .. }))
        .count();
    assert_eq!(uploads_after_hit, 2, "cache hit must not re-upload texture");

    // Inserting k3 evicts k2 (LRU), while k1 remains cached because the hit refreshed it.
    let tid3 = cache.get_or_upload_with(k3, &mut list, || {
        decode_calls += 1;
        Some((4, 4, vec![0xDD_u8; 4 * 4 * 4]))
    });
    assert!(tid3.is_some());
    assert_eq!(decode_calls, 3);
    assert_eq!(
        cache.get(&k1),
        tid1,
        "k1 must survive eviction after LRU hit"
    );
    assert_eq!(cache.get(&k2), None, "k2 must be evicted as LRU");
}

#[test]
fn test_mobile_ui_on_gpu_lost_resets_all_gpu_caches() {
    let mut ui = MobileUi::new();
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    // Populate ImageTextureCache.
    let att_id = Uuid::new_v4();
    let rgba = vec![255_u8; 4 * 4 * 4];
    let _ = ui.images_mut().get_or_upload(
        ImageCacheKey::Attachment {
            id: att_id,
            max_dim: THUMB_PX,
        },
        4,
        4,
        &rgba,
        &mut list,
    );
    assert_eq!(ui.images().len(), 1);

    // Populate VideoTexturePool with a frame at version 1.
    let frame = UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: Arc::from([255_u8; 16]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: true,
    };
    let _ = videos.bind_frame(&mut list, &frame);

    // Simulate EGL context loss: must reset all caches without panic and
    // force video re-upload even on the same frame.version == 1.
    ui.on_gpu_lost(&mut text, &mut avatars, &mut videos);
    assert!(ui.images().is_empty());
    assert_eq!(ui.images().pending_free_count(), 0);

    let mut list2 = DrawList::new();
    let _ = videos.bind_frame(&mut list2, &frame);
    assert!(
        list2
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_))),
        "after on_gpu_lost, VideoTexturePool must re-upload even with unchanged version"
    );
}

fn send_pinch_2x(ui: &mut MobileUi, t0: u64) {
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 100.0,
        y: 200.0,
        time_nanos: t0,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 1,
        x: 200.0,
        y: 200.0,
        time_nanos: t0 + 1_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 1,
        x: 300.0,
        y: 200.0,
        time_nanos: t0 + 2_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 1,
        x: 300.0,
        y: 200.0,
        time_nanos: t0 + 3_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 100.0,
        y: 200.0,
        time_nanos: t0 + 4_000_000,
    });
}

#[test]
fn test_pinch_uses_viewport_and_only_applies_on_viewer_or_fullscreen_call() {
    let mut ui = MobileUi::new();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (1000, 2000),
        scale: 2.0,
        frame_time_nanos: 1_000_000,
    });
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);

    // Pinch on Chats must be ignored.
    send_pinch_2x(&mut ui, 10_000_000);
    assert_eq!(ui.pinch_zoom().scale, 1.0);
    assert_eq!(ui.pinch_zoom().pan_x_px, 0.0);

    // Pinch on Call without fullscreen_live must be ignored.
    ui.stack_mut().push_screen(ScreenId::Call);
    send_pinch_2x(&mut ui, 20_000_000);
    assert_eq!(ui.pinch_zoom().scale, 1.0);

    // Pinch on fullscreen Call must zoom with non-zero focal pan.
    ui.set_fullscreen_live(true);
    send_pinch_2x(&mut ui, 30_000_000);
    assert!((ui.pinch_zoom().scale - 2.0).abs() < 1e-3);
    assert!(
        ui.pinch_zoom().pan_x_px.abs() > 0.0 && ui.pinch_zoom().pan_y_px.abs() > 0.0,
        "pinch must compute focal pan using real viewport dimensions"
    );

    // Pinch on MediaViewer must also zoom with non-zero focal pan.
    let _ = ui.on_back(); // exits fullscreen_live and resets pinch_zoom
    ui.stack_mut().push_screen(ScreenId::MediaViewer);
    send_pinch_2x(&mut ui, 40_000_000);
    assert!((ui.pinch_zoom().scale - 2.0).abs() < 1e-3);
    assert!(
        ui.pinch_zoom().pan_x_px.abs() > 0.0 && ui.pinch_zoom().pan_y_px.abs() > 0.0,
        "MediaViewer pinch must compute focal pan using real viewport dimensions"
    );
}

#[test]
fn test_o2_orientation_and_back_reset_for_fullscreen_live() {
    let mut ui = MobileUi::new();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    let mut run_frame = |ui: &mut MobileUi, t: u64| {
        ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: t,
        })
    };

    let out = run_frame(&mut ui, 1_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Fullscreen LIVE on Call allows landscape.
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    let out = run_frame(&mut ui, 2_000_000);
    assert_eq!(out.orientation, MobileOrientation::LandscapeAllowed);

    // Zoom in while fullscreen LIVE, then press Back: exits fullscreen and resets pinch.
    send_pinch_2x(&mut ui, 10_000_000);
    assert!(ui.pinch_zoom().scale > 1.0);
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert_eq!(ui.stack().current_screen(), ScreenId::Call);
    assert_eq!(ui.pinch_zoom().scale, 1.0);
    let out = run_frame(&mut ui, 20_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);

    // Second Back pops Call.
    assert_eq!(ui.on_back(), BackResult::PoppedScreen(ScreenId::Call));
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);

    // Even if fullscreen_live is true on a non-Call screen, orientation stays Portrait.
    ui.set_fullscreen_live(true);
    let out = run_frame(&mut ui, 30_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);
}

#[test]
fn test_image_texture_cache_default_has_budget_and_disjoint_id() {
    let mut cache = ImageTextureCache::default();
    let mut list = DrawList::new();
    let rgba = vec![0xFF_u8; 4 * 4 * 4];
    let tid = cache.get_or_upload(
        ImageCacheKey::Attachment {
            id: Uuid::new_v4(),
            max_dim: THUMB_PX,
        },
        4,
        4,
        &rgba,
        &mut list,
    );
    assert_eq!(tid, Some(TextureId(MOBILE_IMAGE_TEX_BASE)));
}

#[test]
fn test_idle_zero_fps_when_video_call_minimized() {
    let mut ui = MobileUi::new();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();
    let video_frame = UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: Arc::from([255_u8; 16]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: true,
    };

    // Transition to Chats and render with active video frames while call is minimized.
    let out = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: std::slice::from_ref(&video_frame),
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 10_000_000,
    });
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert_eq!(
        out.next_frame_ms, None,
        "minimized video call on non-Call screen must stay at 0 FPS"
    );

    // On Call screen with video frames, immediate redraw is requested.
    ui.stack_mut().push_screen(ScreenId::Call);
    let out = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: std::slice::from_ref(&video_frame),
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 20_000_000,
    });
    assert_eq!(out.next_frame_ms, Some(0));

    // On Call screen without video frames in idle, stay at 0 FPS.
    let out = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 30_000_000,
    });
    assert_eq!(out.next_frame_ms, None);
}

#[test]
fn test_sync_auth_root_clears_ram_on_logout_and_password_on_login() {
    let mut ui = MobileUi::new();
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    // Populate auth fields before login.
    ui.on_ime_text(
        ImeFieldId::AuthServerUrl,
        "https://chat.example".to_string(),
    );
    ui.on_ime_text(ImeFieldId::AuthUsername, "alice".to_string());
    ui.on_ime_text(ImeFieldId::AuthPassword, "s3cr3t".to_string());
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::AuthPassword));

    let authed = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &authed,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (1000, 2000),
        scale: 2.0,
        frame_time_nanos: 1_000_000,
    });
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert_eq!(
        ui.ime_text(ImeFieldId::AuthPassword),
        "",
        "AuthPassword must be cleared from RAM upon Authenticated"
    );
    assert_eq!(
        ui.ime_text(ImeFieldId::AuthServerUrl),
        "https://chat.example"
    );

    // Populate session RAM state while authenticated.
    ui.on_ime_text(ImeFieldId::ChatComposer, "secret draft".to_string());
    ui.on_ime_text(ImeFieldId::ChatsSearch, "private query".to_string());
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::ChatComposer));
    ui.ime_mut().set_picker_open(true);
    ui.pinned_images.insert(Uuid::new_v4());
    ui.pinned_avatars.insert(Uuid::new_v4());
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    send_pinch_2x(&mut ui, 10_000_000);
    assert!(ui.pinch_zoom().scale > 1.0);
    ui.recognizer.down(
        0,
        100.0,
        200.0,
        20_000_000,
        GestureTarget {
            long: Some(GestureNodeId(1)),
            ..GestureTarget::default()
        },
    );
    assert!(ui.recognizer.deadline().is_some());
    ui.scroller.fling(20_000_000, 0.0, 4000.0, 0, 10_000);
    assert!(ui.scroller().is_active());

    // Transition to LoggedOut (Logout / SessionRevoked) must clear RAM state.
    let logged_out = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &logged_out,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (1000, 2000),
        scale: 2.0,
        frame_time_nanos: 25_000_000,
    });
    assert_eq!(ui.stack().current_screen(), ScreenId::Auth);
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(ui.ime_text(ImeFieldId::ChatsSearch), "");
    assert_eq!(ui.ime_text(ImeFieldId::AuthUsername), "");
    assert_eq!(
        ui.ime_text(ImeFieldId::AuthServerUrl),
        "https://chat.example"
    );
    assert_eq!(ui.ime().focused_field(), None);
    assert!(!ui.ime().is_picker_open());
    assert!(ui.pinned_images.is_empty());
    assert!(ui.pinned_avatars.is_empty());
    assert!(!ui.fullscreen_live);
    assert_eq!(ui.pinch_zoom().scale, 1.0);
    assert!(!ui.scroller().is_active());
    assert_eq!(ui.recognizer.deadline(), None);
}

#[test]
fn test_picker_fling_scrolls_picker_and_keeps_chat_scroll_unchanged() {
    use chrono::{Duration, TimeZone, Utc};
    use rudis_core::ui_contract::ChatSummaryView;
    use rudis_proto::{ChatKind, MessageDto, UserDto, UserKind};

    let me_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let base = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
    let messages: Vec<MessageDto> = (1..=40)
        .map(|seq| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id: me_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: format!("Сообщение #{seq} для проверки скролла ленты"),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: base + Duration::seconds(seq),
            edited_at: None,
            deleted_at: None,
        })
        .collect();

    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(UserDto {
            id: me_id,
            username: Some("sergey".to_owned()),
            display_name: "Сергей".to_owned(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: base,
            last_seen_at: None,
            avatar_hash: None,
        }),
        selected_chat_id: Some(chat_id),
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Тест пикера".to_owned(),
            raw_title: Some("Тест пикера".to_owned()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 40,
            last_read_seq: 40,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        messages,
        ..AppStateSnapshot::default()
    };

    let mut ui = MobileUi::new();
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    // First frame authenticates root -> Chats, then open Chat with Emoji picker.
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 1_000_000,
    });
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    ui.picker_mut().open_composer(PickerTab::Emoji);
    ui.ime_mut().set_picker_open(true);
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 10_000_000,
    });

    assert!(
        ui.chat().max_scroll_px() > 0,
        "chat feed must be scrollable in test setup"
    );
    assert!(
        ui.picker().max_scroll_px() > 0,
        "emoji picker must be scrollable in test setup"
    );

    let chat_dist_from_bottom_before =
        (ui.chat().max_scroll_px() as f32 - ui.chat().scroll_y_px()).round();
    assert_eq!(ui.picker().scroll_y_px(), 0.0);

    // Fling inside picker node range -> must scroll picker, not chat feed.
    ui.gesture_scratch.push(Gesture::Fling {
        node: GestureNodeId(picker::PICKER_NODE_MIN + 99),
        v_px_s: -2400.0,
    });
    ui.apply_gestures(20_000_000);
    assert!(ui.fling_in_picker);
    assert!(ui.scroller().is_active());

    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 100_000_000,
    });

    assert!(
        ui.picker().scroll_y_px() > 0.0,
        "picker must advance scroll during fling"
    );
    let chat_dist_from_bottom_after =
        (ui.chat().max_scroll_px() as f32 - ui.chat().scroll_y_px()).round();
    assert_eq!(
        chat_dist_from_bottom_after, chat_dist_from_bottom_before,
        "chat feed scroll position relative to bottom must remain unchanged during picker fling"
    );

    // Closing picker aborts picker fling and clears target flag.
    ui.close_picker();
    assert!(!ui.fling_in_picker);
    assert!(!ui.scroller().is_active());
}

fn render_test_frame(
    ui: &mut MobileUi,
    snapshot: &AppStateSnapshot,
    viewport_px: (u32, u32),
    scale: f32,
    t_ns: u64,
) -> MobileOutput {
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
        viewport_px,
        scale,
        frame_time_nanos: t_ns,
    })
}

#[test]
fn test_back_intercept_root_vs_chat_overlay_picker_and_search() {
    let mut ui = MobileUi::new();
    // Root Auth without overlays -> false.
    assert_eq!(ui.stack().current_screen(), ScreenId::Auth);
    assert!(!ui.back_intercept());

    // Passive toast on root must not intercept Back.
    ui.stack_mut().show_toast("ok", 1_000, 2_000_000_000);
    assert!(!ui.back_intercept());

    // Transition to root Chats -> false.
    let auth_snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = render_test_frame(&mut ui, &auth_snap, (824, 1830), 2.0, 10_000_000);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert!(!ui.back_intercept());

    // Opening Chats search intercepts Back and on_back closes search cleanly.
    ui.chats_mut().set_search_open(true);
    assert!(ui.back_intercept());
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert!(!ui.chats().is_search_open());
    assert!(!ui.back_intercept());

    // Bottom sheet overlay intercepts Back.
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::NewChatOrGroup, 20_000_000);
    assert!(ui.back_intercept());
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert!(!ui.back_intercept());

    // Pushed Chat screen intercepts Back; picker on Chat also intercepts Back.
    let chat_id = Uuid::new_v4();
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    assert!(ui.back_intercept());
    ui.ime_mut().set_picker_open(true);
    assert!(ui.back_intercept());
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert!(!ui.ime().is_picker_open());
    assert!(ui.back_intercept());
    assert_eq!(
        ui.on_back(),
        BackResult::PoppedScreen(ScreenId::Chat(chat_id))
    );
    assert!(!ui.back_intercept());
}

#[test]
fn test_on_app_background_resets_in_flight_gesture_and_fling() {
    let mut ui = MobileUi::new();
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 100.0,
        y: 300.0,
        time_nanos: 1_000_000,
    });
    assert!(!ui.recognizer.idle());

    ui.scroller.fling(1_000_000, 0.0, 2400.0, 0, 1000);
    ui.fling_in_picker = true;
    assert!(ui.scroller().is_active());

    ui.on_app_background();
    assert!(ui.recognizer.idle());
    assert!(!ui.scroller().is_active());
    assert!(!ui.fling_in_picker);
}

#[test]
fn test_horizontal_insets_shift_fullscreen_call_controls() {
    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = render_test_frame(&mut ui, &snap, (1830, 824), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);

    ui.on_insets(MobileInsets::new(0, 24, 0));
    let _ = render_test_frame(&mut ui, &snap, (1830, 824), 2.0, 2_000_000);
    let exit_no_horiz = ui
        .call()
        .layout()
        .fullscreen_exit_rect
        .expect("fullscreen exit rect must be laid out");

    ui.on_insets(MobileInsets::new(0, 24, 0).with_horizontal(100, 120));
    let _ = render_test_frame(&mut ui, &snap, (1830, 824), 2.0, 3_000_000);
    let exit_with_horiz = ui
        .call()
        .layout()
        .fullscreen_exit_rect
        .expect("fullscreen exit rect must be laid out");

    assert!(
        exit_with_horiz.right() <= exit_no_horiz.right() - 55.0,
        "right inset must shift exit button inward: without={exit_no_horiz:?}, with={exit_with_horiz:?}"
    );
}

#[test]
fn test_on_ime_submit_advances_auth_focus_and_submits_forms() {
    use crate::auth_screen::AuthTab;
    use rudis_proto::ServerInfoDto;

    let mut ui = MobileUi::new();
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_info: Some(ServerInfoDto {
            server_name: "Test".to_owned(),
            require_invite_code: false,
            allow_guest_join: true,
            max_attachment_bytes: 25 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    };
    ui.auth_mut().set_tab(AuthTab::Login);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);

    ui.on_ime_text(
        ImeFieldId::AuthServerUrl,
        "https://chat.example.com".to_owned(),
    );
    ui.on_ime_submit(ImeFieldId::AuthServerUrl);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthUsername));

    ui.on_ime_text(ImeFieldId::AuthUsername, "alice".to_owned());
    ui.on_ime_submit(ImeFieldId::AuthUsername);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthPassword));

    ui.on_ime_text(ImeFieldId::AuthPassword, "secret123".to_owned());
    ui.on_ime_submit(ImeFieldId::AuthPassword);
    assert_eq!(ui.ime().focused_field(), None);
    let out = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    assert!(out.commands.iter().any(|c| matches!(
        c,
        CoreCommand::Login { username, password, .. }
        if username == "alice" && password == "secret123"
    )));

    // Register tab with require_invite_code=true: Password -> InviteCode -> Register.
    if let Some(info) = snap.server_info.as_mut() {
        info.require_invite_code = true;
    }
    ui.auth_mut().set_tab(AuthTab::Register);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 3_000_000);
    ui.on_ime_submit(ImeFieldId::AuthServerUrl);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthDisplayName));
    ui.on_ime_text(ImeFieldId::AuthDisplayName, "Alice".to_owned());
    ui.on_ime_submit(ImeFieldId::AuthDisplayName);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthUsername));
    ui.on_ime_submit(ImeFieldId::AuthUsername);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthPassword));
    ui.on_ime_submit(ImeFieldId::AuthPassword);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthInviteCode));

    ui.on_ime_text(ImeFieldId::AuthInviteCode, "INV-1".to_owned());
    ui.on_ime_submit(ImeFieldId::AuthInviteCode);
    let out = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 4_000_000);
    assert!(out.commands.iter().any(|c| matches!(
        c,
        CoreCommand::Register { username, invite_code, .. }
        if username == "alice" && invite_code.as_deref() == Some("INV-1")
    )));
}

#[test]
fn test_on_field_height_updates_composer_and_resets_on_clear() {
    use rudis_core::ui_contract::ChatSummaryView;
    use rudis_proto::ChatKind;

    let chat_id = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Team".to_owned(),
            raw_title: Some("Team".to_owned()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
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
    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));

    // Trailing newline fallback adds one line (+20 dp).
    ui.on_ime_text(ImeFieldId::ChatComposer, "hello\n".to_owned());
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    assert_eq!(ui.chat().layout().input_rect.h, 64.0);

    // Native measured height overrides fallback (clamped to 44..144 dp).
    ui.on_field_height(ImeFieldId::ChatComposer, 220.0);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 3_000_000);
    assert_eq!(ui.chat().layout().input_rect.h, 110.0);

    // Extreme height clamps to COMPOSER_MAX_HEIGHT_DP (144 dp).
    ui.on_field_height(ImeFieldId::ChatComposer, 999.0);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 4_000_000);
    assert_eq!(ui.chat().layout().input_rect.h, COMPOSER_MAX_HEIGHT_DP);

    // Clearing text resets measured height back to None (44 dp default).
    ui.on_ime_text(ImeFieldId::ChatComposer, String::new());
    assert_eq!(ui.chat().measured_composer_height_px(), None);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 5_000_000);
    assert_eq!(ui.chat().layout().input_rect.h, COMPOSER_MIN_HEIGHT_DP);
}

#[test]
fn test_on_field_focus_switch_ignores_stale_blur_and_aborts_fling() {
    let mut ui = MobileUi::new();
    ui.scroller.fling(1_000_000, 0.0, 2000.0, 0, 1000);
    assert!(ui.scroller().is_active());

    ui.on_field_focus(ImeFieldId::AuthUsername, true);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthUsername));
    assert!(!ui.scroller().is_active());

    // Switch focus A -> B, then receive stale blur for A: focus must stay on B.
    ui.on_field_focus(ImeFieldId::AuthPassword, true);
    ui.on_field_focus(ImeFieldId::AuthUsername, false);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthPassword));

    // Blur for currently focused B clears focus.
    ui.on_field_focus(ImeFieldId::AuthPassword, false);
    assert_eq!(ui.ime().focused_field(), None);
}

#[test]
fn test_ime_clipping_empty_rects_and_scroll_into_view() {
    use crate::auth_screen::AuthTab;

    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };

    // Before first render (all rects 0x0), collect_ime_fields must emit nothing.
    let pre_fields = ui.collect_ime_fields(&snap, 2.0);
    assert!(pre_fields.is_empty(), "empty rects must never be emitted");

    // Compact viewport so keyboard covers bottom fields until scrolled.
    ui.auth_mut().set_tab(AuthTab::Register);
    ui.on_insets(MobileInsets::new(64, 48, 0));
    let _ = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 1_000_000);

    // Keyboard opens (640 px) while AuthPassword is focused -> scroll_into_view must scroll down.
    assert_eq!(ui.auth().scroll_y_px(), 0.0);
    ui.on_field_focus(ImeFieldId::AuthPassword, true);
    ui.on_insets(MobileInsets::new(64, 48, 640));
    assert!(
        ui.auth().scroll_y_px() > 0.0,
        "scroll_into_view must shift Auth scroll when IME covers focused field"
    );

    let out = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 2_000_000);
    let visible_top = 64.0_f32;
    let visible_bottom = 1200.0 - 640.0;
    for f in &out.ime_fields {
        assert!(f.rect_px.w > 0.0 && f.rect_px.h > 0.0);
        assert!(
            f.rect_px.y >= visible_top - 0.5 && f.rect_px.bottom() <= visible_bottom + 0.5,
            "exported field {:?} rect {:?} must stay within visible viewport [{visible_top}, {visible_bottom}]",
            f.id,
            f.rect_px
        );
    }
    assert!(
        out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::AuthPassword),
        "focused AuthPassword must remain visible above IME after scroll_into_view"
    );
    assert!(
        !out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::AuthServerUrl),
        "scrolled-out AuthServerUrl above top inset must be clipped out"
    );
}

#[test]
fn test_ime_input_type_username_and_visible_password_serialization() {
    assert_eq!(ImeInputType::Text.as_str(), "text");
    assert_eq!(ImeInputType::Username.as_str(), "username");
    assert_eq!(ImeInputType::Url.as_str(), "url");
    assert_eq!(ImeInputType::Password.as_str(), "password");
    assert_eq!(ImeInputType::VisiblePassword.as_str(), "visible_password");
    assert_eq!(ImeInputType::MultilineMessage.as_str(), "multiline_message");
    assert_eq!(ImeInputType::Search.as_str(), "search");

    // AuthUsername exports ImeInputType::Username.
    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    let out = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    let user_field = out
        .ime_fields
        .iter()
        .find(|f| f.id == ImeFieldId::AuthUsername)
        .expect("AuthUsername must be present");
    assert_eq!(user_field.input_type, ImeInputType::Username);
}

#[test]
fn test_scroll_x_pans_zoomed_media_viewer_and_fullscreen_call() {
    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);

    // 1. MediaViewer at 2x zoom: horizontal drag pans pan_x_px.
    ui.open_media_viewer(MediaViewerItem {
        attachment_id: None,
        gif_key: None,
        filename: "pic.png".to_owned(),
        mime_type: "image/png".to_owned(),
        local_path: None,
        width: Some(800),
        height: Some(600),
    });
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    send_pinch_2x(&mut ui, 3_000_000);
    assert!(ui.pinch_zoom().scale > 1.5);
    let pan_x_before = ui.pinch_zoom().pan_x_px;

    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 300.0,
        y: 600.0,
        time_nanos: 10_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x: 420.0,
        y: 602.0,
        time_nanos: 20_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 420.0,
        y: 602.0,
        time_nanos: 30_000_000,
    });
    assert!(
        ui.pinch_zoom().pan_x_px > pan_x_before,
        "rightward ScrollX must increase pan_x_px: before={pan_x_before}, after={}",
        ui.pinch_zoom().pan_x_px
    );

    // 2. Fullscreen Call at 2x zoom: horizontal drag pans pan_x_px.
    let _ = ui.on_back();
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    let _ = render_test_frame(&mut ui, &snap, (1830, 824), 2.0, 40_000_000);
    send_pinch_2x(&mut ui, 50_000_000);
    assert!(ui.pinch_zoom().scale > 1.5);
    let call_pan_before = ui.pinch_zoom().pan_x_px;

    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 500.0,
        y: 400.0,
        time_nanos: 60_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x: 380.0,
        y: 402.0,
        time_nanos: 70_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 380.0,
        y: 402.0,
        time_nanos: 80_000_000,
    });
    assert!(
        ui.pinch_zoom().pan_x_px < call_pan_before,
        "leftward ScrollX on fullscreen Call must decrease pan_x_px: before={call_pan_before}, after={}",
        ui.pinch_zoom().pan_x_px
    );
}

fn render_test_frame_with_list(
    ui: &mut MobileUi,
    snap: &AppStateSnapshot,
    viewport_px: (u32, u32),
    scale: f32,
    t_ns: u64,
) -> (MobileOutput, DrawList) {
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();
    let out = ui.frame(MobileFrameCtx {
        snapshot: snap,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px,
        scale,
        frame_time_nanos: t_ns,
    });
    (out, list)
}

fn count_glyph_quads_inside(list: &DrawList, rect_px: rudis_draw::Rect) -> usize {
    let glyph_kind = rudis_draw::QuadKind::Glyph as u32 as f32;
    list.quads()
        .iter()
        .filter(|q| {
            (q.params[0] - glyph_kind).abs() < 0.5 && {
                let cx = q.rect[0] + q.rect[2] * 0.5;
                let cy = q.rect[1] + q.rect[3] * 0.5;
                cx >= rect_px.x
                    && cx <= rect_px.x + rect_px.w
                    && cy >= rect_px.y
                    && cy <= rect_px.y + rect_px.h
            }
        })
        .count()
}

fn make_test_message(
    chat_id: Uuid,
    seq: i64,
    sender_id: Uuid,
    body: &str,
    secs_offset: i64,
) -> rudis_proto::MessageDto {
    use chrono::{Duration, TimeZone, Utc};
    let base = Utc.with_ymd_and_hms(2026, 1, 1, 14, 0, 0).unwrap();
    rudis_proto::MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq,
        sender_id,
        client_msg_id: Uuid::new_v4(),
        reply_to_id: None,
        body: body.to_owned(),
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at: base + Duration::seconds(secs_offset),
        edited_at: None,
        deleted_at: None,
    }
}

#[test]
fn test_a2_2_scroll_into_view_shifts_layout_same_frame_and_overlay_draws_hidden_ime_text() {
    use crate::auth_screen::AuthTab;

    // Part 1: pending scroll_into_view shifts Auth layout rects in the SAME frame
    // so the focused field is NOT clipped out of out.ime_fields.
    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    ui.auth_mut().set_tab(AuthTab::Register);
    ui.on_insets(MobileInsets::new(64, 48, 640));
    ui.on_field_focus(ImeFieldId::AuthPassword, true);

    let out = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 1_000_000);
    assert!(
        ui.auth().scroll_y_px() > 0.0,
        "pending scroll_into_view must advance scroll_y_px on the first frame"
    );
    assert_eq!(
        out.next_frame_ms,
        Some(0),
        "same-frame scroll shift must request immediate redraw"
    );
    let pw = out
        .ime_fields
        .iter()
        .find(|f| f.id == ImeFieldId::AuthPassword)
        .expect("focused AuthPassword must remain in ime_fields in the same frame");
    assert!(
        pw.rect_px.y >= 64.0 - 0.5 && pw.rect_px.bottom() <= (1200.0 - 640.0) + 0.5,
        "shifted AuthPassword rect {:?} must be inside visible band [64, 560]",
        pw.rect_px
    );

    // Part 2a: with native_ime_overlay=true and an active Scrim on Auth,
    // Rust draws text of the hidden native EditText.
    let mut ui2 = MobileUi::new();
    ui2.auth_mut().set_tab(AuthTab::Login);
    ui2.set_native_ime_overlay(true);
    ui2.on_ime_text(ImeFieldId::AuthUsername, "alice".to_owned());
    let (out_no_scrim, list_no_scrim) =
        render_test_frame_with_list(&mut ui2, &snap, (824, 1830), 2.0, 2_000_000);
    let user_rect_px = out_no_scrim
        .ime_fields
        .iter()
        .find(|f| f.id == ImeFieldId::AuthUsername)
        .expect("AuthUsername must be exported without overlay")
        .rect_px;
    assert_eq!(
        count_glyph_quads_inside(&list_no_scrim, user_rect_px),
        0,
        "without overlay, native EditText owns AuthUsername text"
    );

    ui2.stack_mut()
        .push_overlay(OverlayKind::Scrim { dismissible: true });
    let (out_scrim, list_scrim) =
        render_test_frame_with_list(&mut ui2, &snap, (824, 1830), 2.0, 3_000_000);
    assert!(
        out_scrim.ime_fields.is_empty(),
        "scrim must hide underlying native IME fields"
    );
    assert!(
        count_glyph_quads_inside(&list_scrim, user_rect_px) > 0,
        "under scrim, Rust must draw text of hidden native AuthUsername field"
    );

    // Part 2b: with native_ime_overlay=true and an active BottomSheet on Chats,
    // Rust draws text of the hidden ChatsSearch native field.
    let auth_snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut ui3 = MobileUi::new();
    ui3.set_native_ime_overlay(true);
    let _ = render_test_frame(&mut ui3, &auth_snap, (824, 1830), 2.0, 4_000_000);
    ui3.chats_mut().set_search_open(true);
    ui3.on_ime_text(ImeFieldId::ChatsSearch, "Команда".to_owned());
    let (out_chats, list_chats) =
        render_test_frame_with_list(&mut ui3, &auth_snap, (824, 1830), 2.0, 5_000_000);
    let search_rect_px = out_chats
        .ime_fields
        .iter()
        .find(|f| f.id == ImeFieldId::ChatsSearch)
        .expect("ChatsSearch must be exported when open without sheet")
        .rect_px;
    assert_eq!(
        count_glyph_quads_inside(&list_chats, search_rect_px),
        0,
        "without BottomSheet, native EditText owns ChatsSearch text"
    );

    ui3.stack_mut()
        .open_bottom_sheet(BottomSheetKind::NewChatOrGroup, 6_000_000);
    let (out_sheet, list_sheet) =
        render_test_frame_with_list(&mut ui3, &auth_snap, (824, 1830), 2.0, 7_000_000);
    assert!(
        !out_sheet
            .ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::ChatsSearch),
        "BottomSheet must hide underlying ChatsSearch native field"
    );
    assert!(
        count_glyph_quads_inside(&list_sheet, search_rect_px) > 0,
        "under BottomSheet, Rust must draw text of hidden ChatsSearch field"
    );
}

#[test]
fn test_a2_3_incremental_push_preserves_window_and_scroll_top_emits_load_older() {
    use rudis_core::ui_contract::ChatSummaryView;
    use rudis_proto::ChatKind;

    let chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        selected_chat_id: Some(chat_id),
        has_older_messages: true,
        revision: 1,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Group,
            title: "Team".to_owned(),
            raw_title: Some("Team".to_owned()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 130,
            last_read_seq: 130,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    for i in 0..30_i64 {
        let sender = if i % 2 == 0 { peer_id } else { me_id };
        snap.messages.push(make_test_message(
            chat_id,
            101 + i,
            sender,
            &format!("История чата #{i} — достаточно длинный текст для скролла"),
            i * 360,
        ));
    }

    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let mut out_init = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    for step in 0..32_u64 {
        if out_init.next_frame_ms.is_none() {
            break;
        }
        out_init = render_test_frame(
            &mut ui,
            &snap,
            (824, 1830),
            2.0,
            2_000_000 + (step + 1) * 16_000,
        );
    }
    assert!(
        out_init.next_frame_ms.is_none(),
        "background layout pass must finish before measuring incremental edits"
    );

    let initial_layouts = ui.chat().window_layouts();
    assert!(initial_layouts > 0);
    assert!(
        ui.chat().max_scroll_px() > 0,
        "30 messages must overflow viewport so feed scrolls"
    );

    // Edit one message first (+1 layout) so a full Window rebuild would drop layouts back down.
    snap.revision = 2;
    snap.messages[29].body = "Отредактированное последнее сообщение".to_owned();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 3_000_000);
    let after_edit = ui.chat().window_layouts();
    assert_eq!(after_edit, initial_layouts + 1);

    // Append one new message: incremental push must lay out only +1 item, not rebuild Window.
    snap.revision = 3;
    snap.messages.push(make_test_message(
        chat_id,
        131,
        peer_id,
        "Новое входящее сообщение",
        30 * 360,
    ));
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 4_000_000);
    assert_eq!(
        ui.chat().window_layouts(),
        after_edit + 1,
        "incremental push must add exactly 1 layout instead of rebuilding Window"
    );

    // Scroll to the top of loaded history -> emits LoadOlderMessages once.
    ui.chat_mut().set_scroll_y_px(0.0);
    let out_top = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 5_000_000);
    assert!(
        out_top
            .commands
            .contains(&CoreCommand::LoadOlderMessages { chat_id }),
        "scrolling to top with has_older_messages must emit LoadOlderMessages"
    );

    // Subsequent frame at top with same oldest seq must not duplicate LoadOlderMessages.
    let out_dedup = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 6_000_000);
    assert!(
        !out_dedup
            .commands
            .contains(&CoreCommand::LoadOlderMessages { chat_id }),
        "LoadOlderMessages must be deduplicated for the same oldest_seq"
    );
}

#[test]
fn test_a2_4_trim_memory_logout_and_pinned_image_ids_only_visible() {
    use chrono::Utc;
    use rudis_core::ui_contract::ChatSummaryView;
    use rudis_media::DecodedRgba;
    use rudis_proto::{AttachmentDto, AttachmentKind, ChatKind, UserDto, UserKind, UserSummaryDto};

    let chat_id = Uuid::new_v4();
    let other_chat_id = Uuid::new_v4();
    let me_id = Uuid::new_v4();
    let visible_peer_id = Uuid::new_v4();
    let unpinned_peer_id = Uuid::new_v4();
    let offscreen_att_id = Uuid::new_v4();
    let visible_att_id = Uuid::new_v4();

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(UserDto {
            id: me_id,
            username: Some("me".to_owned()),
            display_name: "Я".to_owned(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            last_seen_at: None,
            avatar_hash: Some("h_me".to_owned()),
            created_at: Utc::now(),
        }),
        selected_chat_id: Some(chat_id),
        chats: vec![
            ChatSummaryView {
                id: other_chat_id,
                kind: ChatKind::Dm,
                title: "Другой".to_owned(),
                raw_title: None,
                peer_user_id: Some(unpinned_peer_id),
                peer_online: false,
                member_count: 2,
                my_role: None,
                last_msg_seq: 1,
                last_read_seq: 1,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                unread_count: 0,
                active_call_id: None,
            },
            ChatSummaryView {
                id: chat_id,
                kind: ChatKind::Dm,
                title: "Видимый".to_owned(),
                raw_title: None,
                peer_user_id: Some(visible_peer_id),
                peer_online: true,
                member_count: 2,
                my_role: None,
                last_msg_seq: 40,
                last_read_seq: 40,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                unread_count: 0,
                active_call_id: None,
            },
        ],
        directory_users: vec![
            UserSummaryDto {
                id: unpinned_peer_id,
                username: Some("other".to_owned()),
                display_name: "Другой".to_owned(),
                kind: UserKind::Registered,
                online: false,
                last_seen_at: None,
                avatar_hash: Some("h_other".to_owned()),
            },
            UserSummaryDto {
                id: visible_peer_id,
                username: Some("vis".to_owned()),
                display_name: "Видимый".to_owned(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: None,
                avatar_hash: Some("h_vis".to_owned()),
            },
        ],
        ..AppStateSnapshot::default()
    };

    let decoded_avatar = Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: true,
        rgba: vec![255_u8; 16],
        frames: Vec::new(),
    });
    snap.avatar_images.insert(
        (unpinned_peer_id, "h_other".to_owned()),
        decoded_avatar.clone(),
    );
    snap.avatar_images
        .insert((visible_peer_id, "h_vis".to_owned()), decoded_avatar);

    for i in 0..40_i64 {
        let mut msg = make_test_message(
            chat_id,
            i + 1,
            visible_peer_id,
            &format!("Сообщение #{i} для проверки видимости вложений"),
            i * 400,
        );
        if i == 0 {
            msg.attachments.push(AttachmentDto {
                id: offscreen_att_id,
                chat_id,
                uploader_id: visible_peer_id,
                kind: AttachmentKind::Image,
                original_filename: "old.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 1024,
                width: Some(640),
                height: Some(480),
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: msg.created_at,
            });
        }
        if i == 39 {
            msg.attachments.push(AttachmentDto {
                id: visible_att_id,
                chat_id,
                uploader_id: visible_peer_id,
                kind: AttachmentKind::Image,
                original_filename: "new.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 1024,
                width: Some(640),
                height: Some(480),
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: msg.created_at,
            });
        }
        snap.messages.push(msg);
    }

    let mut ui = MobileUi::new();
    let mut list = DrawList::new();
    let mut text = TextSystem::without_fallback();
    let mut avatars = AvatarTextureCache::new();
    let mut videos = VideoTexturePool::new();

    // Frame 1 on Chats uploads both visible_peer_id and unpinned_peer_id avatars.
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snap,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 1_000_000,
    });
    assert_eq!(avatars.len(), 2);

    // Upload visible image, offscreen image, and a GIF into ImageTextureCache.
    let rgba = vec![255_u8; 4 * 4 * 4];
    let _ = ui.images_mut().get_or_upload(
        ImageCacheKey::Attachment {
            id: visible_att_id,
            max_dim: THUMB_PX,
        },
        4,
        4,
        &rgba,
        &mut list,
    );
    let _ = ui.images_mut().get_or_upload(
        ImageCacheKey::Attachment {
            id: offscreen_att_id,
            max_dim: THUMB_PX,
        },
        4,
        4,
        &rgba,
        &mut list,
    );
    let _ = ui.images_mut().get_or_upload(
        ImageCacheKey::Gif {
            id: "gif-1".to_owned(),
            frame_index: 0,
        },
        4,
        4,
        &rgba,
        &mut list,
    );
    assert_eq!(ui.images().len(), 3);

    // Push Chat(chat_id) pinned to bottom: only visible_att_id is pinned.
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let _ = ui.frame(MobileFrameCtx {
        snapshot: &snap,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 2_000_000,
    });
    let pinned_imgs = ui.pinned_image_ids();
    assert!(
        pinned_imgs.contains(&visible_att_id),
        "visible bottom attachment must be pinned"
    );
    assert!(
        !pinned_imgs.contains(&offscreen_att_id),
        "offscreen top attachment must not be pinned"
    );
    assert!(ui.pinned_avatar_ids().contains(&visible_peer_id));
    assert!(!ui.pinned_avatar_ids().contains(&unpinned_peer_id));

    // Critical trim evicts unpinned images, GIFs, and unpinned avatars while keeping visible ones.
    ui.on_trim_memory(true, &mut avatars, &snap);
    assert_eq!(ui.images().len(), 1);
    assert_eq!(ui.images().pending_free_count(), 2);
    assert_eq!(avatars.len(), 1);
    assert_eq!(avatars.pending_free_count(), 1);

    // Logout clears all remaining image and avatar textures.
    ui.on_logout(&mut avatars);
    assert!(ui.images().is_empty());
    assert!(avatars.is_empty());
    assert_eq!(ui.images().pending_free_count(), 3);
    assert_eq!(avatars.pending_free_count(), 2);
}

#[test]
fn test_a2_5_ime_close_scroll_clamp_sets_needs_scroll_redraw() {
    use crate::auth_screen::AuthTab;

    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    ui.auth_mut().set_tab(AuthTab::Register);
    ui.on_insets(MobileInsets::new(64, 48, 640));
    let _ = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 1_000_000);

    ui.auth_mut().scroll_by_px(2000.0);
    let out_open = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 2_000_000);
    let scroll_with_ime = ui.auth().scroll_y_px();
    assert!(scroll_with_ime > 100.0);
    assert_eq!(out_open.next_frame_ms, None);

    // Closing IME shrinks max_scroll and clamps scroll_y_px -> must schedule redraw (Some(0)).
    ui.on_insets(MobileInsets::new(64, 48, 0));
    let out_closed = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 3_000_000);
    assert!(
        ui.auth().scroll_y_px() < scroll_with_ime,
        "closing IME must clamp Auth scroll_y_px down"
    );
    assert_eq!(
        out_closed.next_frame_ms,
        Some(0),
        "clamping scroll_y_px on IME close must set needs_scroll_redraw -> Some(0)"
    );

    // Next frame settles back to 0 FPS idle.
    let out_settled = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 4_000_000);
    assert_eq!(out_settled.next_frame_ms, None);
}

#[test]
fn test_a2_6_composer_focus_closes_picker_and_inactive_layer_focus_ignored() {
    let chat_id = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));

    // Focusing ChatComposer must close an open picker.
    ui.ime_mut().set_picker_open(true);
    ui.on_field_focus(ImeFieldId::ChatComposer, true);
    assert!(!ui.ime().is_picker_open());
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::ChatComposer));

    // Focusing a field belonging to an inactive screen (Auth) must be ignored.
    ui.on_field_focus(ImeFieldId::AuthPassword, true);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::ChatComposer));

    // With ChatMembersAndSearch bottom sheet open, underlying ChatComposer focus is ignored,
    // while active sheet field SheetChatSearch is accepted.
    ui.on_field_focus(ImeFieldId::ChatComposer, false);
    assert_eq!(ui.ime().focused_field(), None);
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 2_000_000);
    ui.on_field_focus(ImeFieldId::ChatComposer, true);
    assert_eq!(ui.ime().focused_field(), None);

    ui.on_field_focus(ImeFieldId::SheetChatSearch, true);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::SheetChatSearch));
}

#[test]
fn test_a2_7_on_app_background_resets_sheet_and_media_viewer_drag() {
    let mut ui = MobileUi::new();
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::NewChatOrGroup, 1_000_000);
    ui.stack_mut().update_sheet_drag(140.0);
    ui.media_viewer_mut().set_dismiss_drag_px(95.0);

    let sheet_drag_before = match ui.stack().top_interactive_overlay().map(|o| &o.kind) {
        Some(OverlayKind::BottomSheet { drag_offset_px, .. }) => *drag_offset_px,
        other => panic!("expected BottomSheet overlay, got {other:?}"),
    };
    assert_eq!(sheet_drag_before, 140.0);
    assert_eq!(ui.media_viewer().dismiss_drag_px(), 95.0);

    ui.on_app_background();

    let sheet_drag_after = match ui.stack().top_interactive_overlay().map(|o| &o.kind) {
        Some(OverlayKind::BottomSheet { drag_offset_px, .. }) => *drag_offset_px,
        other => panic!("expected BottomSheet overlay, got {other:?}"),
    };
    assert_eq!(sheet_drag_after, 0.0);
    assert_eq!(ui.media_viewer().dismiss_drag_px(), 0.0);
}

#[test]
fn test_a2_8_pan_2d_moves_x_and_y_and_max_scale_is_4() {
    let mut ui = MobileUi::new();
    assert_eq!(ui.pinch_zoom().max_scale, 4.0);
    assert_eq!(PinchZoomState::default().max_scale, 4.0);

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);

    // 1. MediaViewer zoomed: diagonal drag produces 2D Pan shifting both X and Y.
    ui.open_media_viewer(MediaViewerItem {
        attachment_id: None,
        gif_key: None,
        filename: "pic.png".to_owned(),
        mime_type: "image/png".to_owned(),
        local_path: None,
        width: Some(800),
        height: Some(600),
    });
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    send_pinch_2x(&mut ui, 3_000_000);
    assert!(ui.pinch_zoom().scale > 1.01);
    let (mv_x0, mv_y0) = (ui.pinch_zoom().pan_x_px, ui.pinch_zoom().pan_y_px);

    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 300.0,
        y: 600.0,
        time_nanos: 10_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x: 420.0,
        y: 490.0,
        time_nanos: 20_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 420.0,
        y: 490.0,
        time_nanos: 30_000_000,
    });
    assert!(
        ui.pinch_zoom().pan_x_px > mv_x0 && ui.pinch_zoom().pan_y_px < mv_y0,
        "diagonal 2D pan on MediaViewer must shift both X and Y: before=({mv_x0},{mv_y0}), after=({},{})",
        ui.pinch_zoom().pan_x_px,
        ui.pinch_zoom().pan_y_px
    );

    // Multiple pinches clamp cleanly at max_scale == 4.0.
    send_pinch_2x(&mut ui, 35_000_000);
    send_pinch_2x(&mut ui, 45_000_000);
    assert!((ui.pinch_zoom().scale - 4.0).abs() < 1e-3);

    // 2. Fullscreen Call zoomed: diagonal drag shifts both X and Y.
    let _ = ui.on_back();
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    let _ = render_test_frame(&mut ui, &snap, (1830, 824), 2.0, 55_000_000);
    send_pinch_2x(&mut ui, 60_000_000);
    assert!(ui.pinch_zoom().scale > 1.01);
    let (call_x0, call_y0) = (ui.pinch_zoom().pan_x_px, ui.pinch_zoom().pan_y_px);

    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 600.0,
        y: 450.0,
        time_nanos: 70_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x: 480.0,
        y: 340.0,
        time_nanos: 80_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 480.0,
        y: 340.0,
        time_nanos: 90_000_000,
    });
    assert!(
        ui.pinch_zoom().pan_x_px < call_x0 && ui.pinch_zoom().pan_y_px < call_y0,
        "diagonal 2D pan on fullscreen Call must shift both X and Y: before=({call_x0},{call_y0}), after=({},{})",
        ui.pinch_zoom().pan_x_px,
        ui.pinch_zoom().pan_y_px
    );
}

#[test]
fn test_a2_9_ime_actions_and_auth_validation_error_scrolls_to_top() {
    use crate::auth_screen::AuthTab;
    use rudis_proto::ServerInfoDto;

    assert_eq!(ImeAction::Next.as_str(), "next");
    assert_eq!(ImeAction::Done.as_str(), "done");
    assert_eq!(ImeAction::Search.as_str(), "search");
    assert_eq!(ImeAction::None.as_str(), "none");

    let mut ui = MobileUi::new();
    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_info: Some(ServerInfoDto {
            server_name: "Test".to_owned(),
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 25 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    };

    // Auth Login tab: ServerUrl=Next, Username=Next, Password=Done.
    ui.auth_mut().set_tab(AuthTab::Login);
    let out_login = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    let action_of = |fields: &[ImeFieldSpec], id: ImeFieldId| {
        fields.iter().find(|f| f.id == id).map(|f| f.ime_action)
    };
    assert_eq!(
        action_of(&out_login.ime_fields, ImeFieldId::AuthServerUrl),
        Some(ImeAction::Next)
    );
    assert_eq!(
        action_of(&out_login.ime_fields, ImeFieldId::AuthUsername),
        Some(ImeAction::Next)
    );
    assert_eq!(
        action_of(&out_login.ime_fields, ImeFieldId::AuthPassword),
        Some(ImeAction::Done)
    );

    // Auth Register tab with invite required: Password=Next, InviteCode=Done.
    ui.auth_mut().set_tab(AuthTab::Register);
    let out_reg = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);
    assert_eq!(
        action_of(&out_reg.ime_fields, ImeFieldId::AuthDisplayName),
        Some(ImeAction::Next)
    );
    assert_eq!(
        action_of(&out_reg.ime_fields, ImeFieldId::AuthPassword),
        Some(ImeAction::Next)
    );
    assert_eq!(
        action_of(&out_reg.ime_fields, ImeFieldId::AuthInviteCode),
        Some(ImeAction::Done)
    );

    // Validation error on scrolled Auth must reset scroll_y_px to 0 to show the banner.
    ui.on_insets(MobileInsets::new(64, 48, 640));
    let _ = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 3_000_000);
    ui.auth_mut().scroll_by_px(320.0);
    let _ = render_test_frame(&mut ui, &snap, (824, 1200), 2.0, 4_000_000);
    assert!(ui.auth().scroll_y_px() > 0.0);

    ui.on_ime_submit(ImeFieldId::AuthInviteCode);
    assert!(ui.auth().local_error().is_some());
    assert_eq!(
        ui.auth().scroll_y_px(),
        0.0,
        "validation error on Auth must scroll back to top to reveal error banner"
    );

    // ChatsSearch -> Search, ChatComposer -> None, PickerSearch -> Search.
    snap.auth_phase = AuthPhase::Authenticated;
    ui.on_insets(MobileInsets::new(64, 48, 0));
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 5_000_000);
    ui.chats_mut().set_search_open(true);
    let out_chats = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 6_000_000);
    assert_eq!(
        action_of(&out_chats.ime_fields, ImeFieldId::ChatsSearch),
        Some(ImeAction::Search)
    );

    let chat_id = Uuid::new_v4();
    ui.stack_mut().push_screen(ScreenId::Chat(chat_id));
    let out_chat = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 7_000_000);
    assert_eq!(
        action_of(&out_chat.ime_fields, ImeFieldId::ChatComposer),
        Some(ImeAction::None)
    );

    ui.ime_mut().set_picker_open(true);
    let out_picker = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 8_000_000);
    assert_eq!(
        action_of(&out_picker.ime_fields, ImeFieldId::PickerSearch),
        Some(ImeAction::Search)
    );
}

#[test]
fn test_a2_10_chats_scrolled_header_tap_hits_header_not_card() {
    use rudis_core::ui_contract::ChatSummaryView;
    use rudis_proto::ChatKind;

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    for i in 0..20 {
        snap.chats.push(ChatSummaryView {
            id: Uuid::new_v4(),
            kind: ChatKind::Dm,
            title: format!("Собеседник {i}"),
            raw_title: None,
            peer_user_id: Some(Uuid::new_v4()),
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Привет".to_owned()),
            last_message_at: None,
            active_call_id: None,
        });
    }

    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.chats_mut().scroll_by_px(400.0);
    assert!(ui.chats().scroll_y_px() > 0.0);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);

    // Tap search button in header: must toggle search instead of opening a scrolled chat card.
    let search_btn = ui.chats().layout().header_search_rect;
    let cx = (search_btn.x + search_btn.w * 0.5) * 2.0;
    let cy = (search_btn.y + search_btn.h * 0.5) * 2.0;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: 10_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: cx,
        y: cy,
        time_nanos: 30_000_000,
    });

    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert!(
        ui.chats().is_search_open(),
        "tapping header search button after scrolling Chats must open search, not a chat card"
    );
}

#[test]
fn test_a2_12_compute_next_frame_ms_active_call_tick_on_call_and_chats() {
    use chrono::Utc;
    use rudis_core::ui_contract::ActiveCallState;
    use rudis_proto::{CallKind, CallStatus};

    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        active_call: Some(ActiveCallState {
            call_id,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        }),
        ..AppStateSnapshot::default()
    };

    let mut ui = MobileUi::new();
    // On Chats with active_call: next_frame_ms schedules <= 1000 ms for the duration timer.
    let out_chats = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_250_000_000);
    assert!(
        matches!(out_chats.next_frame_ms, Some(ms) if (1..=1000).contains(&ms)),
        "Chats with active_call must request redraw in 1..=1000 ms, got {:?}",
        out_chats.next_frame_ms
    );

    // On Call with active_call (and no video frames): next_frame_ms schedules <= 1000 ms.
    ui.stack_mut().push_screen(ScreenId::Call);
    let out_call = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_250_000_000);
    assert!(
        matches!(out_call.next_frame_ms, Some(ms) if (1..=1000).contains(&ms)),
        "Call with active_call must request redraw in 1..=1000 ms, got {:?}",
        out_call.next_frame_ms
    );

    // On Settings (no call duration timer shown): stays idle (None).
    ui.stack_mut().push_screen(ScreenId::Settings);
    let out_settings = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_250_000_000);
    assert_eq!(out_settings.next_frame_ms, None);
}

#[test]
fn test_empty_background_tap_clears_ime_focus_on_auth_and_settings() {
    use crate::auth_screen::AuthTab;

    let mut ui = MobileUi::new();
    let logged_out = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    ui.auth_mut().set_tab(AuthTab::Login);
    let _ = render_test_frame(&mut ui, &logged_out, (824, 1830), 2.0, 1_000_000);

    ui.on_field_focus(ImeFieldId::AuthPassword, true);
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthPassword));

    // Tapping the password-visibility toggle must keep focus on AuthPassword.
    let toggle_rect = ui
        .auth()
        .layout()
        .password_toggle_rect
        .expect("Login tab must render password toggle");
    let tx = (toggle_rect.x + toggle_rect.w * 0.5) * 2.0;
    let ty = (toggle_rect.y + toggle_rect.h * 0.5) * 2.0;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: tx,
        y: ty,
        time_nanos: 10_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: tx,
        y: ty,
        time_nanos: 30_000_000,
    });
    assert_eq!(ui.ime().focused_field(), Some(ImeFieldId::AuthPassword));

    // Tapping empty background (20.0, 20.0) on Auth clears focus.
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 20.0,
        y: 20.0,
        time_nanos: 50_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 20.0,
        y: 20.0,
        time_nanos: 70_000_000,
    });
    assert_eq!(ui.ime().focused_field(), None);

    // Tapping empty background on Settings also clears focus.
    let authed = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = render_test_frame(&mut ui, &authed, (824, 1830), 2.0, 100_000_000);
    ui.stack_mut().push_screen(ScreenId::Settings);
    let _ = render_test_frame(&mut ui, &authed, (824, 1830), 2.0, 110_000_000);
    ui.on_field_focus(ImeFieldId::SettingsUpgradeUsername, true);
    assert_eq!(
        ui.ime().focused_field(),
        Some(ImeFieldId::SettingsUpgradeUsername)
    );
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x: 780.0,
        y: 20.0,
        time_nanos: 120_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x: 780.0,
        y: 20.0,
        time_nanos: 140_000_000,
    });
    assert_eq!(ui.ime().focused_field(), None);
}

#[test]
fn test_replace_root_chat_switch_clears_draft_and_reply() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let reply_a = Uuid::new_v4();
    let reply_b = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };

    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_a));
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);

    ui.on_ime_text(ImeFieldId::ChatComposer, "черновик для чата A".to_owned());
    ui.chat_mut().set_reply_to(Some(reply_a));
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "черновик для чата A");
    assert_eq!(ui.chat().reply_to_id(), Some(reply_a));

    // Simulate notification deep-link: replace_root(Chats) + push_screen(Chat(B)).
    ui.stack_mut().replace_root(ScreenId::Chats);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_b));
    let out = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 3_000_000);

    assert_eq!(ui.stack().current_screen(), ScreenId::Chat(chat_b));
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(ui.chat().reply_to_id(), None);
    let composer_spec = out
        .ime_fields
        .iter()
        .find(|f| f.id == ImeFieldId::ChatComposer)
        .expect("Chat(B) must expose ChatComposer IME field");
    assert!(
        composer_spec.text.is_empty(),
        "Chat(B) composer must not inherit draft from Chat(A), got {:?}",
        composer_spec.text
    );

    // Pushing MediaViewer on top of Chat(B) must preserve Chat(B) draft and reply.
    ui.on_ime_text(ImeFieldId::ChatComposer, "черновик B".to_owned());
    ui.chat_mut().set_reply_to(Some(reply_b));
    ui.stack_mut().push_screen(ScreenId::MediaViewer);
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 4_000_000);
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "черновик B");
    assert_eq!(ui.chat().reply_to_id(), Some(reply_b));

    // Direct MobileUi::replace_root(Chats) clears chat state immediately.
    ui.replace_root(ScreenId::Chats);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(ui.chat().reply_to_id(), None);
}

#[test]
fn test_replace_root_resets_call_settings_media_viewer_and_overlays() {
    let chat_a = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };

    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_a));
    ui.on_ime_text(ImeFieldId::ChatComposer, "draft A".to_owned());
    ui.stack_mut().push_screen(ScreenId::Settings);
    ui.on_ime_text(ImeFieldId::SettingsUpgradeUsername, "guest_user".to_owned());
    ui.on_ime_text(ImeFieldId::SettingsUpgradePassword, "secret123".to_owned());
    ui.ime_mut()
        .set_focused_field(Some(ImeFieldId::SettingsUpgradeUsername));
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    ui.open_media_viewer(MediaViewerItem {
        attachment_id: Some(att_id),
        gif_key: None,
        filename: "photo.png".to_owned(),
        mime_type: "image/png".to_owned(),
        local_path: None,
        width: Some(800),
        height: Some(600),
    });
    ui.pinch_zoom.apply_pinch(2.0, 200.0, 300.0, 824.0, 1830.0);
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::CallMore, 2_000_000);
    ui.sync_active_chat();
    ui.pending_commands.clear();

    ui.replace_root(ScreenId::Chats);

    assert_eq!(ui.stack().screens(), &[ScreenId::Chats]);
    assert!(!ui.stack().has_interactive_overlay());
    assert!(!ui.fullscreen_live);
    assert!(!ui.call().is_fullscreen());
    assert!((ui.pinch_zoom().scale - 1.0).abs() < 1e-6);
    assert_eq!(ui.pinch_zoom().pan_x_px, 0.0);
    assert_eq!(ui.pinch_zoom().pan_y_px, 0.0);
    assert!(ui.media_viewer().item().is_none());
    assert_eq!(ui.ime_text(ImeFieldId::SettingsUpgradeUsername), "");
    assert_eq!(ui.ime_text(ImeFieldId::SettingsUpgradePassword), "");
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(ui.ime().focused_field(), None);
    assert!(
        ui.pending_commands
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
    );
}

#[test]
fn test_open_chat_from_root_switches_chat_without_select_chat_none_and_resets_overlays() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let reply_a = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };

    let mut ui = MobileUi::new();
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 1_000_000);
    ui.stack_mut().push_screen(ScreenId::Chat(chat_a));
    let _ = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 2_000_000);

    ui.on_ime_text(ImeFieldId::ChatComposer, "draft A".to_owned());
    ui.chat_mut().set_reply_to(Some(reply_a));
    ui.stack_mut().push_screen(ScreenId::Settings);
    ui.on_ime_text(ImeFieldId::SettingsUpgradeUsername, "guest_user".to_owned());
    ui.stack_mut().push_screen(ScreenId::Call);
    ui.set_fullscreen_live(true);
    ui.open_media_viewer(MediaViewerItem {
        attachment_id: Some(att_id),
        gif_key: None,
        filename: "clip.png".to_owned(),
        mime_type: "image/png".to_owned(),
        local_path: None,
        width: Some(640),
        height: Some(480),
    });
    ui.pinch_zoom.apply_pinch(2.5, 100.0, 200.0, 824.0, 1830.0);
    ui.stack_mut()
        .open_bottom_sheet(BottomSheetKind::CallMore, 3_000_000);
    ui.pending_commands.clear();

    ui.open_chat_from_root(chat_b);

    assert_eq!(
        ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Chat(chat_b)]
    );
    assert!(!ui.stack().has_interactive_overlay());
    assert!(!ui.fullscreen_live);
    assert!(!ui.call().is_fullscreen());
    assert!((ui.pinch_zoom().scale - 1.0).abs() < 1e-6);
    assert!(ui.media_viewer().item().is_none());
    assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(ui.chat().reply_to_id(), None);
    assert_eq!(ui.ime_text(ImeFieldId::SettingsUpgradeUsername), "");
    assert_eq!(ui.ime().focused_field(), None);
    assert!(
        !ui.pending_commands
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. })),
        "open_chat_from_root must not queue a stale SelectChat(None)"
    );

    let out = render_test_frame(&mut ui, &snap, (824, 1830), 2.0, 4_000_000);
    assert_eq!(out.orientation, MobileOrientation::Portrait);
    assert!(
        !out.commands
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None })),
        "next frame after open_chat_from_root must not emit SelectChat(None)"
    );
}
