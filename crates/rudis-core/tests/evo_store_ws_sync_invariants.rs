//! Pure, deterministic, mock-free regression tests for `AppState` + `ws_sync` invariants (F1–F3).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use rudis_core::{AppState, HelloSyncPlan, WsSyncEvent, compute_hello_sync_plan};
use rudis_proto::{
    ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary, MessageDto,
    MessagesPageResponse, ReactionDto, ServerWsFrame, UserDto, UserKind,
};
use uuid::Uuid;

fn make_user(id: Uuid, username: &str, display_name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: Utc::now(),
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn make_member(
    user_id: Uuid,
    username: &str,
    display_name: &str,
    role: ChatMemberRole,
) -> ChatMemberDto {
    ChatMemberDto {
        user_id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        role,
        online: true,
        joined_at: Utc::now(),
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn make_dm_chat(
    chat_id: Uuid,
    alice_id: Uuid,
    bob_id: Uuid,
    last_msg_seq: i64,
    last_event_seq: i64,
    last_read_seq: i64,
    unread_count: u64,
) -> ChatDto {
    ChatDto {
        id: chat_id,
        kind: ChatKind::Dm,
        title: None,
        members: vec![
            make_member(alice_id, "alice", "Alice", ChatMemberRole::Member),
            make_member(bob_id, "bob", "Bob", ChatMemberRole::Member),
        ],
        last_msg_seq,
        last_event_seq,
        last_read_seq,
        unread_count,
        muted_until: None,
        last_message: None,
        active_call: None,
        created_at: Utc::now(),
    }
}

fn make_message(
    chat_id: Uuid,
    sender_id: Uuid,
    seq: i64,
    body: &str,
    created_at: DateTime<Utc>,
) -> MessageDto {
    MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq,
        sender_id,
        client_msg_id: Uuid::new_v4(),
        reply_to_id: None,
        body: body.to_string(),
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at,
        edited_at: None,
        deleted_at: None,
    }
}

#[test]
fn f1_late_message_created_does_not_clobber_edited_body_reactions_or_preview() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t0 = Utc::now() - Duration::seconds(60);
    let t_edit_new = t0 + Duration::seconds(20);
    let t_edit_old = t0 + Duration::seconds(10);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 0, 0, 0, 0)]);

    let original = make_message(chat_id, bob_id, 1, "original body", t0);
    let msg_id = original.id;

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(original.clone()),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 2,
        message_id: msg_id,
        body: "edited body v2".to_string(),
        edited_at: t_edit_new,
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::ReactionAdded {
        chat_id,
        event_seq: 3,
        message_id: msg_id,
        user_id: alice_id,
        emoji: "👍".to_string(),
    }));

    // Duplicate/late MessageCreated with stale unedited body and empty reactions must not clobber.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(original.clone()),
    }));

    // Late HTTP send ack with stale unedited body must also not clobber.
    state.on_send_message_ack(original);

    // Out-of-order older MessageEdited must not roll back a newer edit.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 4,
        message_id: msg_id,
        body: "stale edit v1".to_string(),
        edited_at: t_edit_old,
    }));

    let stored = state.messages_by_chat[&chat_id]
        .iter()
        .find(|m| m.id == msg_id)
        .expect("message must remain stored");
    assert_eq!(stored.body, "edited body v2");
    assert_eq!(stored.edited_at, Some(t_edit_new));
    assert_eq!(
        stored.reactions,
        vec![ReactionDto {
            emoji: "👍".to_string(),
            user_ids: vec![alice_id],
        }]
    );
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("edited body v2")
    );
    assert_eq!(state.chats[&chat_id].unread_count, 1);
}

#[test]
fn f1_late_message_created_and_edit_do_not_resurrect_deleted_message() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t1 = Utc::now() - Duration::seconds(60);
    let t2 = Utc::now() - Duration::seconds(30);
    let t_del = Utc::now() - Duration::seconds(10);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 0, 0, 0, 0)]);

    let msg1 = make_message(chat_id, alice_id, 1, "keep me", t1);
    let msg2 = make_message(chat_id, bob_id, 2, "delete me", t2);
    let msg2_id = msg2.id;

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(msg1),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(msg2.clone()),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 3,
        message_id: msg2_id,
        deleted_at: t_del,
    }));

    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Вы: keep me")
    );
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // Late duplicate MessageCreated must NOT resurrect the tombstone or clobber rolled-back preview.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(msg2),
    }));
    // Late MessageEdited after MessageDeleted must also be ignored.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 4,
        message_id: msg2_id,
        body: "ghost edit after delete".to_string(),
        edited_at: Utc::now(),
    }));

    let deleted = state.messages_by_chat[&chat_id]
        .iter()
        .find(|m| m.id == msg2_id)
        .expect("tombstone must remain in timeline");
    assert_eq!(deleted.deleted_at, Some(t_del));
    assert!(deleted.body.is_empty());
    assert!(deleted.attachments.is_empty());
    assert!(deleted.reactions.is_empty());
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Вы: keep me")
    );
    assert_eq!(state.chats[&chat_id].unread_count, 0);
}

