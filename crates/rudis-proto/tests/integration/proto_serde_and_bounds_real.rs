use std::collections::BTreeMap;

use chrono::{DateTime, TimeZone, Utc};
use rudis_proto::{
    ALLOWED_TARGETS, AddChatMemberRequest, AddFavoriteGifRequest, AdminDiagnosticReportDetailDto,
    AdminDiagnosticReportSummaryDto, AdminDiagnosticReportsResponse, AdminOverviewDto,
    AdminSettingsDto, AdminTelemetryErrorItemDto, AdminTelemetryEventDto,
    AdminTelemetryEventsResponse, AdminTelemetrySummaryDto, ApiError, AppVersion, AttachmentDto,
    AttachmentKind, AttachmentUploadMode, AttachmentUploadQuery, AuthResponse, AuthTokensDto,
    CALL_TELEMETRY_MAX_RTT_MS, CallDto, CallKind, CallParticipantDto, CallParticipantState,
    CallStatus, CallSummaryDto, CallTokenResponse, ChatDto, ChatKind, ChatMemberChangeKind,
    ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame, CreateDmRequest,
    CreateGroupRequest, CreateInviteRequest, CreateInviteResponse, DEFAULT_MAX_ATTACHMENT_BYTES,
    DEFAULT_MESSAGES_LIMIT, DEFAULT_SEARCH_LIMIT, DependencyStatus, DiagnosticReportKind,
    DiagnosticReportRequest, DiagnosticReportResponse, EditMessageRequest, ErrorCode,
    FavoriteGifDto, GifCategoriesResponse, GifCategoryDto, GifItemDto, GifSearchResponse,
    GuestLoginRequest, HealthResponse, ImportGifRequest, ImportStickerRequest, InviteDto,
    LOCAL_ARTIFACT_PREFIX, LinkPreviewBatchRequest, LinkPreviewBatchResponse, LinkPreviewDto,
    LoginRequest, LogoutRequest, MAX_ARTIFACT_BYTES, MAX_ATTACHMENT_BYTES_SETTING,
    MAX_ATTACHMENTS_PER_MSG, MAX_DEVICE_LABEL_LEN, MAX_EMOJI_LEN, MAX_FILENAME_LEN,
    MAX_GROUP_TITLE_LEN, MAX_INVITE_CODE_LEN, MAX_MESSAGE_LEN, MAX_MESSAGES_LIMIT,
    MAX_PASSWORD_BYTES, MAX_RELEASE_NOTES_BYTES, MAX_SEARCH_LIMIT, MAX_SEARCH_QUERY_LEN,
    MAX_USERNAME_LEN, MIC_GAIN_MAX, MIC_GAIN_MAX_PERMILLE, MIC_GAIN_MIN,
    MIN_ATTACHMENT_BYTES_SETTING, MIN_INVITE_CODE_LEN, MIN_PASSWORD_BYTES, MIN_USERNAME_LEN,
    ManifestValidationError, MarkReadRequest, MarkReadResponse, MessageDto, MessagesPageResponse,
    MessagesQuery, MuteChatRequest, PROTO_VERSION, ReactionDto, ReadyResponse, RefreshRequest,
    RegisterRequest, RotateStaticInviteResponse, SearchMessagesQuery, SearchMessagesResponse,
    SendMessageRequest, ServerInfoDto, ServerWsFrame, StartCallRequest, StartCallResponse,
    StickerItemDto, StickerSearchResponse, TelemetryBatchRequest, TelemetryBatchResponse,
    TelemetryEventInput, TelemetryEventKind, UpdateAdminSettingsRequest, UpdateAdminUserRequest,
    UpdateCallStateRequest, UpdateChatRequest, UpdateEvaluation, UpdateManifestDto,
    UpdateProfileRequest, UpdateRemoteAudioRequest, UpdateRemoteAudioResponse, UpdateTargetDto,
    UpgradeGuestRequest, UserDto, UserKind, UserSummaryDto, VAD_THRESHOLD_MAX_DB,
    VAD_THRESHOLD_MAX_TENTHS, VAD_THRESHOLD_MIN_DB, VAD_THRESHOLD_MIN_TENTHS, ValidationError,
    WS_CAP_CALL_TELEMETRY, WS_CAP_USER_UPDATED, WsTicketResponse, canonicalize_invite_code,
    canonicalize_username, evaluate_update, is_single_emoji_cluster, mic_gain_permille_to_f32,
    mic_gain_to_permille, normalize_release_notes, sanitize_filename, vad_db_to_tenths,
    vad_tenths_to_db, validate_artifact_filename, validate_device_label,
    validate_diagnostic_report, validate_display_name, validate_group_title,
    validate_max_attachment_bytes, validate_message_body, validate_password,
    validate_reaction_emoji, validate_telemetry_event, validation::MAX_DISPLAY_NAME_LEN,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

const VALID_SHA_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VALID_SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn sample_ts() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 31, 16, 30, 0).unwrap()
}

fn roundtrip_eq<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_string(value).unwrap();
    let back: T = serde_json::from_str(&json).unwrap();
    assert_eq!(&back, value);
}

fn inject_unknown_fields(value: &mut Value) {
    if let Value::Object(map) = value {
        map.insert("future_field".to_owned(), json!(123));
        map.insert(
            "nested".to_owned(),
            json!({ "x": true, "y": [1, "two", null] }),
        );
        map.insert("future_flag".to_owned(), json!(false));
    }
}

fn assert_forward_compat<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let mut json_val = serde_json::to_value(value).unwrap();
    inject_unknown_fields(&mut json_val);
    let back: T = serde_json::from_value(json_val).unwrap();
    assert_eq!(&back, value);
}

fn sample_attachment(chat_id: Uuid, user_id: Uuid) -> AttachmentDto {
    AttachmentDto {
        id: Uuid::new_v4(),
        chat_id,
        uploader_id: user_id,
        kind: AttachmentKind::Image,
        original_filename: "screenshot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 123_456,
        width: Some(1920),
        height: Some(1080),
        thumbhash: Some(vec![1, 2, 3, 4, 255]),
        sha256: Some(VALID_SHA_A.to_owned()),
        source_gif_key: Some("tenor:12345".to_owned()),
        created_at: sample_ts(),
    }
}

fn sample_message(chat_id: Uuid, user_id: Uuid) -> MessageDto {
    MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq: 42,
        sender_id: user_id,
        client_msg_id: Uuid::new_v4(),
        reply_to_id: Some(Uuid::new_v4()),
        body: "Hello Rudis!".to_owned(),
        attachments: vec![sample_attachment(chat_id, user_id)],
        reactions: vec![ReactionDto {
            emoji: "\u{1F44D}".to_owned(),
            user_ids: vec![user_id],
        }],
        created_at: sample_ts(),
        edited_at: Some(sample_ts()),
        deleted_at: None,
    }
}

fn sample_call_summary(chat_id: Uuid, user_id: Uuid) -> CallSummaryDto {
    CallSummaryDto {
        id: Uuid::new_v4(),
        chat_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_by: user_id,
        started_at: sample_ts(),
        participants: vec![CallParticipantDto {
            user_id,
            state: CallParticipantState::Joined,
            muted: false,
            deafened: false,
            camera_on: true,
            joined_at: Some(sample_ts()),
        }],
    }
}

