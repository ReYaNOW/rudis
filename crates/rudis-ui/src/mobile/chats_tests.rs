use chrono::Duration;
use rudis_core::ui_contract::{
    AuthPhase, CallParticipantView, ConnectionQuality, IncomingCallState,
};
use rudis_proto::{CallParticipantDto, CallParticipantState, UserDto, UserKind, UserSummaryDto};

use super::*;
use crate::call_panel::VideoTexturePool;
use crate::mobile::gesture::{TouchAction, TouchInput};
use crate::mobile::{MobileFrameCtx, MobileUi};

fn sample_user(id: Uuid, name: &str) -> UserSummaryDto {
    UserSummaryDto {
        id,
        username: Some(name.to_lowercase()),
        display_name: name.to_owned(),
        kind: UserKind::Registered,
        online: true,
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn sample_me(id: Uuid) -> UserDto {
    UserDto {
        id,
        username: Some("sergey".to_owned()),
        display_name: "Сергей".to_owned(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: Utc::now(),
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn sample_chat(id: Uuid, kind: ChatKind, title: &str) -> ChatSummaryView {
    ChatSummaryView {
        id,
        kind,
        title: title.to_owned(),
        raw_title: Some(title.to_owned()),
        peer_user_id: None,
        peer_online: true,
        member_count: 3,
        my_role: None,
        last_msg_seq: 1,
        last_read_seq: 0,
        unread_count: 2,
        muted_until: None,
        last_message_preview: Some("Привет!".to_owned()),
        last_message_at: Some(Utc::now()),
        active_call_id: None,
    }
}

fn sample_part(uid: Uuid, idx: usize) -> (CallParticipantDto, CallParticipantView) {
    let dto = CallParticipantDto {
        user_id: uid,
        state: CallParticipantState::Joined,
        muted: false,
        deafened: false,
        camera_on: idx == 2,
        joined_at: Some(Utc::now()),
    };
    let view = CallParticipantView {
        user_id: uid,
        display_name: format!("Участник {idx}"),
        state: CallParticipantState::Joined,
        muted: false,
        deafened: false,
        camera_on: idx == 2,
        speaking: idx == 1,
        local_volume: 1.0,
        screen_sharing: idx == 2,
        screen_width: 1920,
        screen_height: 1080,
        screen_fps: 30,
        screen_audio_active: false,
        screen_local_volume: 1.0,
        rtt_ms: Some(18),
        vad_threshold_db: None,
        mic_gain: None,
    };
    (dto, view)
}

fn run_frame(ui: &mut MobileUi, snapshot: &AppStateSnapshot) -> crate::mobile::MobileOutput {
    let (mut list, mut text, mut avatars, mut videos) = (
        DrawList::new(),
        TextSystem::without_fallback(),
        AvatarTextureCache::new(),
        VideoTexturePool::new(),
    );
    ui.frame(MobileFrameCtx {
        snapshot,
        video_frames: &[],
        list: &mut list,
        text: &mut text,
        avatars: &mut avatars,
        videos: &mut videos,
        viewport_px: (824, 1830),
        scale: 2.0,
        frame_time_nanos: 500_000_000,
    })
}

fn tap_dp_center(ui: &mut MobileUi, r: Rect, scale: f32, t0: u64) {
    let (x, y) = ((r.x + r.w * 0.5) * scale, (r.y + r.h * 0.5) * scale);
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x,
        y,
        time_nanos: t0,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x,
        y,
        time_nanos: t0 + 20_000_000,
    });
}

#[test]
fn test_chats_o1_has_no_bottom_tab_bar_and_avatar_opens_settings() {
    let mut ui = MobileUi::new();
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(Uuid::new_v4())),
        chats: vec![sample_chat(Uuid::new_v4(), ChatKind::Group, "Семья")],
        ..AppStateSnapshot::default()
    };
    let _ = run_frame(&mut ui, &snap);
    assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    assert!(!ui.chats().layout().has_bottom_tab_bar);

    let av = ui.chats().layout().header_avatar_rect;
    assert!(av.w > 0.0 && av.h > 0.0);
    tap_dp_center(&mut ui, av, 2.0, 600_000_000);
    assert_eq!(ui.stack().current_screen(), ScreenId::Settings);
}

#[test]
fn test_chats_active_call_green_banner_and_group_tree_caps_at_6_plus_n() {
    let (mut ui, me_id, g1, g2, c1) = (
        MobileUi::new(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let (mut dtos, mut views) = (Vec::new(), Vec::new());
    for idx in 0..8 {
        let (d, v) = sample_part(if idx == 0 { me_id } else { Uuid::new_v4() }, idx);
        dtos.push(d);
        views.push(v);
    }
    let mut calls = HashMap::new();
    calls.insert(
        g1,
        CallSummaryDto {
            id: c1,
            chat_id: g1,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: me_id,
            started_at: Utc::now() - Duration::seconds(125),
            participants: dtos,
        },
    );
    calls.insert(
        g2,
        CallSummaryDto {
            id: Uuid::new_v4(),
            chat_id: g2,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: Uuid::new_v4(),
            started_at: Utc::now() - Duration::seconds(30),
            participants: vec![sample_part(Uuid::new_v4(), 0).0],
        },
    );

    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(me_id)),
        chats: vec![
            sample_chat(g1, ChatKind::Group, "Семья"),
            sample_chat(g2, ChatKind::Group, "Команда Rudis"),
        ],
        active_calls_by_chat: calls,
        active_call: Some(ActiveCallState {
            call_id: c1,
            chat_id: g1,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_at: Utc::now() - Duration::seconds(125),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: views,
        }),
        connection_quality: ConnectionQuality {
            rtt_ms: Some(18),
            ..ConnectionQuality::default()
        },
        ..AppStateSnapshot::default()
    };

    let _ = run_frame(&mut ui, &snap);
    assert!(ui.chats().layout().active_call_banner_rect.is_some());
    let banner = ui
        .chats()
        .layout()
        .active_call_banner_text
        .as_deref()
        .unwrap_or("");
    assert!(banner.contains("Семья") && banner.contains("18 мс"));

    assert_eq!(ui.chats().layout().group_call_trees.len(), 2);
    let t0 = &ui.chats().layout().group_call_trees[0];
    assert_eq!(
        (
            t0.visible_participants,
            t0.overflow_count,
            t0.has_live_badge
        ),
        (6, 2, true)
    );

    let join_r = ui.chats().layout().group_call_trees[1]
        .action_button_rect
        .expect("join btn");
    tap_dp_center(&mut ui, join_r, 2.0, 620_000_000);
    let out = run_frame(&mut ui, &snap);
    assert_eq!(
        out.shell_effects,
        vec![ShellEffect::RequestCallJoin {
            chat_id: g2,
            with_video: false,
            accept_call_id: None
        }]
    );
}

#[test]
fn test_chats_dm_incoming_call_accept_button_emits_shell_preflight_effect() {
    let (mut ui, peer, dm_id, cid) = (
        MobileUi::new(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut dm = sample_chat(dm_id, ChatKind::Dm, "Аня");
    dm.peer_user_id = Some(peer);
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(Uuid::new_v4())),
        chats: vec![dm],
        incoming_call: Some(IncomingCallState {
            call_id: cid,
            chat_id: dm_id,
            caller_id: peer,
            caller_name: "Аня".to_owned(),
            with_video: false,
            received_at: Utc::now(),
        }),
        ..AppStateSnapshot::default()
    };

    let _ = run_frame(&mut ui, &snap);
    let acc = ui.chats().layout().dm_accept_buttons[0].rect;
    tap_dp_center(&mut ui, acc, 2.0, 600_000_000);
    let out = run_frame(&mut ui, &snap);
    assert_eq!(
        out.shell_effects,
        vec![ShellEffect::RequestCallJoin {
            chat_id: dm_id,
            with_video: false,
            accept_call_id: Some(cid)
        }]
    );
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::AcceptCall { .. }))
    );
}