#[test]
fn f1_out_of_order_edit_and_delete_before_message_created_are_applied() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t1 = Utc::now() - Duration::seconds(40);
    let t2 = Utc::now() - Duration::seconds(20);
    let t_edit = t1 + Duration::seconds(5);
    let t_del = t2 + Duration::seconds(5);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 0, 0, 0, 0)]);

    let msg_edited_first = make_message(chat_id, bob_id, 1, "original 1", t1);
    let msg_deleted_first = make_message(chat_id, bob_id, 2, "original 2", t2);

    // Out-of-order MessageEdited arrives before MessageCreated.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 2,
        message_id: msg_edited_first.id,
        body: "edited before create".to_string(),
        edited_at: t_edit,
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(msg_edited_first.clone()),
    }));

    let m1 = state.messages_by_chat[&chat_id]
        .iter()
        .find(|m| m.id == msg_edited_first.id)
        .expect("m1 stored");
    assert_eq!(m1.body, "edited before create");
    assert_eq!(m1.edited_at, Some(t_edit));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("edited before create")
    );
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // Out-of-order MessageDeleted arrives before MessageCreated.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 4,
        message_id: msg_deleted_first.id,
        deleted_at: t_del,
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 3,
        message: Box::new(msg_deleted_first.clone()),
    }));

    let m2 = state.messages_by_chat[&chat_id]
        .iter()
        .find(|m| m.id == msg_deleted_first.id)
        .expect("m2 stored as tombstone");
    assert_eq!(m2.deleted_at, Some(t_del));
    assert!(m2.body.is_empty());
    assert_eq!(state.chats[&chat_id].last_msg_seq, 2);
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("edited before create")
    );
    assert_eq!(
        state.chats[&chat_id].unread_count, 1,
        "message already deleted out-of-order must not increment unread_count"
    );
}

#[test]
fn f2_resync_page_newer_than_chats_snapshot_updates_unread_without_live_double_count() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t10 = Utc::now() - Duration::seconds(30);
    let t11 = Utc::now() - Duration::seconds(20);
    let t12 = Utc::now() - Duration::seconds(10);
    let t13 = Utc::now() - Duration::seconds(5);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));

    // Step 1: GET /chats snapshot at seq=10 (all read).
    state.apply_ws_sync_event(WsSyncEvent::ChatsReloaded(vec![make_dm_chat(
        chat_id, alice_id, bob_id, 10, 10, 10, 0,
    )]));

    // Step 2: Between GET /chats and GET /chats/{id}/messages, Bob sends seq=11 and Alice sends seq=12.
    let m10 = make_message(chat_id, bob_id, 10, "already read", t10);
    let m11 = make_message(chat_id, bob_id, 11, "created during resync gap", t11);
    let m12 = make_message(chat_id, alice_id, 12, "own message during gap", t12);
    state.apply_ws_sync_event(WsSyncEvent::MessagesResynced {
        chat_id,
        synced_event_seq: 10,
        page: MessagesPageResponse {
            messages: vec![m10, m11.clone(), m12.clone()],
            has_more_before: false,
            has_more_after: false,
        },
    });

    assert_eq!(state.chats[&chat_id].last_msg_seq, 12);
    assert_eq!(
        state.chats[&chat_id].unread_count, 1,
        "peer message in resync page past ChatsReloaded.last_msg_seq must increment unread_count"
    );
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Вы: own message during gap")
    );

    // Step 3: Live WS frames for m11 and m12 arrive after resync; unread_count must not double-count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 11,
        message: Box::new(m11),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 12,
        message: Box::new(m12),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // Step 4: A genuinely newer live message seq=13 increments unread_count to 2.
    let m13 = make_message(chat_id, bob_id, 13, "subsequent live msg", t13);
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 13,
        message: Box::new(m13),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 2);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 13);
}