fn sample_chat(chat_id: Uuid, user_id: Uuid) -> ChatDto {
    ChatDto {
        id: chat_id,
        kind: ChatKind::Group,
        title: Some("Core Engineering".to_owned()),
        members: vec![ChatMemberDto {
            user_id,
            username: Some("alice".to_owned()),
            display_name: "Alice".to_owned(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            online: true,
            joined_at: sample_ts(),
            last_seen_at: Some(sample_ts()),
            avatar_hash: Some("deadbeef".to_owned()),
        }],
        last_msg_seq: 42,
        last_event_seq: 45,
        last_read_seq: 40,
        unread_count: 2,
        muted_until: Some(sample_ts()),
        last_message: Some(sample_message(chat_id, user_id)),
        active_call: Some(sample_call_summary(chat_id, user_id)),
        created_at: sample_ts(),
    }
}

fn sample_user_dto(user_id: Uuid) -> UserDto {
    UserDto {
        id: user_id,
        username: Some("alice".to_owned()),
        display_name: "Alice".to_owned(),
        kind: UserKind::Registered,
        is_admin: true,
        disabled_at: None,
        created_at: sample_ts(),
        last_seen_at: Some(sample_ts()),
        avatar_hash: Some("a1b2c3".to_owned()),
    }
}

fn sample_manifest() -> UpdateManifestDto {
    let mut targets = BTreeMap::new();
    targets.insert(
        "linux-x86_64".to_owned(),
        UpdateTargetDto {
            url: format!("{LOCAL_ARTIFACT_PREFIX}rudis-0.4.0-linux-x86_64.zip"),
            sha256: VALID_SHA_A.to_owned(),
            size_bytes: 10 * 1024 * 1024,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    targets.insert(
        "windows-x86_64".to_owned(),
        UpdateTargetDto {
            url: "https://releases.example.com/rudis-0.4.0-windows-x86_64.zip".to_owned(),
            sha256: VALID_SHA_B.to_owned(),
            size_bytes: 12 * 1024 * 1024,
            installer_url: Some(
                "https://releases.example.com/rudis-0.4.0-windows-x86_64-setup.exe".to_owned(),
            ),
            installer_sha256: Some(VALID_SHA_A.to_owned()),
            installer_size_bytes: Some(13 * 1024 * 1024),
        },
    );
    UpdateManifestDto {
        schema_version: 1,
        version: AppVersion::new(0, 4, 0),
        min_supported_version: Some(AppVersion::new(0, 2, 0)),
        published_at: Some(sample_ts()),
        release_notes: Some("Line 1\nLine 2\tindented".to_owned()),
        targets,
    }
}

#[test]
fn ws_client_frames_all_variants_roundtrip_and_defaults() {
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut cursors = BTreeMap::new();
    cursors.insert(chat_id, 99);

    let frames = [
        ClientWsFrame::Hello {
            ticket: "ws-ticket-123".to_owned(),
            cursors,
            capabilities: vec![
                WS_CAP_USER_UPDATED.to_owned(),
                WS_CAP_CALL_TELEMETRY.to_owned(),
            ],
        },
        ClientWsFrame::Hello {
            ticket: "minimal".to_owned(),
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        },
        ClientWsFrame::Typing { chat_id },
        ClientWsFrame::Ping { seq: 0 },
        ClientWsFrame::Ping { seq: u64::MAX },
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: CALL_TELEMETRY_MAX_RTT_MS,
            vad_threshold_db_tenths: Some(VAD_THRESHOLD_MIN_TENTHS),
            mic_gain_permille: Some(MIC_GAIN_MAX_PERMILLE),
        },
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 0,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        },
    ];

    for frame in &frames {
        roundtrip_eq(frame);
    }

    // Defaulted optional fields when omitted by older clients.
    let ping_default: ClientWsFrame = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    assert_eq!(ping_default, ClientWsFrame::Ping { seq: 0 });

    let hello_default: ClientWsFrame =
        serde_json::from_str(r#"{"type":"hello","ticket":"t1"}"#).unwrap();
    assert_eq!(
        hello_default,
        ClientWsFrame::Hello {
            ticket: "t1".to_owned(),
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        }
    );

    let telemetry_minimal_json = serde_json::to_string(&ClientWsFrame::CallPeerTelemetry {
        call_id,
        rtt_ms: 15,
        vad_threshold_db_tenths: None,
        mic_gain_permille: None,
    })
    .unwrap();
    assert!(!telemetry_minimal_json.contains("vad_threshold_db_tenths"));
    assert!(!telemetry_minimal_json.contains("mic_gain_permille"));
}

#[test]
fn ws_server_frames_all_variants_roundtrip_and_cursors() {
    let chat_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let actor_id = Uuid::new_v4();
    let msg_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let ts = sample_ts();

    let message = sample_message(chat_id, user_id);
    let call_summary = sample_call_summary(chat_id, user_id);
    let chat = sample_chat(chat_id, user_id);

    let persistent_frames = [
        ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: 1,
            message: Box::new(message),
        },
        ServerWsFrame::MessageEdited {
            chat_id,
            event_seq: 2,
            message_id: msg_id,
            body: "updated body".to_owned(),
            edited_at: ts,
        },
        ServerWsFrame::MessageDeleted {
            chat_id,
            event_seq: 3,
            message_id: msg_id,
            deleted_at: ts,
        },
        ServerWsFrame::ReactionAdded {
            chat_id,
            event_seq: 4,
            message_id: msg_id,
            user_id,
            emoji: "\u{1F525}".to_owned(),
        },
        ServerWsFrame::ReactionRemoved {
            chat_id,
            event_seq: 5,
            message_id: msg_id,
            user_id,
            emoji: "\u{1F525}".to_owned(),
        },
        ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: 6,
            title: Some("New Title".to_owned()),
        },
        ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: 7,
            title: None,
        },
        ServerWsFrame::ChatMemberChanged {
            chat_id,
            event_seq: 8,
            user_id,
            change: ChatMemberChangeKind::Added,
            role: Some(ChatMemberRole::Member),
        },
        ServerWsFrame::ChatMemberChanged {
            chat_id,
            event_seq: 9,
            user_id,
            change: ChatMemberChangeKind::Removed,
            role: None,
        },
        ServerWsFrame::ChatMemberChanged {
            chat_id,
            event_seq: 10,
            user_id,
            change: ChatMemberChangeKind::Left,
            role: None,
        },
        ServerWsFrame::ChatMemberChanged {
            chat_id,
            event_seq: 11,
            user_id,
            change: ChatMemberChangeKind::RoleChanged,
            role: Some(ChatMemberRole::Owner),
        },
    ];

    for (idx, frame) in persistent_frames.iter().enumerate() {
        roundtrip_eq(frame);
        let expected_seq = (idx + 1) as i64;
        assert_eq!(
            frame.persistent_event_cursor(),
            Some((chat_id, expected_seq))
        );
    }

    let ephemeral_frames = [
        ServerWsFrame::HelloAck {
            chats: vec![ChatSyncSummary {
                chat_id,
                last_event_seq: 11,
                last_msg_seq: 10,
                unread_count: 3,
                resync_required: true,
            }],
            online_user_ids: vec![user_id],
            active_calls: vec![call_summary.clone()],
            negotiated_capabilities: Vec::new(),
        },
        ServerWsFrame::Pong { seq: 42 },
        ServerWsFrame::Error {
            error: ApiError::new(ErrorCode::RateLimited, "slow down"),
        },
        ServerWsFrame::Error {
            error: ApiError::call_already_exists("glare", call_id),
        },
        ServerWsFrame::ChatCreated {
            chat: Box::new(chat),
        },
        ServerWsFrame::ReadReceipt {
            chat_id,
            last_read_seq: 10,
            unread_count: 0,
        },
        ServerWsFrame::PresenceChanged {
            user_id,
            online: true,
            last_seen_at: None,
        },
        ServerWsFrame::PresenceChanged {
            user_id,
            online: false,
            last_seen_at: Some(ts),
        },
        ServerWsFrame::Typing { chat_id, user_id },
        ServerWsFrame::CallRinging {
            call: Box::new(call_summary.clone()),
        },
        ServerWsFrame::CallUpdated {
            call: Box::new(call_summary.clone()),
            accepted_session_id: Some(session_id),
        },
        ServerWsFrame::CallUpdated {
            call: Box::new(call_summary),
            accepted_session_id: None,
        },
        ServerWsFrame::CallEnded {
            call_id,
            chat_id,
            end_reason: Some("all_left".to_owned()),
        },
        ServerWsFrame::CallEnded {
            call_id,
            chat_id,
            end_reason: None,
        },
        ServerWsFrame::SessionRevoked { session_id },
        ServerWsFrame::UserUpdated {
            user: UserSummaryDto {
                id: user_id,
                username: Some("alice".to_owned()),
                display_name: "Alice Updated".to_owned(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: Some(ts),
                avatar_hash: Some("beef".to_owned()),
            },
        },
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: 35,
            vad_threshold_db_tenths: Some(-350),
            mic_gain_permille: Some(1000),
        },
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: 0,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        },
        ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: actor_id,
            target_user_id: user_id,
            vad_threshold_db_tenths: Some(VAD_THRESHOLD_MAX_TENTHS),
            mic_gain_permille: Some(1500),
        },
        ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: actor_id,
            target_user_id: user_id,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        },
    ];

    for frame in &ephemeral_frames {
        roundtrip_eq(frame);
        assert_eq!(frame.persistent_event_cursor(), None);
    }
}