#[test]
fn test_new_group_sheet_owns_ime_fields_and_creates_group() {
    let (mut ui, anna) = (MobileUi::new(), Uuid::new_v4());
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(Uuid::new_v4())),
        directory_users: vec![sample_user(anna, "Аня")],
        ..AppStateSnapshot::default()
    };

    let _ = run_frame(&mut ui, &snap);
    let srch = ui.chats().layout().header_search_rect;
    tap_dp_center(&mut ui, srch, 2.0, 600_000_000);
    let _ = run_frame(&mut ui, &snap);
    let add = ui.chats().layout().header_add_rect;
    tap_dp_center(&mut ui, add, 2.0, 650_000_000);
    let out = run_frame(&mut ui, &snap);
    assert!(
        out.ime_fields
            .iter()
            .all(|f| f.layer == ImeLayer::BottomSheet(BottomSheetKind::NewChatOrGroup))
    );
    assert!(
        !out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::ChatsSearch)
    );

    let grp_tab = ui.chats().layout().sheet_tab_group_rect.expect("group tab");
    tap_dp_center(&mut ui, grp_tab, 2.0, 700_000_000);
    let out = run_frame(&mut ui, &snap);
    assert!(
        out.ime_fields
            .iter()
            .any(|f| f.id == ImeFieldId::SheetNewGroupTitle)
    );

    ui.on_ime_text(ImeFieldId::SheetNewGroupTitle, "   ".to_owned());
    let btn = ui
        .chats()
        .layout()
        .sheet_create_button_rect
        .expect("create btn");
    tap_dp_center(&mut ui, btn, 2.0, 750_000_000);
    let out = run_frame(&mut ui, &snap);
    assert!(
        !out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::CreateGroup { .. }))
    );
    assert_eq!(
        ui.chats().sheet().local_error.as_deref(),
        Some("Введите название группы")
    );

    let row = ui.chats().layout().sheet_user_rects[0].1;
    tap_dp_center(&mut ui, row, 2.0, 800_000_000);
    ui.on_ime_text(ImeFieldId::SheetNewGroupTitle, "Семья".to_owned());
    let _ = run_frame(&mut ui, &snap);
    let btn = ui
        .chats()
        .layout()
        .sheet_create_button_rect
        .expect("create btn");
    tap_dp_center(&mut ui, btn, 2.0, 850_000_000);
    let out = run_frame(&mut ui, &snap);
    assert!(out.commands.iter().any(|c| matches!(c, CoreCommand::CreateGroup { title, member_ids } if title == "Семья" && member_ids == &vec![anna])));
    assert!(!ui.stack().has_interactive_overlay());
    assert_eq!(ui.ime().focused_field(), None);
    assert!(ui.ime_text(ImeFieldId::SheetNewGroupTitle).is_empty());
    assert!(ui.ime_text(ImeFieldId::SheetNewChatSearch).is_empty());
}

