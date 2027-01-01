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