#[test]
fn rest_dtos_roundtrip_all_domains() {
    let chat_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let ts = sample_ts();

    // Health & server info
    roundtrip_eq(&HealthResponse {
        status: "ok".to_owned(),
    });
    roundtrip_eq(&ReadyResponse {
        postgres: DependencyStatus::Ok,
        livekit: DependencyStatus::Degraded,
    });
    roundtrip_eq(&ServerInfoDto {
        server_name: "Rudis Home".to_owned(),
        require_invite_code: true,
        allow_guest_join: false,
        max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
        proto_version: PROTO_VERSION,
    });

    // Auth & users
    let user = sample_user_dto(user_id);
    roundtrip_eq(&AuthResponse {
        user,
        tokens: AuthTokensDto {
            access_token: "acc".to_owned(),
            refresh_token: "ref".to_owned(),
            expires_in_secs: 900,
            session_id,
        },
    });
    roundtrip_eq(&RegisterRequest {
        username: "alice".to_owned(),
        display_name: "Alice".to_owned(),
        password: "secret-password".to_owned(),
        device_label: "Linux Desktop".to_owned(),
        invite_code: Some("INV-1234".to_owned()),
    });
    roundtrip_eq(&GuestLoginRequest {
        display_name: "Guest".to_owned(),
        device_label: "Laptop".to_owned(),
        invite_code: None,
    });
    roundtrip_eq(&LoginRequest {
        username: "alice".to_owned(),
        password: "secret-password".to_owned(),
        device_label: "Laptop".to_owned(),
    });
    roundtrip_eq(&RefreshRequest {
        refresh_token: "ref".to_owned(),
    });
    roundtrip_eq(&LogoutRequest {
        refresh_token: Some("ref".to_owned()),
    });
    roundtrip_eq(&WsTicketResponse {
        ticket: "tick".to_owned(),
        expires_in_secs: 30,
    });
    roundtrip_eq(&UpdateProfileRequest {
        display_name: "Alice Cooper".to_owned(),
    });
    roundtrip_eq(&UpgradeGuestRequest {
        username: "alice_reg".to_owned(),
        password: "new-password".to_owned(),
        display_name: Some("Alice".to_owned()),
    });

    // Chats & messages
    let message = sample_message(chat_id, user_id);
    roundtrip_eq(&sample_chat(chat_id, user_id));
    roundtrip_eq(&CreateDmRequest {
        peer_user_id: user_id,
    });
    roundtrip_eq(&CreateGroupRequest {
        title: "Team".to_owned(),
        member_ids: vec![user_id],
    });
    roundtrip_eq(&UpdateChatRequest {
        title: "Team 2".to_owned(),
    });
    roundtrip_eq(&AddChatMemberRequest { user_id });
    roundtrip_eq(&MarkReadRequest { last_read_seq: 10 });
    roundtrip_eq(&MarkReadResponse {
        chat_id,
        last_read_seq: 10,
        unread_count: 0,
    });
    roundtrip_eq(&MuteChatRequest {
        muted_until: Some(ts),
    });
    roundtrip_eq(&AttachmentUploadQuery {
        mode: AttachmentUploadMode::Image,
    });
    roundtrip_eq(&MessagesQuery {
        before_seq: Some(50),
        after_seq: None,
        around_seq: None,
        limit: Some(25),
    });
    roundtrip_eq(&MessagesPageResponse {
        messages: vec![message.clone()],
        has_more_before: true,
        has_more_after: false,
    });
    roundtrip_eq(&SendMessageRequest {
        client_msg_id: Uuid::new_v4(),
        body: "hi".to_owned(),
        reply_to_id: None,
        attachment_ids: vec![Uuid::new_v4()],
    });
    roundtrip_eq(&EditMessageRequest {
        body: "edited".to_owned(),
    });
    roundtrip_eq(&SearchMessagesQuery {
        q: "rudis".to_owned(),
        limit: Some(10),
    });
    roundtrip_eq(&SearchMessagesResponse {
        messages: vec![message],
    });

    // Calls
    let call_dto = CallDto {
        id: call_id,
        chat_id,
        kind: CallKind::Dm,
        status: CallStatus::Ended,
        livekit_room: "room-1".to_owned(),
        started_by: user_id,
        started_at: ts,
        activated_at: Some(ts),
        ended_at: Some(ts),
        end_reason: Some("hangup".to_owned()),
        participants: vec![CallParticipantDto {
            user_id,
            state: CallParticipantState::Left,
            muted: true,
            deafened: true,
            camera_on: false,
            joined_at: Some(ts),
        }],
    };
    roundtrip_eq(&StartCallRequest { with_video: true });
    roundtrip_eq(&CallTokenResponse {
        call_id,
        livekit_url: "wss://lk.example.com".to_owned(),
        token: "jwt".to_owned(),
        expires_in_secs: 3600,
    });
    roundtrip_eq(&StartCallResponse {
        call: call_dto,
        livekit_url: "wss://lk.example.com".to_owned(),
        token: "jwt".to_owned(),
        expires_in_secs: 3600,
    });
    roundtrip_eq(&UpdateCallStateRequest {
        muted: Some(true),
        deafened: Some(false),
        camera_on: Some(true),
    });
    roundtrip_eq(&UpdateRemoteAudioRequest {
        vad_threshold_db: Some(-35.5),
        mic_gain: Some(1.25),
    });
    roundtrip_eq(&UpdateRemoteAudioResponse {
        call_id,
        target_user_id: user_id,
        vad_threshold_db: Some(-35.5),
        mic_gain: Some(1.25),
    });

    // Admin
    let admin_settings = AdminSettingsDto {
        require_invite_code: true,
        allow_guest_join: true,
        max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
        updated_at: ts,
    };
    roundtrip_eq(&AdminOverviewDto {
        settings: admin_settings,
        static_invite_code: "STATIC-01".to_owned(),
        total_users: 10,
        active_users: 8,
        online_users: 3,
        active_calls: 1,
        storage_bytes: 1_048_576,
    });
    roundtrip_eq(&RotateStaticInviteResponse {
        static_invite_code: "STATIC-02".to_owned(),
    });
    let invite = InviteDto {
        id: Uuid::new_v4(),
        code_preview: "ABCD…".to_owned(),
        created_by: user_id,
        max_uses: Some(5),
        uses_count: 1,
        expires_at: Some(ts),
        revoked_at: None,
        created_at: ts,
    };
    roundtrip_eq(&CreateInviteRequest {
        max_uses: Some(5),
        expires_in_hours: Some(24),
    });
    roundtrip_eq(&CreateInviteResponse {
        invite,
        plaintext_code: "ABCD-EFGH".to_owned(),
    });
    roundtrip_eq(&UpdateAdminSettingsRequest {
        require_invite_code: Some(false),
        allow_guest_join: Some(true),
        max_attachment_bytes: Some(MIN_ATTACHMENT_BYTES_SETTING),
    });
    roundtrip_eq(&UpdateAdminUserRequest {
        is_admin: Some(true),
        disabled: Some(false),
    });

    // GIFs & stickers
    roundtrip_eq(&GifSearchResponse {
        configured: true,
        items: vec![GifItemDto {
            id: "g1".to_owned(),
            title: "Wave".to_owned(),
            gif_url: "https://cdn.example.com/1.gif".to_owned(),
            preview_url: "https://cdn.example.com/1_p.gif".to_owned(),
            width: 320,
            height: 240,
        }],
        has_next: true,
        next_page: 2,
    });
    roundtrip_eq(&GifCategoriesResponse {
        configured: true,
        categories: vec![GifCategoryDto {
            name: "Reactions".to_owned(),
            query: "reactions".to_owned(),
            preview_url: "https://cdn.example.com/cat.gif".to_owned(),
        }],
    });
    roundtrip_eq(&FavoriteGifDto {
        gif_key: "tenor:1".to_owned(),
        title: "Wave".to_owned(),
        attachment_id: Some(Uuid::new_v4()),
        gif_url: "https://cdn.example.com/1.gif".to_owned(),
        preview_url: "https://cdn.example.com/1_p.gif".to_owned(),
        width: 320,
        height: 240,
        content_sha256: Some(VALID_SHA_A.to_owned()),
        created_at: ts,
    });
    roundtrip_eq(&AddFavoriteGifRequest {
        gif_key: "tenor:1".to_owned(),
        title: "Wave".to_owned(),
        attachment_id: None,
        gif_url: "https://cdn.example.com/1.gif".to_owned(),
        preview_url: "https://cdn.example.com/1_p.gif".to_owned(),
        width: 320,
        height: 240,
    });
    roundtrip_eq(&ImportGifRequest {
        gif_url: Some("https://cdn.example.com/1.gif".to_owned()),
        attachment_id: None,
        title: Some("Wave".to_owned()),
        gif_key: Some("tenor:1".to_owned()),
    });
    roundtrip_eq(&StickerSearchResponse {
        configured: true,
        items: vec![StickerItemDto {
            id: "s1".to_owned(),
            title: "Cat".to_owned(),
            sticker_url: "https://cdn.example.com/cat.webp".to_owned(),
            preview_url: "https://cdn.example.com/cat_p.webp".to_owned(),
            width: 512,
            height: 512,
        }],
        has_next: false,
        next_page: 0,
    });
    roundtrip_eq(&ImportStickerRequest {
        sticker_url: "https://cdn.example.com/cat.webp".to_owned(),
        title: Some("Cat".to_owned()),
    });

    // Telemetry & diagnostics
    roundtrip_eq(&TelemetryBatchRequest {
        events: vec![TelemetryEventInput {
            kind: TelemetryEventKind::AppLifecycle,
            occurred_at: ts,
            rtt_ms: Some(12),
            jitter_ms: Some(2),
            packet_loss_pct: Some(0.5),
            message_e2e_ms: Some(80),
            error_code: None,
            client_version: Some("0.4.0".to_owned()),
            platform: Some("linux".to_owned()),
            call_id: Some(call_id),
            session_id: Some("sess-1".to_owned()),
            os_version: Some("Linux 6.12".to_owned()),
            detail: Some("started".to_owned()),
            metrics_json: Some(json!({ "rss_mb": 42 })),
        }],
    });
    roundtrip_eq(&TelemetryBatchResponse { accepted: 1 });
    roundtrip_eq(&AdminTelemetrySummaryDto {
        window_hours: 24,
        total_events: 100,
        active_reporters: 5,
        call_samples: 80,
        avg_rtt_ms: Some(25.5),
        p95_rtt_ms: Some(50.0),
        avg_jitter_ms: Some(3.0),
        p95_jitter_ms: Some(8.0),
        avg_packet_loss_pct: Some(0.2),
        p95_packet_loss_pct: Some(1.0),
        message_samples: 20,
        avg_message_e2e_ms: Some(45.0),
        p95_message_e2e_ms: Some(90.0),
        ws_errors: 1,
        rtc_errors: 2,
        upload_errors: 0,
        recent_errors: vec![AdminTelemetryErrorItemDto {
            occurred_at: ts,
            kind: TelemetryEventKind::RtcError,
            error_code: Some("ICE_FAIL".to_owned()),
            platform: Some("windows".to_owned()),
            client_version: Some("0.4.0".to_owned()),
            username: "alice".to_owned(),
        }],
    });
    roundtrip_eq(&AdminTelemetryEventsResponse {
        events: vec![AdminTelemetryEventDto {
            id: 1,
            user_id,
            username: "alice".to_owned(),
            kind: "call_sample".to_owned(),
            occurred_at: ts,
            received_at: ts,
            rtt_ms: Some(20),
            jitter_ms: Some(3),
            packet_loss_pct: Some(0.0),
            message_e2e_ms: None,
            error_code: None,
            client_version: Some("0.4.0".to_owned()),
            platform: Some("macos".to_owned()),
            call_id: Some(call_id),
            session_id: Some("sess-1".to_owned()),
            os_version: Some("macOS 15".to_owned()),
            detail: None,
            metrics_json: Some(json!({ "ok": true })),
        }],
        next_cursor: Some(2),
    });
    roundtrip_eq(&DiagnosticReportRequest {
        kind: DiagnosticReportKind::Crash,
        occurred_at: ts,
        client_version: Some("0.4.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: Some("Ubuntu 24.04".to_owned()),
        call_id: None,
        summary: "panic in decoder".to_owned(),
        log_excerpt: "line1\nline2".to_owned(),
        metadata_json: Some(json!({ "threads": 4 })),
    });
    roundtrip_eq(&DiagnosticReportResponse {
        id: 77,
        received_at: ts,
    });
    roundtrip_eq(&AdminDiagnosticReportsResponse {
        reports: vec![AdminDiagnosticReportSummaryDto {
            id: 77,
            user_id,
            username: "alice".to_owned(),
            kind: DiagnosticReportKind::ManualBundle,
            occurred_at: ts,
            received_at: ts,
            client_version: Some("0.4.0".to_owned()),
            platform: Some("linux".to_owned()),
            os_version: Some("Ubuntu 24.04".to_owned()),
            call_id: Some(call_id),
            summary: "manual bundle".to_owned(),
            log_excerpt_bytes: 512,
            metadata_json: None,
        }],
        next_cursor: None,
    });
    roundtrip_eq(&AdminDiagnosticReportDetailDto {
        id: 77,
        user_id,
        username: "alice".to_owned(),
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: ts,
        received_at: ts,
        client_version: Some("0.4.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: Some("Ubuntu 24.04".to_owned()),
        call_id: Some(call_id),
        summary: "manual bundle".to_owned(),
        log_excerpt: "logs".to_owned(),
        metadata_json: Some(json!({ "ok": 1 })),
    });

    // Link previews
    roundtrip_eq(&LinkPreviewBatchRequest {
        urls: vec!["https://example.com".to_owned()],
    });
    roundtrip_eq(&LinkPreviewBatchResponse {
        previews: vec![LinkPreviewDto {
            url: "https://example.com".to_owned(),
            site_name: Some("Example".to_owned()),
            title: Some("Title".to_owned()),
            description: Some("Desc".to_owned()),
        }],
    });

    // Updates & errors
    roundtrip_eq(&sample_manifest());
    for &code in ErrorCode::ALL {
        roundtrip_eq(&code);
        roundtrip_eq(&ApiError::new(code, "msg"));
    }
}

#[test]
fn forward_compat_unknown_fields_ignored_on_dtos_and_ws_frames() {
    let chat_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let ts = sample_ts();

    assert_forward_compat(&HealthResponse {
        status: "ok".to_owned(),
    });
    assert_forward_compat(&ReadyResponse {
        postgres: DependencyStatus::Ok,
        livekit: DependencyStatus::Ok,
    });
    assert_forward_compat(&ServerInfoDto {
        server_name: "Rudis".to_owned(),
        require_invite_code: false,
        allow_guest_join: true,
        max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
        proto_version: PROTO_VERSION,
    });
    assert_forward_compat(&WsTicketResponse {
        ticket: "t".to_owned(),
        expires_in_secs: 60,
    });
    assert_forward_compat(&MarkReadResponse {
        chat_id,
        last_read_seq: 12,
        unread_count: 0,
    });
    assert_forward_compat(&CallTokenResponse {
        call_id,
        livekit_url: "wss://lk.example.com".to_owned(),
        token: "tok".to_owned(),
        expires_in_secs: 600,
    });
    assert_forward_compat(&UpdateRemoteAudioResponse {
        call_id,
        target_user_id: user_id,
        vad_threshold_db: Some(-30.0),
        mic_gain: Some(1.0),
    });
    assert_forward_compat(&TelemetryBatchResponse { accepted: 3 });
    assert_forward_compat(&DiagnosticReportResponse {
        id: 1,
        received_at: ts,
    });
    assert_forward_compat(&LinkPreviewBatchResponse {
        previews: vec![LinkPreviewDto {
            url: "https://example.com".to_owned(),
            site_name: None,
            title: Some("Ex".to_owned()),
            description: None,
        }],
    });
    assert_forward_compat(&ApiError::call_already_exists("exists", call_id));

    // Nested unknown fields inside AuthResponse (top-level + user + tokens).
    let auth = AuthResponse {
        user: sample_user_dto(user_id),
        tokens: AuthTokensDto {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            expires_in_secs: 300,
            session_id,
        },
    };
    let mut auth_val = serde_json::to_value(&auth).unwrap();
    inject_unknown_fields(&mut auth_val);
    inject_unknown_fields(&mut auth_val["user"]);
    inject_unknown_fields(&mut auth_val["tokens"]);
    let auth_back: AuthResponse = serde_json::from_value(auth_val).unwrap();
    assert_eq!(auth_back, auth);

    // Nested unknown fields inside ChatDto (chat + member + last_message + attachment + call).
    let chat = sample_chat(chat_id, user_id);
    let mut chat_val = serde_json::to_value(&chat).unwrap();
    inject_unknown_fields(&mut chat_val);
    inject_unknown_fields(&mut chat_val["members"][0]);
    inject_unknown_fields(&mut chat_val["last_message"]);
    inject_unknown_fields(&mut chat_val["last_message"]["attachments"][0]);
    inject_unknown_fields(&mut chat_val["active_call"]);
    let chat_back: ChatDto = serde_json::from_value(chat_val).unwrap();
    assert_eq!(chat_back, chat);

    // Nested unknown fields inside UpdateManifestDto (top-level + target entry).
    let manifest = sample_manifest();
    let mut manifest_val = serde_json::to_value(&manifest).unwrap();
    inject_unknown_fields(&mut manifest_val);
    inject_unknown_fields(&mut manifest_val["targets"]["linux-x86_64"]);
    let manifest_back: UpdateManifestDto = serde_json::from_value(manifest_val).unwrap();
    assert_eq!(manifest_back, manifest);

    // Forward-compat on ServerWsFrame and ClientWsFrame variants.
    let ws_server_samples = [
        ServerWsFrame::HelloAck {
            chats: vec![ChatSyncSummary {
                chat_id,
                last_event_seq: 5,
                last_msg_seq: 5,
                unread_count: 0,
                resync_required: false,
            }],
            online_user_ids: vec![user_id],
            active_calls: vec![sample_call_summary(chat_id, user_id)],
            negotiated_capabilities: Vec::new(),
        },
        ServerWsFrame::Pong { seq: 9 },
        ServerWsFrame::Error {
            error: ApiError::new(ErrorCode::Unauthorized, "bad"),
        },
        ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: 6,
            message: Box::new(sample_message(chat_id, user_id)),
        },
        ServerWsFrame::ChatCreated {
            chat: Box::new(chat),
        },
        ServerWsFrame::CallUpdated {
            call: Box::new(sample_call_summary(chat_id, user_id)),
            accepted_session_id: Some(session_id),
        },
        ServerWsFrame::UserUpdated {
            user: UserSummaryDto {
                id: user_id,
                username: Some("alice".to_owned()),
                display_name: "Alice".to_owned(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
        },
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: 40,
            vad_threshold_db_tenths: Some(-400),
            mic_gain_permille: Some(1000),
        },
        ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: user_id,
            target_user_id: user_id,
            vad_threshold_db_tenths: Some(-250),
            mic_gain_permille: Some(800),
        },
    ];
    for frame in &ws_server_samples {
        assert_forward_compat(frame);
    }

    let ws_client_samples = [
        ClientWsFrame::Hello {
            ticket: "t".to_owned(),
            cursors: BTreeMap::new(),
            capabilities: vec![WS_CAP_USER_UPDATED.to_owned()],
        },
        ClientWsFrame::Typing { chat_id },
        ClientWsFrame::Ping { seq: 1 },
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 10,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        },
    ];
    for frame in &ws_client_samples {
        assert_forward_compat(frame);
    }
}

