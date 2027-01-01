use chrono::{Duration, Utc};
use rudis_core::{AppState, WsSyncEvent};
use rudis_proto::{
    ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, MessageDto, MessagesPageResponse,
    ServerWsFrame, UserDto, UserKind,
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

fn make_chat_dto(
    id: Uuid,
    kind: ChatKind,
    title: Option<&str>,
    members: Vec<ChatMemberDto>,
    last_msg_seq: i64,
    last_message: Option<MessageDto>,
) -> ChatDto {
    ChatDto {
        id,
        kind,
        title: title.map(str::to_string),
        members,
        last_msg_seq,
        last_event_seq: last_msg_seq,
        last_read_seq: last_msg_seq,
        unread_count: 0,
        muted_until: None,
        last_message,
        active_call: None,
        created_at: Utc::now(),
    }
}

fn make_message(
    chat_id: Uuid,
    sender_id: Uuid,
    seq: i64,
    body: &str,
    created_at: chrono::DateTime<Utc>,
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
fn ws_message_edited_updates_preview_only_for_latest_message() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t1 = Utc::now() - Duration::seconds(30);
    let t2 = Utc::now() - Duration::seconds(10);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(
        chat_id,
        ChatKind::Group,
        Some("General"),
        vec![
            make_member(alice_id, "alice", "Alice", ChatMemberRole::Owner),
            make_member(bob_id, "bob", "Bob", ChatMemberRole::Member),
        ],
        0,
        None,
    )]);

    let msg1 = make_message(chat_id, alice_id, 1, "first", t1);
    let msg1_id = msg1.id;
    let msg2 = make_message(chat_id, bob_id, 2, "second", t2);
    let msg2_id = msg2.id;

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(msg1),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(msg2),
    }));

    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Bob: second")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t2));

    // Editing the latest message updates the chat preview.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 3,
        message_id: msg2_id,
        body: "second edited".to_string(),
        edited_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Bob: second edited")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t2));

    // Editing an older message must not clobber the chat preview.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 4,
        message_id: msg1_id,
        body: "first edited".to_string(),
        edited_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Bob: second edited")
    );
    assert_eq!(
        state.messages_by_chat[&chat_id]
            .iter()
            .find(|m| m.id == msg1_id)
            .map(|m| m.body.as_str()),
        Some("first edited")
    );
}

#[test]
fn ws_message_deleted_rolls_back_preview_and_timestamp_or_clears_to_none() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t1 = Utc::now() - Duration::seconds(60);
    let t2 = Utc::now() - Duration::seconds(30);
    let t3 = Utc::now() - Duration::seconds(10);

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(
        chat_id,
        ChatKind::Dm,
        None,
        vec![
            make_member(alice_id, "alice", "Alice", ChatMemberRole::Member),
            make_member(bob_id, "bob", "Bob", ChatMemberRole::Member),
        ],
        0,
        None,
    )]);

    let msg1 = make_message(chat_id, alice_id, 1, "hello", t1);
    let msg1_id = msg1.id;
    let msg2 = make_message(chat_id, bob_id, 2, "middle", t2);
    let msg2_id = msg2.id;
    let msg3 = make_message(chat_id, bob_id, 3, "latest", t3);
    let msg3_id = msg3.id;

    for (seq, msg) in [(1, msg1), (2, msg2), (3, msg3)] {
        state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: seq,
            message: Box::new(msg),
        }));
    }

    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("latest")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t3));

    // Deleting a non-latest message must preserve the current latest preview and timestamp.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 4,
        message_id: msg2_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("latest")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t3));

    // Deleting the latest message skips already-deleted msg2 and rolls back to msg1.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 5,
        message_id: msg3_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Вы: hello")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t1));

    // Editing msg1 (now the latest non-deleted message) keeps the preview in sync.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 6,
        message_id: msg1_id,
        body: "hello updated".to_string(),
        edited_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("Вы: hello updated")
    );

    // Deleting the last remaining non-deleted message clears preview and timestamp to None.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 7,
        message_id: msg1_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].last_message_preview, None);
    assert_eq!(state.chats[&chat_id].last_message_at, None);
}

#[test]
fn ws_message_edited_and_deleted_in_historical_window_do_not_clobber_head_preview() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let t_old = Utc::now() - Duration::seconds(120);
    let t_head = Utc::now() - Duration::seconds(5);

    let head_msg = make_message(chat_id, bob_id, 10, "head message", t_head);
    let old_1 = make_message(chat_id, alice_id, 1, "old 1", t_old);
    let old_2 = make_message(chat_id, bob_id, 2, "old 2", t_old + Duration::seconds(1));
    let old_2_id = old_2.id;

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(
        chat_id,
        ChatKind::Dm,
        None,
        vec![
            make_member(alice_id, "alice", "Alice", ChatMemberRole::Member),
            make_member(bob_id, "bob", "Bob", ChatMemberRole::Member),
        ],
        10,
        Some(head_msg),
    )]);

    state.replace_chat_messages(
        chat_id,
        MessagesPageResponse {
            messages: vec![old_1, old_2],
            has_more_before: false,
            has_more_after: true,
        },
    );

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 11,
        message_id: old_2_id,
        body: "old 2 edited".to_string(),
        edited_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("head message")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t_head));

    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 12,
        message_id: old_2_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("head message")
    );
    assert_eq!(state.chats[&chat_id].last_message_at, Some(t_head));
}
