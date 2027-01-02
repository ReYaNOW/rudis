use super::*;
use crate::Modifiers;
use rudis_draw::TextureIds;
use rudis_text::{BitmapEmojiRaster, EmptyFallback};

const TEST_SCALE: f32 = 1.333;

fn make_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(EmptyFallback),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn make_chat(id: Uuid, kind: ChatKind, title: &str, preview: Option<&str>) -> ChatSummaryView {
    ChatSummaryView {
        id,
        kind,
        title: title.to_string(),
        raw_title: None,
        peer_user_id: None,
        peer_online: false,
        member_count: if kind == ChatKind::Group { 4 } else { 2 },
        my_role: None,
        last_msg_seq: 1,
        last_read_seq: 1,
        unread_count: 0,
        muted_until: None,
        last_message_preview: preview.map(str::to_string),
        last_message_at: None,
        active_call_id: None,
    }
}

fn left_press(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

fn left_release(x_dp: f32, y_dp: f32) -> UiInputEvent {
    UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }
}

fn rect_center(rect: Rect) -> (f32, f32) {
    (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
}

fn make_many_chats(count: usize) -> AppStateSnapshot {
    let chats = (0..count)
        .map(|i| {
            make_chat(
                Uuid::from_u128((i + 1) as u128),
                if i < count / 3 {
                    ChatKind::Group
                } else {
                    ChatKind::Dm
                },
                &format!("Чат {i}"),
                Some(&format!("Сообщение {i}")),
            )
        })
        .collect();
    AppStateSnapshot {
        chats,
        ..AppStateSnapshot::default()
    }
}

#[test]
fn scrollbar_drag_swallows_release_click_and_moves_scroll() {
    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 420.0);
    let snapshot = make_many_chats(20);
    let mut sidebar = SidebarState::new();
    let mut ts = make_text_system();

    sidebar.compute_layout(&snapshot, panel, TEST_SCALE);
    assert!(sidebar.scroll.max_scroll_dp() > 0.0);

    let vp = sidebar.layout().list_viewport_rect;
    let geom = sidebar
        .scroll
        .geometry(vp, TEST_SCALE)
        .expect("overflowing list should expose scrollbar geometry");
    let (thumb_x, thumb_y) = rect_center(geom.thumb_rect);

    let (actions, outcome) = sidebar.handle_event(
        &left_press(thumb_x, thumb_y),
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
    assert!(sidebar.scroll.is_dragging());

    let (actions, outcome) = sidebar.handle_event(
        &UiInputEvent::MouseMove {
            x_dp: thumb_x,
            y_dp: thumb_y + 80.0,
        },
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
    assert!(sidebar.scroll.offset_dp(TEST_SCALE) > 0.0);

    // Releasing over a header button or chat row after scrollbar drag must be swallowed.
    let (btn_x, btn_y) = rect_center(sidebar.layout().new_dm_rect);
    let (actions, outcome) = sidebar.handle_event(
        &left_release(btn_x, btn_y),
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
    assert!(!sidebar.scroll.is_dragging());

    // Losing window focus during an active scrollbar drag must also end the drag.
    let geom = sidebar
        .scroll
        .geometry(vp, TEST_SCALE)
        .expect("scrollbar geometry after scroll");
    let (tx, ty) = rect_center(geom.thumb_rect);
    sidebar.handle_event(&left_press(tx, ty), &snapshot, &mut ts, panel, TEST_SCALE);
    assert!(sidebar.scroll.is_dragging());

    sidebar.handle_event(
        &UiInputEvent::FocusChanged(false),
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(!sidebar.scroll.is_dragging());
}

#[test]
fn search_input_resets_scroll_to_top() {
    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 420.0);
    let snapshot = make_many_chats(20);
    let mut sidebar = SidebarState::new();
    let mut ts = make_text_system();

    sidebar.compute_layout(&snapshot, panel, TEST_SCALE);
    let (vp_x, vp_y) = rect_center(sidebar.layout().list_viewport_rect);
    sidebar.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 240.0,
            x_dp: vp_x,
            y_dp: vp_y,
        },
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    sidebar.scroll.settle();
    assert!(sidebar.scroll.offset_dp(TEST_SCALE) > 0.0);

    let (sx, sy) = rect_center(sidebar.layout().search_rect);
    sidebar.handle_event(&left_press(sx, sy), &snapshot, &mut ts, panel, TEST_SCALE);
    sidebar.handle_event(&left_release(sx, sy), &snapshot, &mut ts, panel, TEST_SCALE);
    assert!(sidebar.search_input.is_focused());

    let (actions, outcome) = sidebar.handle_event(
        &UiInputEvent::Text("Чат 1".to_string()),
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
    assert!(sidebar.scroll.offset_dp(TEST_SCALE).abs() < 1e-4);
    assert!(sidebar.scroll.target_dp().abs() < 1e-4);
    assert!(!sidebar.layout().chat_rows.is_empty());
    assert!(sidebar.layout().chat_rows.len() < snapshot.chats.len());
}

#[test]
fn filtered_chats_matches_cyrillic_case_insensitively_preview_and_empty() {
    let alpha_id = Uuid::from_u128(1);
    let dev_id = Uuid::from_u128(2);
    let ivan_id = Uuid::from_u128(3);
    let design_id = Uuid::from_u128(4);

    let snapshot = AppStateSnapshot {
        chats: vec![
            make_chat(
                alpha_id,
                ChatKind::Group,
                "Проект Альфа",
                Some("Обсуждение релиза"),
            ),
            make_chat(dev_id, ChatKind::Group, "Разработка", None),
            make_chat(
                ivan_id,
                ChatKind::Dm,
                "Иван Петров",
                Some("Привет, созвон?"),
            ),
            make_chat(design_id, ChatKind::Dm, "Design Team", Some("Figma link")),
        ],
        ..AppStateSnapshot::default()
    };

    let mut sidebar = SidebarState::new();
    assert_eq!(sidebar.filtered_chats(&snapshot).len(), 4);

    sidebar.search_input.set_value("   ");
    assert_eq!(sidebar.filtered_chats(&snapshot).len(), 4);

    sidebar.search_input.set_value("ПРОЕКТ");
    let matched: Vec<Uuid> = sidebar
        .filtered_chats(&snapshot)
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(matched, vec![alpha_id]);

    sidebar.search_input.set_value("  иван  ");
    let matched: Vec<Uuid> = sidebar
        .filtered_chats(&snapshot)
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(matched, vec![ivan_id]);

    sidebar.search_input.set_value("СОЗВОН");
    let matched: Vec<Uuid> = sidebar
        .filtered_chats(&snapshot)
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(matched, vec![ivan_id]);

    sidebar.search_input.set_value("design");
    let matched: Vec<Uuid> = sidebar
        .filtered_chats(&snapshot)
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(matched, vec![design_id]);

    sidebar.search_input.set_value("несуществующий");
    assert!(sidebar.filtered_chats(&snapshot).is_empty());

    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 500.0);
    sidebar.compute_layout(&snapshot, panel, TEST_SCALE);
    assert!(sidebar.layout().chat_rows.is_empty());
}

#[test]
fn selecting_group_and_dm_chats_and_section_order() {
    let dm_id = Uuid::from_u128(10);
    let group_id = Uuid::from_u128(20);
    let snapshot = AppStateSnapshot {
        chats: vec![
            make_chat(dm_id, ChatKind::Dm, "Анна", None),
            make_chat(group_id, ChatKind::Group, "Команда", None),
        ],
        ..AppStateSnapshot::default()
    };

    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 500.0);
    let mut sidebar = SidebarState::new();
    let mut ts = make_text_system();

    sidebar.compute_layout(&snapshot, panel, TEST_SCALE);
    let group_rect = sidebar
        .layout()
        .chat_rows
        .iter()
        .find(|(id, _)| *id == group_id)
        .map(|(_, r)| *r)
        .expect("group row rect");
    let dm_rect = sidebar
        .layout()
        .chat_rows
        .iter()
        .find(|(id, _)| *id == dm_id)
        .map(|(_, r)| *r)
        .expect("dm row rect");
    assert!(
        group_rect.y < dm_rect.y,
        "Groups section must be laid out above Direct Messages"
    );

    let (gx, gy) = rect_center(group_rect);
    let (actions, outcome) =
        sidebar.handle_event(&left_press(gx, gy), &snapshot, &mut ts, panel, TEST_SCALE);
    assert_eq!(outcome, SidebarOutcome::None);
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::SelectChat {
            chat_id: Some(group_id),
        })]
    );

    let (dx, dy) = rect_center(dm_rect);
    let (actions, outcome) =
        sidebar.handle_event(&left_press(dx, dy), &snapshot, &mut ts, panel, TEST_SCALE);
    assert_eq!(outcome, SidebarOutcome::None);
    assert_eq!(
        actions,
        vec![UiAction::Core(CoreCommand::SelectChat {
            chat_id: Some(dm_id),
        })]
    );
}