#[test]
fn test_new_dm_sheet_creates_dm_and_resets_sheet_and_ime() {
    let (mut ui, anna, boris) = (MobileUi::new(), Uuid::new_v4(), Uuid::new_v4());
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(Uuid::new_v4())),
        directory_users: vec![sample_user(anna, "Аня"), sample_user(boris, "Борис")],
        ..AppStateSnapshot::default()
    };

    let _ = run_frame(&mut ui, &snap);
    let add = ui.chats().layout().header_add_rect;
    tap_dp_center(&mut ui, add, 2.0, 600_000_000);
    let _ = run_frame(&mut ui, &snap);
    assert!(ui.stack().has_interactive_overlay());
    assert_eq!(ui.chats().sheet().mode, NewChatSheetMode::DirectMessage);

    let search = ui.chats().layout().sheet_search_rect.expect("search rect");
    tap_dp_center(&mut ui, search, 2.0, 650_000_000);
    ui.on_ime_text(ImeFieldId::SheetNewChatSearch, "Борис".to_owned());
    let _ = run_frame(&mut ui, &snap);
    assert_eq!(
        ui.ime().focused_field(),
        Some(ImeFieldId::SheetNewChatSearch)
    );
    assert_eq!(ui.chats().layout().sheet_user_rects.len(), 1);
    assert_eq!(ui.chats().layout().sheet_user_rects[0].0, boris);

    let row = ui.chats().layout().sheet_user_rects[0].1;
    tap_dp_center(&mut ui, row, 2.0, 700_000_000);
    let out = run_frame(&mut ui, &snap);
    assert!(
        out.commands
            .iter()
            .any(|c| matches!(c, CoreCommand::CreateDm { peer_user_id } if *peer_user_id == boris))
    );
    assert!(!ui.stack().has_interactive_overlay());
    assert_eq!(ui.chats().sheet().mode, NewChatSheetMode::DirectMessage);
    assert!(ui.chats().sheet().selected_member_ids.is_empty());
    assert!(ui.chats().sheet().local_error.is_none());
    assert_eq!(ui.ime().focused_field(), None);
    assert!(ui.ime_text(ImeFieldId::SheetNewChatSearch).is_empty());
    assert!(ui.ime_text(ImeFieldId::SheetNewGroupTitle).is_empty());
}