#[test]
fn hostile_and_malformed_json_rejected_without_panic() {
    let deep_objects = format!("{}1{}", "{\"a\":".repeat(256), "}".repeat(256));
    let deep_arrays = format!("{}1{}", "[".repeat(256), "]".repeat(256));

    let common_hostile: [&str; 22] = [
        "",
        "   ",
        "{broken",
        "{",
        "tru",
        "{'type':'ping'}",
        r#"{"type":"ping",}"#,
        "{}",
        "null",
        "[]",
        "123",
        "\"string\"",
        "true",
        r#"{"type":"future_variant","payload":1}"#,
        r#"{"type":"ping","seq":"not_a_number"}"#,
        r#"{"type":"ping","seq":-1}"#,
        r#"{"type":"ping","seq":1.5}"#,
        r#"{"type":"ping","seq":18446744073709551616}"#,
        "{\"type\":\"hello\",\"ticket\":\"a\0b\"}",
        r#"{"type":"hello","ticket":"\uD800"}"#,
        r#"{"type":"hello","ticket":"\uDFFF"}"#,
        r#"{"type":"hello","ticket":"\uDC00\uD800"}"#,
    ];

    for payload in common_hostile {
        assert!(serde_json::from_str::<ClientWsFrame>(payload).is_err());
        assert!(serde_json::from_str::<ServerWsFrame>(payload).is_err());
        assert!(serde_json::from_str::<ApiError>(payload).is_err());
        assert!(serde_json::from_str::<AuthResponse>(payload).is_err());
        assert!(serde_json::from_str::<ChatDto>(payload).is_err());
        assert!(serde_json::from_str::<MessageDto>(payload).is_err());
        assert!(serde_json::from_str::<UpdateManifestDto>(payload).is_err());
        assert!(serde_json::from_str::<TelemetryBatchRequest>(payload).is_err());
        assert!(serde_json::from_str::<DiagnosticReportRequest>(payload).is_err());
        assert!(serde_json::from_str::<SendMessageRequest>(payload).is_err());
    }

    // Deep nesting exceeds serde_json recursion limit without stack overflow.
    for deep in [&deep_objects, &deep_arrays] {
        assert!(serde_json::from_str::<Value>(deep).is_err());
        assert!(serde_json::from_str::<ClientWsFrame>(deep).is_err());
        assert!(serde_json::from_str::<ServerWsFrame>(deep).is_err());
        assert!(serde_json::from_str::<UpdateManifestDto>(deep).is_err());
    }

    // Integer overflow and wrong-type edge cases across specific fields.
    let valid_uuid = Uuid::new_v4();
    let ws_overflow_cases = [
        // u32 overflow on rtt_ms
        format!(r#"{{"type":"call_peer_telemetry","call_id":"{valid_uuid}","rtt_ms":4294967296}}"#),
        // negative rtt_ms
        format!(r#"{{"type":"call_peer_telemetry","call_id":"{valid_uuid}","rtt_ms":-1}}"#),
        // i16 overflow on vad_threshold_db_tenths
        format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{valid_uuid}","rtt_ms":10,"vad_threshold_db_tenths":32768}}"#
        ),
        format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{valid_uuid}","rtt_ms":10,"vad_threshold_db_tenths":-32769}}"#
        ),
        // u16 overflow on mic_gain_permille
        format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{valid_uuid}","rtt_ms":10,"mic_gain_permille":65536}}"#
        ),
        // i64 overflow in Hello cursors
        format!(
            r#"{{"type":"hello","ticket":"t","cursors":{{"{valid_uuid}":9223372036854775808}}}}"#
        ),
        format!(
            r#"{{"type":"hello","ticket":"t","cursors":{{"{valid_uuid}":-9223372036854775809}}}}"#
        ),
        // bad UUID key in Hello cursors
        r#"{"type":"hello","ticket":"t","cursors":{"not-a-uuid":1}}"#.to_owned(),
    ];
    for raw in &ws_overflow_cases {
        assert!(serde_json::from_str::<ClientWsFrame>(raw).is_err());
    }

    let server_overflow_cases = [
        // u64 overflow on Pong.seq
        r#"{"type":"pong","seq":18446744073709551616}"#.to_owned(),
        // negative unread_count
        format!(
            r#"{{"type":"read_receipt","chat_id":"{valid_uuid}","last_read_seq":1,"unread_count":-1}}"#
        ),
        // i64 overflow on event_seq
        format!(
            r#"{{"type":"chat_updated","chat_id":"{valid_uuid}","event_seq":9223372036854775808,"title":"x"}}"#
        ),
        // unknown ChatMemberChangeKind
        format!(
            r#"{{"type":"chat_member_changed","chat_id":"{valid_uuid}","event_seq":1,"user_id":"{valid_uuid}","change":"promoted"}}"#
        ),
        // malformed RFC3339 timestamp
        format!(
            r#"{{"type":"message_deleted","chat_id":"{valid_uuid}","event_seq":1,"message_id":"{valid_uuid}","deleted_at":"2026-99-99T00:00:00Z"}}"#
        ),
        // invalid \u escape
        r#"{"type":"pong","seq":"\uZZZZ"}"#.to_owned(),
    ];
    for raw in &server_overflow_cases {
        assert!(serde_json::from_str::<ServerWsFrame>(raw).is_err());
    }

    // Wrong-type and overflow cases for DTOs / enums.
    assert!(serde_json::from_str::<ErrorCode>(r#""FUTURE_CODE""#).is_err());
    assert!(serde_json::from_str::<ChatKind>(r#""channel""#).is_err());
    assert!(serde_json::from_str::<UserKind>(r#""bot""#).is_err());
    assert!(serde_json::from_str::<CallStatus>(r#""paused""#).is_err());
    assert!(serde_json::from_str::<TelemetryEventKind>(r#""future_event""#).is_err());
    assert!(serde_json::from_str::<DiagnosticReportKind>(r#""core_dump""#).is_err());
    assert!(serde_json::from_str::<AppVersion>(r#""18446744073709551616.0.0""#).is_err());
    assert!(serde_json::from_str::<AppVersion>("123").is_err());
    assert!(serde_json::from_str::<MessagesQuery>(r#"{"before_seq":"10"}"#).is_err());
    assert!(serde_json::from_str::<MessagesQuery>(r#"{"limit":-5}"#).is_err());
    assert!(serde_json::from_str::<MessagesQuery>(r#"{"limit":4294967296}"#).is_err());

    // Valid JSON `\u0000` escape decodes to NUL char, which domain validators must reject.
    let nul_msg: SendMessageRequest = serde_json::from_str(&format!(
        r#"{{"client_msg_id":"{valid_uuid}","body":"hi\u0000there"}}"#
    ))
    .unwrap();
    assert!(validate_message_body(&nul_msg.body, 0).is_err());

    let nul_search: SearchMessagesQuery = serde_json::from_str(r#"{"q":"find\u0000me"}"#).unwrap();
    assert!(nul_search.validate().is_err());

    let nul_diag: DiagnosticReportRequest = serde_json::from_str(
        r#"{"kind":"crash","occurred_at":"2026-12-31T16:30:00Z","summary":"ok","log_excerpt":"a\u0000b"}"#,
    )
    .unwrap();
    assert!(validate_diagnostic_report(&nul_diag).is_err());

    let nul_telem: TelemetryEventInput = serde_json::from_str(
        r#"{"kind":"ws_error","occurred_at":"2026-12-31T16:30:00Z","detail":"bad\u0000detail"}"#,
    )
    .unwrap();
    assert!(validate_telemetry_event(&nul_telem).is_err());
}

#[test]
fn validation_helpers_and_audio_conversions_bounds() {
    // VAD dB <-> tenths
    assert_eq!(
        vad_db_to_tenths(VAD_THRESHOLD_MIN_DB),
        Some(VAD_THRESHOLD_MIN_TENTHS)
    );
    assert_eq!(
        vad_db_to_tenths(VAD_THRESHOLD_MAX_DB),
        Some(VAD_THRESHOLD_MAX_TENTHS)
    );
    assert_eq!(vad_db_to_tenths(-35.5), Some(-355));
    assert_eq!(vad_db_to_tenths(-60.01), None);
    assert_eq!(vad_db_to_tenths(-9.99), None);
    assert_eq!(vad_db_to_tenths(0.0), None);
    assert_eq!(vad_db_to_tenths(f32::NAN), None);
    assert_eq!(vad_db_to_tenths(f32::INFINITY), None);
    assert_eq!(vad_db_to_tenths(f32::NEG_INFINITY), None);

    assert_eq!(
        vad_tenths_to_db(VAD_THRESHOLD_MIN_TENTHS),
        Some(VAD_THRESHOLD_MIN_DB)
    );
    assert_eq!(
        vad_tenths_to_db(VAD_THRESHOLD_MAX_TENTHS),
        Some(VAD_THRESHOLD_MAX_DB)
    );
    assert_eq!(vad_tenths_to_db(VAD_THRESHOLD_MIN_TENTHS - 1), None);
    assert_eq!(vad_tenths_to_db(VAD_THRESHOLD_MAX_TENTHS + 1), None);
    assert_eq!(vad_tenths_to_db(i16::MIN), None);
    assert_eq!(vad_tenths_to_db(i16::MAX), None);

    // Mic gain <-> permille
    assert_eq!(mic_gain_to_permille(MIC_GAIN_MIN), Some(0));
    assert_eq!(mic_gain_to_permille(-0.0), Some(0));
    assert_eq!(
        mic_gain_to_permille(MIC_GAIN_MAX),
        Some(MIC_GAIN_MAX_PERMILLE)
    );
    assert_eq!(mic_gain_to_permille(1.25), Some(1250));
    assert_eq!(mic_gain_to_permille(-0.001), None);
    assert_eq!(mic_gain_to_permille(2.001), None);
    assert_eq!(mic_gain_to_permille(f32::NAN), None);
    assert_eq!(mic_gain_to_permille(f32::INFINITY), None);
    assert_eq!(mic_gain_to_permille(f32::NEG_INFINITY), None);

    assert_eq!(mic_gain_permille_to_f32(0), Some(0.0));
    assert_eq!(
        mic_gain_permille_to_f32(MIC_GAIN_MAX_PERMILLE),
        Some(MIC_GAIN_MAX)
    );
    assert_eq!(mic_gain_permille_to_f32(MIC_GAIN_MAX_PERMILLE + 1), None);
    assert_eq!(mic_gain_permille_to_f32(u16::MAX), None);

    // Username bounds
    assert_eq!(
        canonicalize_username(&"A".repeat(MIN_USERNAME_LEN)).unwrap(),
        "a".repeat(MIN_USERNAME_LEN)
    );
    assert_eq!(
        canonicalize_username(&"z".repeat(MAX_USERNAME_LEN)).unwrap(),
        "z".repeat(MAX_USERNAME_LEN)
    );
    assert!(canonicalize_username(&"a".repeat(MIN_USERNAME_LEN - 1)).is_err());
    assert!(canonicalize_username(&"a".repeat(MAX_USERNAME_LEN + 1)).is_err());
    assert!(canonicalize_username("user@host").is_err());

    // Invite code bounds
    assert_eq!(
        canonicalize_invite_code(&"a".repeat(MIN_INVITE_CODE_LEN)).unwrap(),
        "A".repeat(MIN_INVITE_CODE_LEN)
    );
    assert_eq!(
        canonicalize_invite_code(&"b".repeat(MAX_INVITE_CODE_LEN)).unwrap(),
        "B".repeat(MAX_INVITE_CODE_LEN)
    );
    assert!(canonicalize_invite_code(&"a".repeat(MIN_INVITE_CODE_LEN - 1)).is_err());
    assert!(canonicalize_invite_code(&"a".repeat(MAX_INVITE_CODE_LEN + 1)).is_err());
    assert!(canonicalize_invite_code("ABCD.EFGH").is_err());

    // Display name, device label, group title bounds (multi-byte char counting)
    assert_eq!(
        validate_display_name(&"я".repeat(MAX_DISPLAY_NAME_LEN)).unwrap(),
        "я".repeat(MAX_DISPLAY_NAME_LEN)
    );
    assert!(validate_display_name(&"я".repeat(MAX_DISPLAY_NAME_LEN + 1)).is_err());
    assert!(validate_display_name("ok\u{007F}").is_err());

    assert_eq!(validate_device_label("").unwrap(), "");
    assert_eq!(validate_device_label("   ").unwrap(), "");
    assert_eq!(
        validate_device_label(&"d".repeat(MAX_DEVICE_LABEL_LEN)).unwrap(),
        "d".repeat(MAX_DEVICE_LABEL_LEN)
    );
    assert!(validate_device_label(&"d".repeat(MAX_DEVICE_LABEL_LEN + 1)).is_err());
    assert!(validate_device_label("dev\t1").is_err());

    assert_eq!(
        validate_group_title(&"г".repeat(MAX_GROUP_TITLE_LEN)).unwrap(),
        "г".repeat(MAX_GROUP_TITLE_LEN)
    );
    assert!(validate_group_title("").is_err());
    assert!(validate_group_title("   ").is_err());
    assert!(validate_group_title(&"г".repeat(MAX_GROUP_TITLE_LEN + 1)).is_err());
    assert!(validate_group_title("line1\nline2").is_err());

    // Password byte-length bounds
    assert!(validate_password(&"p".repeat(MIN_PASSWORD_BYTES)).is_ok());
    assert!(validate_password(&"p".repeat(MAX_PASSWORD_BYTES)).is_ok());
    assert!(validate_password(&"p".repeat(MIN_PASSWORD_BYTES - 1)).is_err());
    assert!(validate_password(&"p".repeat(MAX_PASSWORD_BYTES + 1)).is_err());

    // Message body & attachment count bounds
    assert!(validate_message_body(&"м".repeat(MAX_MESSAGE_LEN), MAX_ATTACHMENTS_PER_MSG).is_ok());
    assert!(validate_message_body("line1\n\tline2", 0).is_ok());
    assert!(validate_message_body(&"м".repeat(MAX_MESSAGE_LEN + 1), 0).is_err());
    assert!(validate_message_body("ok", MAX_ATTACHMENTS_PER_MSG + 1).is_err());
    assert!(validate_message_body("   ", 0).is_err());
    assert!(validate_message_body("   ", 1).is_ok());

    // Attachment size setting bounds
    assert!(validate_max_attachment_bytes(MIN_ATTACHMENT_BYTES_SETTING).is_ok());
    assert!(validate_max_attachment_bytes(MAX_ATTACHMENT_BYTES_SETTING).is_ok());
    assert!(validate_max_attachment_bytes(MIN_ATTACHMENT_BYTES_SETTING - 1).is_err());
    assert!(validate_max_attachment_bytes(MAX_ATTACHMENT_BYTES_SETTING + 1).is_err());
    assert!(validate_max_attachment_bytes(0).is_err());
    assert!(validate_max_attachment_bytes(-1).is_err());

    // Filename sanitization bounds
    assert_eq!(
        sanitize_filename(&"f".repeat(MAX_FILENAME_LEN))
            .unwrap()
            .chars()
            .count(),
        MAX_FILENAME_LEN
    );
    assert_eq!(
        sanitize_filename(&"f".repeat(MAX_FILENAME_LEN + 50))
            .unwrap()
            .chars()
            .count(),
        MAX_FILENAME_LEN
    );
    assert_eq!(
        sanitize_filename("..hidden..file..").unwrap(),
        "hidden.file"
    );
    assert!(sanitize_filename("...").is_err());
    assert!(sanitize_filename("/\\").is_err());

    // Emoji cluster bounds
    assert!(is_single_emoji_cluster("\u{1F680}"));
    assert!(validate_reaction_emoji("\u{1F469}\u{200D}\u{1F4BB}").is_ok());
    let overlong_emoji = format!("\u{1F600}{}", "\u{FE0F}".repeat(MAX_EMOJI_LEN));
    assert!(!is_single_emoji_cluster(&overlong_emoji));
    assert_eq!(
        validate_reaction_emoji(&overlong_emoji),
        Err(ValidationError::InvalidEmoji)
    );

    // Query validation bounds
    assert_eq!(
        MessagesQuery::default().validate().unwrap(),
        DEFAULT_MESSAGES_LIMIT
    );
    assert_eq!(
        MessagesQuery {
            before_seq: Some(1),
            limit: Some(1),
            ..MessagesQuery::default()
        }
        .validate()
        .unwrap(),
        1
    );
    assert_eq!(
        MessagesQuery {
            after_seq: Some(i64::MAX),
            limit: Some(MAX_MESSAGES_LIMIT),
            ..MessagesQuery::default()
        }
        .validate()
        .unwrap(),
        MAX_MESSAGES_LIMIT
    );
    assert!(
        MessagesQuery {
            around_seq: Some(-1),
            ..MessagesQuery::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        MessagesQuery {
            before_seq: Some(1),
            after_seq: Some(2),
            ..MessagesQuery::default()
        }
        .validate()
        .is_err()
    );

    assert_eq!(
        SearchMessagesQuery {
            q: "a".repeat(MAX_SEARCH_QUERY_LEN),
            limit: None,
        }
        .validate()
        .unwrap(),
        DEFAULT_SEARCH_LIMIT
    );
    assert_eq!(
        SearchMessagesQuery {
            q: "ok".to_owned(),
            limit: Some(MAX_SEARCH_LIMIT),
        }
        .validate()
        .unwrap(),
        MAX_SEARCH_LIMIT
    );
    assert!(
        SearchMessagesQuery {
            q: "a".repeat(MAX_SEARCH_QUERY_LEN + 1),
            limit: None,
        }
        .validate()
        .is_err()
    );
    assert!(
        SearchMessagesQuery {
            q: "ok".to_owned(),
            limit: Some(MAX_SEARCH_LIMIT + 1),
        }
        .validate()
        .is_err()
    );
}

#[test]
fn updates_manifest_and_version_bounds() {
    // AppVersion parsing & ordering bounds
    assert_eq!(
        "0.0.0".parse::<AppVersion>().unwrap(),
        AppVersion::new(0, 0, 0)
    );
    let max_ver_str = format!("{}.{}.{}", u64::MAX, u64::MAX, u64::MAX);
    assert_eq!(
        max_ver_str.parse::<AppVersion>().unwrap(),
        AppVersion::new(u64::MAX, u64::MAX, u64::MAX)
    );
    for bad in [
        "",
        "1",
        "1.2",
        "1.2.3.4",
        "01.2.3",
        "1.02.3",
        "1.2.03",
        "-1.0.0",
        "1.2.3-rc1",
        "1.2.3 ",
        "18446744073709551616.0.0",
    ] {
        assert!(bad.parse::<AppVersion>().is_err());
    }

    // Artifact filename bounds
    assert!(validate_artifact_filename("a").is_ok());
    assert!(validate_artifact_filename(&"a".repeat(128)).is_ok());
    assert!(validate_artifact_filename("").is_err());
    assert!(validate_artifact_filename(&"a".repeat(129)).is_err());
    assert!(validate_artifact_filename(".hidden.zip").is_err());
    assert!(validate_artifact_filename("a..b.zip").is_err());
    assert!(validate_artifact_filename("dir/file.zip").is_err());
    assert!(validate_artifact_filename("dir\\file.zip").is_err());
    assert!(validate_artifact_filename("manifest.json").is_err());
    assert!(validate_artifact_filename("MANIFEST.JSON").is_err());

    // Release notes normalization
    assert_eq!(normalize_release_notes("a\r\nb\rc\n"), "a\nb\nc\n");

    // Manifest validation bounds
    let base = sample_manifest();
    assert!(base.validate().is_ok());

    let mut bad_schema = base.clone();
    bad_schema.schema_version = 2;
    assert_eq!(
        bad_schema.validate(),
        Err(ManifestValidationError::UnsupportedSchemaVersion(2))
    );

    let mut min_above = base.clone();
    min_above.min_supported_version = Some(AppVersion::new(0, 5, 0));
    assert!(matches!(
        min_above.validate(),
        Err(ManifestValidationError::MinSupportedAboveVersion { .. })
    ));

    let mut exact_notes = base.clone();
    exact_notes.release_notes = Some("n".repeat(MAX_RELEASE_NOTES_BYTES));
    assert!(exact_notes.validate().is_ok());

    let mut too_long_notes = base.clone();
    too_long_notes.release_notes = Some("n".repeat(MAX_RELEASE_NOTES_BYTES + 1));
    assert!(matches!(
        too_long_notes.validate(),
        Err(ManifestValidationError::ReleaseNotesTooLong { .. })
    ));

    let mut nul_notes = base.clone();
    nul_notes.release_notes = Some("hello\0world".to_owned());
    assert_eq!(
        nul_notes.validate(),
        Err(ManifestValidationError::ReleaseNotesControlChar)
    );

    let mut empty_targets = base.clone();
    empty_targets.targets.clear();
    assert_eq!(
        empty_targets.validate(),
        Err(ManifestValidationError::EmptyTargets)
    );

    let mut unknown_target = base.clone();
    unknown_target.targets.insert(
        "freebsd-x86_64".to_owned(),
        base.targets["linux-x86_64"].clone(),
    );
    assert!(matches!(
        unknown_target.validate(),
        Err(ManifestValidationError::UnknownTarget(_))
    ));

    // Size bounds (0, MAX_ARTIFACT_BYTES, MAX_ARTIFACT_BYTES + 1)
    let mut max_size = base.clone();
    max_size.targets.get_mut("linux-x86_64").unwrap().size_bytes = MAX_ARTIFACT_BYTES;
    assert!(max_size.validate().is_ok());

    for invalid_size in [0, MAX_ARTIFACT_BYTES + 1] {
        let mut bad_size = base.clone();
        bad_size.targets.get_mut("linux-x86_64").unwrap().size_bytes = invalid_size;
        assert!(matches!(
            bad_size.validate(),
            Err(ManifestValidationError::InvalidSizeBytes { .. })
        ));
    }

    // Uppercase SHA-256 must be rejected
    let mut upper_sha = base.clone();
    upper_sha.targets.get_mut("linux-x86_64").unwrap().sha256 = VALID_SHA_A.to_uppercase();
    assert!(matches!(
        upper_sha.validate(),
        Err(ManifestValidationError::InvalidSha256 { .. })
    ));

    // Loopback HTTP allowed, remote HTTP and userinfo rejected
    for loopback_url in [
        "http://localhost:8080/rudis.zip",
        "http://127.0.0.1:8080/rudis.zip",
        "http://[::1]:8080/rudis.zip",
    ] {
        let mut ok_http = base.clone();
        ok_http.targets.get_mut("linux-x86_64").unwrap().url = loopback_url.to_owned();
        assert!(ok_http.validate().is_ok());
    }
    for bad_url in [
        "http://example.com/rudis.zip",
        "https://user:pass@example.com/rudis.zip",
        "ftp://example.com/rudis.zip",
        "https://example.com/rudis.tar.gz",
    ] {
        let mut bad = base.clone();
        bad.targets.get_mut("linux-x86_64").unwrap().url = bad_url.to_owned();
        assert!(bad.validate().is_err());
    }

    // Incomplete installer metadata
    let mut partial_installer = base.clone();
    partial_installer
        .targets
        .get_mut("windows-x86_64")
        .unwrap()
        .installer_sha256 = None;
    assert!(matches!(
        partial_installer.validate(),
        Err(ManifestValidationError::IncompleteInstallerMetadata { .. })
    ));

    // Local artifact collision (conflicting sha256 on same local filename)
    let mut collision = base.clone();
    collision.targets.insert(
        "linux-aarch64".to_owned(),
        UpdateTargetDto {
            url: base.targets["linux-x86_64"].url.clone(),
            sha256: VALID_SHA_B.to_owned(),
            size_bytes: base.targets["linux-x86_64"].size_bytes,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    assert!(matches!(
        collision.validate(),
        Err(ManifestValidationError::LocalArtifactCollision { .. })
    ));

    // evaluate_update: up-to-date, optional, mandatory, macos-universal fallback, unsupported
    assert_eq!(
        evaluate_update(AppVersion::new(0, 4, 0), &base, "linux-x86_64"),
        UpdateEvaluation::UpToDate
    );
    assert_eq!(
        evaluate_update(AppVersion::new(0, 5, 0), &base, "linux-x86_64"),
        UpdateEvaluation::UpToDate
    );
    assert!(matches!(
        evaluate_update(AppVersion::new(0, 3, 0), &base, "linux-x86_64"),
        UpdateEvaluation::Available {
            mandatory: false,
            ..
        }
    ));
    assert!(matches!(
        evaluate_update(AppVersion::new(0, 1, 9), &base, "linux-x86_64"),
        UpdateEvaluation::Available {
            mandatory: true,
            ..
        }
    ));
    // Unsupported platform: optional -> UpToDate, mandatory -> MandatoryUnsupportedPlatform
    assert_eq!(
        evaluate_update(AppVersion::new(0, 3, 0), &base, "linux-aarch64"),
        UpdateEvaluation::UpToDate
    );
    assert_eq!(
        evaluate_update(AppVersion::new(0, 1, 0), &base, "linux-aarch64"),
        UpdateEvaluation::MandatoryUnsupportedPlatform
    );

    // macOS fallback to macos-universal
    let mut mac_manifest = base.clone();
    mac_manifest.targets.insert(
        "macos-universal".to_owned(),
        UpdateTargetDto {
            url: "https://releases.example.com/rudis-0.4.0-macos-universal.zip".to_owned(),
            sha256: VALID_SHA_A.to_owned(),
            size_bytes: 15 * 1024 * 1024,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    assert!(ALLOWED_TARGETS.contains(&"macos-universal"));
    assert!(matches!(
        evaluate_update(AppVersion::new(0, 3, 0), &mac_manifest, "macos-aarch64"),
        UpdateEvaluation::Available {
            mandatory: false,
            ..
        }
    ));
}