#[test]
fn header_and_profile_buttons_emit_outcomes_and_actions_and_cancel_outside() {
    let snapshot = AppStateSnapshot::default();
    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 500.0);
    let mut sidebar = SidebarState::new();
    let mut ts = make_text_system();
    sidebar.compute_layout(&snapshot, panel, TEST_SCALE);

    let click_rect = |sb: &mut SidebarState, ts: &mut TextSystem, rect: Rect| {
        let (x, y) = rect_center(rect);
        let (a1, o1) = sb.handle_event(&left_press(x, y), &snapshot, ts, panel, TEST_SCALE);
        assert!(a1.is_empty());
        assert_eq!(o1, SidebarOutcome::None);
        sb.handle_event(&left_release(x, y), &snapshot, ts, panel, TEST_SCALE)
    };

    let layout = sidebar.layout().clone();
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.new_dm_rect),
        (Vec::new(), SidebarOutcome::OpenNewDm)
    );
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.new_group_rect),
        (Vec::new(), SidebarOutcome::OpenNewGroup)
    );
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.settings_rect),
        (Vec::new(), SidebarOutcome::OpenSettings)
    );
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.profile_rect),
        (Vec::new(), SidebarOutcome::OpenProfile)
    );
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.mute_rect),
        (
            vec![UiAction::Core(CoreCommand::SetMuted(true))],
            SidebarOutcome::None
        )
    );
    assert_eq!(
        click_rect(&mut sidebar, &mut ts, layout.deafen_rect),
        (
            vec![UiAction::Core(CoreCommand::SetDeafened(true))],
            SidebarOutcome::None
        )
    );

    // Pressing on a button and releasing outside cancels the click.
    let (bx, by) = rect_center(layout.new_dm_rect);
    sidebar.handle_event(&left_press(bx, by), &snapshot, &mut ts, panel, TEST_SCALE);
    let (actions, outcome) = sidebar.handle_event(
        &left_release(panel.right() + 50.0, panel.bottom() + 50.0),
        &snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
}

