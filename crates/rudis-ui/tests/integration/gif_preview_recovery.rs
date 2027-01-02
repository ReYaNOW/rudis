//! Regression tests for chat GIF preview recovery, eviction anti-thrashing,
//! viewport-driven preview loading, DownloadAttachment Ready recovery, and
//! Failed retry on WS reconnect / chat re-entry.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rudis_core::{
    AppState, AttachmentLoadState, AuthPhase, ChatSummaryView, CoreCommand,
    MAX_DECODED_IMAGE_BYTES, MAX_DECODED_IMAGE_COUNT, WsConnectionState,
};
use rudis_draw::DrawList;
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, MessageDto, UserDto, UserKind,
};
use rudis_text::{IconRasterizer, TextSystem};
use rudis_ui::{UiApp, UiInputEvent, Viewport};
use uuid::Uuid;

fn ts_now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 30, 0).unwrap()
}

fn make_user(id: Uuid, name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(name.to_lowercase()),
        display_name: name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: ts_now(),
        last_seen_at: Some(ts_now()),
        avatar_hash: None,
    }
}

fn make_gif_attachment(chat_id: Uuid, uploader_id: Uuid, name: &str) -> AttachmentDto {
    AttachmentDto {
        id: Uuid::new_v4(),
        chat_id,
        uploader_id,
        kind: AttachmentKind::Image,
        original_filename: name.to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 128_000,
        width: Some(320),
        height: Some(240),
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: ts_now(),
    }
}

fn make_msg(chat_id: Uuid, seq: i64, sender_id: Uuid, att: AttachmentDto) -> MessageDto {
    MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq,
        sender_id,
        client_msg_id: Uuid::new_v4(),
        reply_to_id: None,
        body: format!("msg {seq}"),
        attachments: vec![att],
        reactions: Vec::new(),
        created_at: ts_now(),
        edited_at: None,
        deleted_at: None,
    }
}

fn make_chat_summary(id: Uuid, peer_id: Uuid, title: &str) -> ChatSummaryView {
    ChatSummaryView {
        id,
        kind: ChatKind::Dm,
        title: title.to_string(),
        raw_title: None,
        peer_user_id: Some(peer_id),
        peer_online: true,
        member_count: 2,
        my_role: Some(ChatMemberRole::Member),
        last_msg_seq: 1,
        last_read_seq: 1,
        unread_count: 0,
        muted_until: None,
        last_message_preview: Some("GIF".to_string()),
        last_message_at: Some(ts_now()),
        active_call_id: None,
    }
}

fn make_heavy_gif(frame_bytes: usize, marker: u8) -> Arc<DecodedRgba> {
    Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: false,
        rgba: vec![
            marker, 200, 120, 255, marker, 200, 120, 255, marker, 200, 120, 255, marker, 200, 120,
            255,
        ],
        frames: vec![
            DecodedFrame {
                rgba: vec![marker; frame_bytes],
                delay_ms: 80,
            },
            DecodedFrame {
                rgba: vec![marker.wrapping_add(1); frame_bytes],
                delay_ms: 80,
            },
        ],
    })
}

fn preview_request_ids(cmds: Vec<CoreCommand>) -> Vec<Uuid> {
    cmds.into_iter()
        .filter_map(|cmd| match cmd {
            CoreCommand::RequestImagePreview { attachment_id, .. } => Some(attachment_id),
            _ => None,
        })
        .collect()
}

fn render_once(app: &mut UiApp, vp: Viewport) {
    let mut list = DrawList::new();
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(vp.scale);
    app.render(&mut list, &mut ts, &mut icons, vp);
}

fn base_snapshot(
    chat_id: Uuid,
    other_chat_id: Uuid,
    peer_id: Uuid,
    messages: Vec<MessageDto>,
) -> rudis_core::AppStateSnapshot {
    let me_id = Uuid::from_u128(10);
    rudis_core::AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "Alice")),
        selected_chat_id: Some(chat_id),
        chats: vec![
            make_chat_summary(chat_id, peer_id, "Chat A"),
            make_chat_summary(other_chat_id, peer_id, "Chat B"),
        ],
        messages,
        ..rudis_core::AppStateSnapshot::default()
    }
}

