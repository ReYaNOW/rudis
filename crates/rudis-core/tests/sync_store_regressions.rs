use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{AppState, HttpClient, HttpError, SessionTokens, WsSyncEvent};
use rudis_proto::{
    ApiError, AuthTokensDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary,
    ErrorCode, MessageDto, MessagesPageResponse, ServerWsFrame, UserDto, UserKind,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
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
    }
}

fn make_chat_dto(
    id: Uuid,
    title: &str,
    last_msg_seq: i64,
    last_read_seq: i64,
    unread_count: u64,
    user_id: Uuid,
) -> ChatDto {
    ChatDto {
        id,
        kind: ChatKind::Group,
        title: Some(title.to_string()),
        members: vec![ChatMemberDto {
            user_id,
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            online: true,
            joined_at: Utc::now(),
            last_seen_at: None,
        }],
        last_msg_seq,
        last_event_seq: last_msg_seq,
        last_read_seq,
        unread_count,
        muted_until: None,
        last_message: None,
        active_call: None,
        created_at: Utc::now(),
    }
}

fn make_message(chat_id: Uuid, sender_id: Uuid, seq: i64, body: &str) -> MessageDto {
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
        created_at: Utc::now(),
        edited_at: None,
        deleted_at: None,
    }
}

#[test]
fn hello_ack_replay_does_not_double_count_unread() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(chat_id, "General", 5, 5, 0, alice_id)]);

    // Reconnect: server reports 2 unread messages (seq 6 and 7) already reflected in unread_count.
    state.apply_ws_sync_event(WsSyncEvent::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id,
            last_msg_seq: 7,
            last_event_seq: 7,
            unread_count: 2,
            resync_required: false,
        }],
        online_user_ids: Vec::new(),
        active_calls: Vec::new(),
        removed_chat_ids: Vec::new(),
        resync_chat_ids: Vec::new(),
    });

    assert_eq!(state.chats[&chat_id].unread_count, 2);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 7);

    // Server replays missed MessageCreated frames for seq 6 and seq 7.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 6,
        message: Box::new(make_message(chat_id, bob_id, 6, "missed 1")),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 7,
        message: Box::new(make_message(chat_id, bob_id, 7, "missed 2")),
    }));

    assert_eq!(
        state.chats[&chat_id].unread_count, 2,
        "replayed messages up to HelloAck.last_msg_seq must not double-count unread_count"
    );
    assert_eq!(state.messages_by_chat[&chat_id].len(), 2);
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("missed 2")
    );

    // A genuinely new live message past last_msg_seq must increment unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 8,
        message: Box::new(make_message(chat_id, bob_id, 8, "live 3")),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 3);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 8);

    // Own message past last_msg_seq must not increment unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 9,
        message: Box::new(make_message(chat_id, alice_id, 9, "own reply")),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 3);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 9);

    // Resync page replacement must preserve unread_count.
    state.apply_ws_sync_event(WsSyncEvent::MessagesResynced {
        chat_id,
        synced_event_seq: 9,
        page: MessagesPageResponse {
            messages: vec![make_message(chat_id, bob_id, 8, "live 3")],
            has_more_before: false,
            has_more_after: false,
        },
    });
    assert_eq!(state.chats[&chat_id].unread_count, 3);
}

#[derive(Clone)]
struct RefreshRaceState {
    refresh_entered: Arc<Notify>,
    release_refresh: Arc<Notify>,
    fail_refresh: bool,
}

async fn refresh_handler(
    State(state): State<RefreshRaceState>,
) -> (StatusCode, Json<serde_json::Value>) {
    state.refresh_entered.notify_one();
    state.release_refresh.notified().await;

    if state.fail_refresh {
        let err = ApiError::new(ErrorCode::Unauthorized, "refresh revoked");
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::to_value(err).expect("serialize ApiError")),
        );
    }

    let tokens = AuthTokensDto {
        access_token: "access-resurrected".to_string(),
        refresh_token: "refresh-resurrected".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    };
    (
        StatusCode::OK,
        Json(serde_json::to_value(tokens).expect("serialize AuthTokensDto")),
    )
}

async fn logout_handler() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn spawn_race_server(state: RefreshRaceState) -> String {
    let app = Router::new()
        .route("/api/v1/auth/refresh", post(refresh_handler))
        .route("/api/v1/auth/logout", post(logout_handler))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn logout_during_inflight_refresh_does_not_resurrect_tokens() {
    let refresh_entered = Arc::new(Notify::new());
    let release_refresh = Arc::new(Notify::new());
    let server_url = spawn_race_server(RefreshRaceState {
        refresh_entered: Arc::clone(&refresh_entered),
        release_refresh: Arc::clone(&release_refresh),
        fail_refresh: false,
    })
    .await;

    let client = HttpClient::new(&server_url).expect("create client");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "access-old".to_string(),
            refresh_token: "refresh-old".to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        }))
        .await;

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_clone = Arc::clone(&hook_calls);
    client
        .set_token_refresh_hook(Some(Arc::new(move |_| {
            hook_calls_clone.fetch_add(1, Ordering::SeqCst);
        })))
        .await;

    let refresh_client = client.clone();
    let refresh_task =
        tokio::spawn(async move { refresh_client.refresh_with_token("refresh-old").await });

    tokio::time::timeout(Duration::from_secs(5), refresh_entered.notified())
        .await
        .expect("refresh request should reach server");

    client.logout().await.expect("logout succeeds");
    release_refresh.notify_one();

    let refresh_res = tokio::time::timeout(Duration::from_secs(5), refresh_task)
        .await
        .expect("refresh task should complete")
        .expect("refresh task should not panic");

    assert!(
        matches!(refresh_res, Err(HttpError::NoSession)),
        "expected Err(HttpError::NoSession), got {refresh_res:?}"
    );
    assert!(
        client.tokens().await.is_none(),
        "in-flight refresh must not resurrect tokens after logout"
    );
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "on_token_refresh hook must not fire when epoch changed"
    );
}

#[tokio::test]
async fn relogin_during_inflight_failed_refresh_does_not_wipe_new_tokens() {
    let refresh_entered = Arc::new(Notify::new());
    let release_refresh = Arc::new(Notify::new());
    let server_url = spawn_race_server(RefreshRaceState {
        refresh_entered: Arc::clone(&refresh_entered),
        release_refresh: Arc::clone(&release_refresh),
        fail_refresh: true,
    })
    .await;

    let client = HttpClient::new(&server_url).expect("create client");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "access-old".to_string(),
            refresh_token: "refresh-old".to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        }))
        .await;

    let refresh_client = client.clone();
    let refresh_task =
        tokio::spawn(async move { refresh_client.refresh_with_token("refresh-old").await });

    tokio::time::timeout(Duration::from_secs(5), refresh_entered.notified())
        .await
        .expect("refresh request should reach server");

    let new_tokens = SessionTokens {
        access_token: "access-new-session".to_string(),
        refresh_token: "refresh-new-session".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    };
    client.set_tokens(Some(new_tokens.clone())).await;
    release_refresh.notify_one();

    let refresh_res = tokio::time::timeout(Duration::from_secs(5), refresh_task)
        .await
        .expect("refresh task should complete")
        .expect("refresh task should not panic");

    assert!(refresh_res.is_err());
    assert_eq!(
        client.tokens().await,
        Some(new_tokens),
        "failed stale refresh must not clear tokens installed by a newer epoch"
    );
}
