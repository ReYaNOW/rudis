use std::sync::Arc;

use rudis_core::traits::VideoSlot;
use rudis_draw::DrawCmd;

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