#[test]
fn evicted_newest_gif_recovers_on_repeat_sync_and_chat_return() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let peer = Uuid::new_v4();

    let newest_gif = make_gif_attachment(chat_a, peer, "newest.gif");
    let newest_id = newest_gif.id;
    let msg = make_msg(chat_a, 1, peer, newest_gif);

    let mut store = AppState::new();
    let mut app = UiApp::new();
    let mut snap = base_snapshot(chat_a, chat_b, peer, vec![msg.clone()]);

    // Initial sync requests newest_id.
    app.apply_snapshot(snap.clone());
    assert_eq!(
        preview_request_ids(app.drain_pending_commands()),
        vec![newest_id]
    );

    // Decode newest_id into store and push snapshot.
    store.cache_decoded_image(newest_id, make_heavy_gif(16, 0x33));
    store.attachment_states.insert(
        newest_id,
        AttachmentLoadState::Ready {
            local_path: Some("att/newest".to_string()),
        },
    );
    snap.decoded_images = store.snapshot().decoded_images;
    snap.attachment_states = store.attachment_states.clone();
    app.apply_snapshot(snap.clone());
    assert!(preview_request_ids(app.drain_pending_commands()).is_empty());

    // Push > MAX_DECODED_IMAGE_COUNT other images into LRU so newest_id is completely evicted,
    // while attachment_states still says Ready (exact v0.2.1 stuck-GIF scenario).
    for _ in 0..(MAX_DECODED_IMAGE_COUNT + 4) {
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
    snap.decoded_images = store.snapshot().decoded_images;
    assert!(!snap.decoded_images.contains_key(&newest_id));
    assert!(matches!(
        snap.attachment_states.get(&newest_id),
        Some(AttachmentLoadState::Ready { .. })
    ));

    // Repeated sync_from_snapshot in the same chat must re-request the evicted newest GIF.
    app.apply_snapshot(snap.clone());
    let retry_same_chat = preview_request_ids(app.drain_pending_commands());
    assert_eq!(
        retry_same_chat,
        vec![newest_id],
        "evicted GIF must be re-requested even when attachment_states is Ready"
    );

    // Switching away to Chat B and returning to Chat A must also re-request if still missing or degraded.
    let mut snap_b = base_snapshot(chat_b, chat_a, peer, Vec::new());
    snap_b.selected_chat_id = Some(chat_b);
    app.apply_snapshot(snap_b);
    let _ = app.drain_pending_commands();

    // Put newest_id back as a degraded static first frame (simulating memory-budget degradation).
    let mut degraded_store = AppState::new();
    let frame_bytes = MAX_DECODED_IMAGE_BYTES / 3;
    degraded_store.cache_decoded_image(newest_id, make_heavy_gif(frame_bytes, 0x44));
    degraded_store.cache_decoded_image(Uuid::new_v4(), make_heavy_gif(frame_bytes, 0x55));
    let mut snap_return = snap.clone();
    snap_return.decoded_images = degraded_store.snapshot().decoded_images;
    assert!(
        snap_return
            .decoded_images
            .get(&newest_id)
            .is_some_and(|img| !img.is_animated()),
        "newest_id should be degraded to crisp frame 0"
    );

    app.apply_snapshot(snap_return);
    let promote_on_return = preview_request_ids(app.drain_pending_commands());
    assert_eq!(
        promote_on_return,
        vec![newest_id],
        "returning to Chat A must request re-animation for a degraded static GIF"
    );
}