#[test]
fn negative_empty_list_click_and_scroll_when_content_fits() {
    let panel = Rect::new(0.0, 0.0, SIDEBAR_WIDTH_DP, 600.0);
    let empty_snapshot = AppStateSnapshot::default();
    let mut sidebar = SidebarState::new();
    let mut ts = make_text_system();

    sidebar.compute_layout(&empty_snapshot, panel, TEST_SCALE);
    assert!(sidebar.layout().chat_rows.is_empty());
    assert!(sidebar.scroll.max_scroll_dp().abs() < 1e-4);

    let (vp_x, vp_y) = rect_center(sidebar.layout().list_viewport_rect);
    let (actions, outcome) = sidebar.handle_event(
        &left_press(vp_x, vp_y),
        &empty_snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);

    // Content smaller than viewport must not scroll.
    let small_snapshot = make_many_chats(2);
    sidebar.compute_layout(&small_snapshot, panel, TEST_SCALE);
    assert!(sidebar.scroll.max_scroll_dp().abs() < 1e-4);
    sidebar.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 200.0,
            x_dp: vp_x,
            y_dp: vp_y,
        },
        &small_snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    sidebar.scroll.settle();
    assert!(sidebar.scroll.offset_dp(TEST_SCALE).abs() < 1e-4);
    assert!(sidebar.scroll.target_dp().abs() < 1e-4);

    // Scrolling outside the list viewport (e.g. over the header) must be ignored even when overflowing.
    let big_snapshot = make_many_chats(20);
    sidebar.compute_layout(&big_snapshot, panel, TEST_SCALE);
    assert!(sidebar.scroll.max_scroll_dp() > 0.0);
    sidebar.handle_event(
        &UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 120.0,
            x_dp: 20.0,
            y_dp: 10.0,
        },
        &big_snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(sidebar.scroll.target_dp().abs() < 1e-4);

    // Clicking completely outside panel_rect must be ignored.
    let (actions, outcome) = sidebar.handle_event(
        &left_press(panel.right() + 100.0, panel.bottom() + 100.0),
        &big_snapshot,
        &mut ts,
        panel,
        TEST_SCALE,
    );
    assert!(actions.is_empty());
    assert_eq!(outcome, SidebarOutcome::None);
}

#[test]
fn initials_for_handles_cyrillic_latin_and_empty() {
    assert_eq!(initials_for("Иван Петров"), "ИП");
    assert_eq!(initials_for("Алиса"), "АЛ");
    assert_eq!(initials_for("Rudis Team"), "RT");
    assert_eq!(initials_for("   "), "?");
    assert_eq!(initials_for(""), "?");
}