#[test]
fn test_new_chat_sheet_dismiss_resets_state_ime_and_focus() {
    use crate::mobile::BackResult;

    let (mut ui, anna) = (MobileUi::new(), Uuid::new_v4());
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(Uuid::new_v4())),
        directory_users: vec![sample_user(anna, "Аня")],
        ..AppStateSnapshot::default()
    };
    let _ = run_frame(&mut ui, &snap);

    let populate_sheet = |ui: &mut MobileUi, t0: u64| {
        let add = ui.chats().layout().header_add_rect;
        tap_dp_center(ui, add, 2.0, t0);
        let _ = run_frame(ui, &snap);

        let grp_tab = ui.chats().layout().sheet_tab_group_rect.expect("group tab");
        tap_dp_center(ui, grp_tab, 2.0, t0 + 50_000_000);
        let _ = run_frame(ui, &snap);

        let row = ui.chats().layout().sheet_user_rects[0].1;
        tap_dp_center(ui, row, 2.0, t0 + 100_000_000);
        let _ = run_frame(ui, &snap);

        let btn = ui
            .chats()
            .layout()
            .sheet_create_button_rect
            .expect("create btn");
        tap_dp_center(ui, btn, 2.0, t0 + 150_000_000);
        let _ = run_frame(ui, &snap);

        ui.on_ime_text(ImeFieldId::SheetNewGroupTitle, "Проект".to_owned());
        ui.on_ime_text(ImeFieldId::SheetNewChatSearch, "Аня".to_owned());
        let search = ui.chats().layout().sheet_search_rect.expect("search rect");
        tap_dp_center(ui, search, 2.0, t0 + 200_000_000);
        let _ = run_frame(ui, &snap);

        assert!(ui.stack().has_interactive_overlay());
        assert_eq!(ui.chats().sheet().mode, NewChatSheetMode::Group);
        assert!(ui.chats().sheet().selected_member_ids.contains(&anna));
        assert!(ui.chats().sheet().local_error.is_some());
        assert_eq!(ui.ime_text(ImeFieldId::SheetNewGroupTitle), "Проект");
        assert_eq!(ui.ime_text(ImeFieldId::SheetNewChatSearch), "Аня");
        assert_eq!(
            ui.ime().focused_field(),
            Some(ImeFieldId::SheetNewChatSearch)
        );
    };

    let assert_sheet_reset = |ui: &MobileUi, label: &str| {
        assert!(
            !ui.stack().has_interactive_overlay(),
            "{label}: sheet still open"
        );
        assert_eq!(
            ui.chats().sheet().mode,
            NewChatSheetMode::DirectMessage,
            "{label}: mode not reset"
        );
        assert!(
            ui.chats().sheet().selected_member_ids.is_empty(),
            "{label}: selected members not cleared"
        );
        assert!(
            ui.chats().sheet().local_error.is_none(),
            "{label}: local_error not cleared"
        );
        assert!(
            ui.ime_text(ImeFieldId::SheetNewGroupTitle).is_empty(),
            "{label}: group title IME text not cleared"
        );
        assert!(
            ui.ime_text(ImeFieldId::SheetNewChatSearch).is_empty(),
            "{label}: search IME text not cleared"
        );
        assert_eq!(ui.ime().focused_field(), None, "{label}: focus not cleared");
    };

    // 1. Dismiss by tapping scrim past the 400 ms deadzone.
    let t1 = 1_000_000_000;
    populate_sheet(&mut ui, t1);
    tap_dp_center(
        &mut ui,
        Rect::new(0.0, 0.0, 40.0, 40.0),
        2.0,
        t1 + 600_000_000,
    );
    assert_sheet_reset(&ui, "scrim tap");

    // 2. Dismiss via system Back (`on_back`).
    let t2 = 2_000_000_000;
    populate_sheet(&mut ui, t2);
    assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
    assert_sheet_reset(&ui, "on_back");

    // 3. Dismiss via downward swipe gesture on the sheet past the 400 ms deadzone.
    let t3 = 3_000_000_000;
    populate_sheet(&mut ui, t3);
    let sr = ui.chats().layout().sheet_rect.expect("sheet rect");
    let x = (sr.x + 24.0) * 2.0;
    let y0 = (sr.y + 12.0) * 2.0;
    ui.on_touch(TouchInput {
        action: TouchAction::Down,
        pointer_id: 0,
        x,
        y: y0,
        time_nanos: t3 + 600_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Move,
        pointer_id: 0,
        x,
        y: y0 + 360.0,
        time_nanos: t3 + 620_000_000,
    });
    ui.on_touch(TouchInput {
        action: TouchAction::Up,
        pointer_id: 0,
        x,
        y: y0 + 480.0,
        time_nanos: t3 + 640_000_000,
    });
    assert_sheet_reset(&ui, "swipe down");
}

#[test]
fn test_chats_empty_list_and_long_names_render_without_panic() {
    let (mut ui, me_id) = (MobileUi::new(), Uuid::new_v4());
    let empty = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(me_id)),
        ..AppStateSnapshot::default()
    };
    assert_eq!(run_frame(&mut ui, &empty).next_frame_ms, None);

    let long = "ОченьДлинноеНазваниеЧата".repeat(20);
    let mut g = sample_chat(Uuid::new_v4(), ChatKind::Group, &long);
    g.unread_count = 150;
    g.last_message_preview = Some("Длинное сообщение ".repeat(30));
    let mut dm = sample_chat(Uuid::new_v4(), ChatKind::Dm, &long);
    dm.peer_user_id = Some(Uuid::new_v4());
    let snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        me: Some(sample_me(me_id)),
        chats: vec![g, dm],
        ..AppStateSnapshot::default()
    };
    assert_eq!(run_frame(&mut ui, &snap).next_frame_ms, None);
}