#[test]
fn three_heavy_gifs_in_viewport_do_not_thrash_requests() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let peer = Uuid::new_v4();

    let g1 = make_gif_attachment(chat_a, peer, "g1.gif");
    let g2 = make_gif_attachment(chat_a, peer, "g2.gif");
    let g3 = make_gif_attachment(chat_a, peer, "g3.gif");
    let ids = [g1.id, g2.id, g3.id];

    let msgs = vec![
        make_msg(chat_a, 1, peer, g1),
        make_msg(chat_a, 2, peer, g2),
        make_msg(chat_a, 3, peer, g3),
    ];

    let mut store = AppState::new();
    let mut app = UiApp::new();
    let mut snap = base_snapshot(chat_a, chat_b, peer, msgs);

    // Each GIF is ~50% of MAX_DECODED_IMAGE_BYTES so all 3 animated exceed the memory budget.
    let frame_bytes = MAX_DECODED_IMAGE_BYTES / 4 + 1024;
    let mut total_requests = 0usize;

    for round in 0..20 {
        snap.decoded_images = store.snapshot().decoded_images;
        snap.attachment_states = store.attachment_states.clone();
        app.apply_snapshot(snap.clone());
        let reqs = preview_request_ids(app.drain_pending_commands());
        total_requests += reqs.len();
        for att_id in reqs {
            let marker = (round as u8).wrapping_add(1);
            store.cache_decoded_image(att_id, make_heavy_gif(frame_bytes, marker));
            store.attachment_states.insert(
                att_id,
                AttachmentLoadState::Ready {
                    local_path: Some(format!("att/{att_id}")),
                },
            );
        }
    }

    assert!(
        total_requests <= ids.len() * 2,
        "anti-thrash must bound RequestImagePreview calls (got {total_requests} across 20 rounds)"
    );
    // All 3 GIFs must still have crisp decoded pixels (never dropped back to None/blurhash).
    let final_decoded = store.snapshot().decoded_images;
    for id in ids {
        assert!(
            final_decoded.contains_key(&id),
            "GIF {id} must stay decoded (at least static frame 0) under heavy viewport load"
        );
    }

    // Even under forced full eviction every round in the same stationary view, requests stay bounded.
    let mut app2 = UiApp::new();
    let mut forced_requests = 0usize;
    let mut snap2 = snap.clone();
    snap2.decoded_images.clear();
    snap2.attachment_states.clear();
    for _ in 0..15 {
        app2.apply_snapshot(snap2.clone());
        let reqs = preview_request_ids(app2.drain_pending_commands());
        forced_requests += reqs.len();
        // Simulate decode completing then immediately being evicted before next snapshot.
        let mut mid = snap2.clone();
        for &id in &reqs {
            mid.decoded_images.insert(id, make_heavy_gif(16, 0x77));
            mid.attachment_states.insert(
                id,
                AttachmentLoadState::Ready {
                    local_path: Some("att/tmp".to_string()),
                },
            );
        }
        app2.apply_snapshot(mid);
        let _ = app2.drain_pending_commands();
    }
    assert!(
        forced_requests <= ids.len() * 2,
        "forced eviction in a stationary view must stop after retry cap (got {forced_requests})"
    );
}

#[test]
fn scroll_up_to_gif_older_than_twenty_images_requests_preview() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let peer = Uuid::new_v4();

    // 30 messages with image/GIF attachments; seq=1 is older than the newest 20 images.
    let mut msgs = Vec::new();
    let mut oldest_gif_id = Uuid::nil();
    for i in 1..=30 {
        let att = make_gif_attachment(chat_a, peer, &format!("clip_{i}.gif"));
        if i == 1 {
            oldest_gif_id = att.id;
        }
        msgs.push(make_msg(chat_a, i as i64, peer, att));
    }

    let vp = Viewport::new(1440, 900, 1.0);
    let snap = base_snapshot(chat_a, chat_b, peer, msgs);
    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    render_once(&mut app, vp);
    let initial_reqs = preview_request_ids(app.drain_pending_commands());
    assert!(
        !initial_reqs.contains(&oldest_gif_id),
        "oldest GIF at seq=1 should not be requested while scrolled to bottom"
    );

    // Scroll up all the way to the top of the feed.
    let feed_rect = app.chat_feed().layout().feed_viewport_rect;
    let cx = feed_rect.x + feed_rect.w * 0.5;
    let cy = feed_rect.y + feed_rect.h * 0.5;
    for _ in 0..30 {
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: -800.0,
            x_dp: cx,
            y_dp: cy,
        });
        app.settle_animations();
        render_once(&mut app, vp);
    }

    let after_scroll_reqs = preview_request_ids(app.drain_pending_commands());
    assert!(
        after_scroll_reqs.contains(&oldest_gif_id),
        "scrolling up to GIF older than 20th image must emit RequestImagePreview for it"
    );
}