#[test]
fn f3_hello_ack_replayed_message_deleted_does_not_double_subtract_unread() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t6 = Utc::now() - Duration::seconds(30);
    let t7 = Utc::now() - Duration::seconds(20);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 5, 5, 5, 0)]);

    let m6 = make_message(chat_id, bob_id, 6, "unread 6", t6);
    let m7 = make_message(chat_id, bob_id, 7, "unread 7", t7);
    let m6_id = m6.id;
    let m7_id = m7.id;

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 6,
        message: Box::new(m6),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 7,
        message: Box::new(m7),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 2);

    // Reconnect: while offline, Bob deleted m6 at event_seq=8.
    // Server HelloAck already reflects unread_count=1 at last_event_seq=8.
    state.apply_ws_sync_event(WsSyncEvent::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id,
            last_event_seq: 8,
            last_msg_seq: 7,
            unread_count: 1,
            resync_required: false,
        }],
        online_user_ids: Vec::new(),
        active_calls: Vec::new(),
        removed_chat_ids: Vec::new(),
        resync_chat_ids: Vec::new(),
    });
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // Replayed MessageDeleted (event_seq=8 <= HelloAck.last_event_seq=8) must NOT subtract again.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 8,
        message_id: m6_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].unread_count, 1,
        "replayed MessageDeleted already reflected in HelloAck.unread_count must not double-subtract"
    );

    // A new live MessageDeleted (event_seq=9 > 8) for m7 MUST decrement unread_count to 0.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 9,
        message_id: m7_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 0);
}

#[test]
fn f3_hello_ack_zero_unread_advances_last_read_seq_for_later_deletes() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t6 = Utc::now() - Duration::seconds(30);
    let t7 = Utc::now() - Duration::seconds(10);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 5, 5, 5, 0)]);

    let m6 = make_message(chat_id, bob_id, 6, "read on another device", t6);
    let m6_id = m6.id;
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 6,
        message: Box::new(m6),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // Another device read everything while offline; HelloAck reports unread_count=0 at last_msg_seq=6.
    state.apply_ws_sync_event(WsSyncEvent::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id,
            last_event_seq: 6,
            last_msg_seq: 6,
            unread_count: 0,
            resync_required: false,
        }],
        online_user_ids: Vec::new(),
        active_calls: Vec::new(),
        removed_chat_ids: Vec::new(),
        resync_chat_ids: Vec::new(),
    });
    assert_eq!(state.chats[&chat_id].last_read_seq, 6);
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // New unread message m7 arrives -> unread_count = 1.
    let m7 = make_message(chat_id, bob_id, 7, "new unread", t7);
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 7,
        message: Box::new(m7),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // Bob deletes already-read m6 live at event_seq=8 -> unread_count must stay 1.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 8,
        message_id: m6_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);
}

#[test]
fn negative_cases_unknown_delete_zero_unread_no_underflow_and_hello_sync_plan() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let now = Utc::now();

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_dm_chat(chat_id, alice_id, bob_id, 1, 1, 0, 0)]);

    let m1 = make_message(chat_id, bob_id, 1, "existing with zero unread", now);
    let m1_id = m1.id;
    state.replace_chat_messages(
        chat_id,
        MessagesPageResponse {
            messages: vec![m1],
            has_more_before: false,
            has_more_after: false,
        },
    );

    // Deleting a nonexistent message ID must not panic or underflow unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 2,
        message_id: Uuid::new_v4(),
        deleted_at: now,
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // Deleting an unread-seq message when unread_count is already 0 must saturate at 0.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 3,
        message_id: m1_id,
        deleted_at: now,
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // Pure HelloSyncPlan invariants: removed chats sorted, resync triggered on missing/ahead/flag.
    let kept_ok = Uuid::new_v4();
    let kept_resync_flag = Uuid::new_v4();
    let kept_ahead = Uuid::new_v4();
    let new_chat = Uuid::new_v4();
    let removed_a = Uuid::new_v4();
    let removed_b = Uuid::new_v4();

    let mut cursors = BTreeMap::new();
    cursors.insert(kept_ok, 10);
    cursors.insert(kept_resync_flag, 10);
    cursors.insert(kept_ahead, 15);
    cursors.insert(removed_a, 3);
    cursors.insert(removed_b, 4);

    let ack = vec![
        ChatSyncSummary {
            chat_id: kept_ok,
            last_event_seq: 12,
            last_msg_seq: 12,
            unread_count: 2,
            resync_required: false,
        },
        ChatSyncSummary {
            chat_id: kept_resync_flag,
            last_event_seq: 20,
            last_msg_seq: 20,
            unread_count: 1,
            resync_required: true,
        },
        ChatSyncSummary {
            chat_id: kept_ahead,
            last_event_seq: 10,
            last_msg_seq: 10,
            unread_count: 0,
            resync_required: false,
        },
        ChatSyncSummary {
            chat_id: new_chat,
            last_event_seq: 1,
            last_msg_seq: 1,
            unread_count: 1,
            resync_required: false,
        },
    ];

    let mut expected_removed = vec![removed_a, removed_b];
    expected_removed.sort();

    let plan = compute_hello_sync_plan(&cursors, &ack);
    assert_eq!(
        plan,
        HelloSyncPlan {
            removed_chat_ids: expected_removed,
            resync_chat_ids: vec![kept_resync_flag, kept_ahead, new_chat],
        }
    );
}