#[test]
fn ready_attachment_without_decoded_image_still_requests_preview() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let peer = Uuid::new_v4();

    let gif = make_gif_attachment(chat_a, peer, "saved.gif");
    let gif_id = gif.id;
    let mut snap = base_snapshot(chat_a, chat_b, peer, vec![make_msg(chat_a, 1, peer, gif)]);
    // Simulates DownloadAttachment (decode_preview=false): Ready is set, decoded_images is empty.
    snap.attachment_states.insert(
        gif_id,
        AttachmentLoadState::Ready {
            local_path: Some("downloads/saved.gif".to_string()),
        },
    );

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    let reqs = preview_request_ids(app.drain_pending_commands());
    assert_eq!(
        reqs,
        vec![gif_id],
        "AttachmentLoadState::Ready without decoded_images must still request RequestImagePreview"
    );
}

#[test]
fn failed_attachment_retries_on_ws_reconnect_and_chat_reentry() {
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let peer = Uuid::new_v4();

    let gif = make_gif_attachment(chat_a, peer, "flaky.gif");
    let gif_id = gif.id;
    let mut snap = base_snapshot(chat_a, chat_b, peer, vec![make_msg(chat_a, 1, peer, gif)]);

    let mut app = UiApp::new();
    app.apply_snapshot(snap.clone());
    assert_eq!(
        preview_request_ids(app.drain_pending_commands()),
        vec![gif_id]
    );

    // Network fails -> transitions to Failed.
    snap.attachment_states.insert(
        gif_id,
        AttachmentLoadState::Failed("network error".to_string()),
    );
    app.apply_snapshot(snap.clone());
    assert!(
        preview_request_ids(app.drain_pending_commands()).is_empty(),
        "Failed attachment must not spin-retry while WS stays Connected"
    );

    // WS drops to Reconnecting, then reconnects to Connected -> must retry once.
    snap.ws_state = WsConnectionState::Reconnecting;
    app.apply_snapshot(snap.clone());
    assert!(preview_request_ids(app.drain_pending_commands()).is_empty());

    snap.ws_state = WsConnectionState::Connected;
    app.apply_snapshot(snap.clone());
    assert_eq!(
        preview_request_ids(app.drain_pending_commands()),
        vec![gif_id],
        "WS reconnect must trigger a retry for Failed image preview"
    );

    // Fails again after Loading -> stays quiet until chat re-entry.
    snap.attachment_states
        .insert(gif_id, AttachmentLoadState::Loading { progress_pct: None });
    app.apply_snapshot(snap.clone());
    assert!(preview_request_ids(app.drain_pending_commands()).is_empty());

    snap.attachment_states.insert(
        gif_id,
        AttachmentLoadState::Failed("still offline".to_string()),
    );
    app.apply_snapshot(snap.clone());
    assert!(preview_request_ids(app.drain_pending_commands()).is_empty());

    // Switch away to Chat B and return to Chat A -> must retry once.
    let mut snap_b = base_snapshot(chat_b, chat_a, peer, Vec::new());
    snap_b.selected_chat_id = Some(chat_b);
    app.apply_snapshot(snap_b);
    let _ = app.drain_pending_commands();

    app.apply_snapshot(snap.clone());
    assert_eq!(
        preview_request_ids(app.drain_pending_commands()),
        vec![gif_id],
        "re-entering chat must retry Failed image preview"
    );

    // Once decoded arrives, no further retries are emitted.
    snap.decoded_images.insert(gif_id, make_heavy_gif(16, 0x99));
    snap.attachment_states.insert(
        gif_id,
        AttachmentLoadState::Ready {
            local_path: Some("att/flaky".to_string()),
        },
    );
    app.apply_snapshot(snap);
    assert!(preview_request_ids(app.drain_pending_commands()).is_empty());
}
