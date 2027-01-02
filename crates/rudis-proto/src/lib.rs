//! Shared REST, WebSocket, and domain protocol types for Rudis.

pub mod error;
pub mod lowbw;
pub mod models;
pub mod updates;
pub mod validation;
pub mod ws;

pub use error::{ApiError, ErrorCode};
pub use lowbw::{LOWBW_DATA_TOPIC, LowBwControlMessage, SCREEN_TILE_DATA_TOPIC};
pub use models::{
    AddChatMemberRequest, AddFavoriteGifRequest, AdminDiagnosticReportDetailDto,
    AdminDiagnosticReportSummaryDto, AdminDiagnosticReportsResponse, AdminOverviewDto,
    AdminSettingsDto, AdminTelemetryErrorItemDto, AdminTelemetryEventDto,
    AdminTelemetryEventsResponse, AdminTelemetrySummaryDto, AttachmentDto, AttachmentKind,
    AttachmentUploadMode, AttachmentUploadQuery, AuthResponse, AuthTokensDto,
    CALL_TELEMETRY_MAX_RTT_MS, CallDto, CallKind, CallParticipantDto, CallParticipantState,
    CallStatus, CallSummaryDto, CallTokenResponse, ChatDto, ChatKind, ChatMemberDto,
    ChatMemberRole, CreateDmRequest, CreateGroupRequest, CreateInviteRequest, CreateInviteResponse,
    DependencyStatus, DiagnosticReportKind, DiagnosticReportRequest, DiagnosticReportResponse,
    EditMessageRequest, EffectiveNetworkMode, FavoriteGifDto, GifCategoriesResponse,
    GifCategoryDto, GifItemDto, GifSearchResponse, GuestLoginRequest, HealthResponse,
    ImportGifRequest, ImportStickerRequest, InviteDto, LinkPreviewBatchRequest,
    LinkPreviewBatchResponse, LinkPreviewDto, LoginRequest, LogoutRequest, MIC_GAIN_MAX,
    MIC_GAIN_MAX_PERMILLE, MIC_GAIN_MIN, MarkReadRequest, MarkReadResponse, MessageDto,
    MessagesPageResponse, MessagesQuery, MuteChatRequest, NetworkModePreference,
    NetworkTransportClass, ReactionDto, ReadyResponse, RefreshRequest, RegisterRequest,
    ResumableUploadChunkResponse, ResumableUploadConflict, ResumableUploadInitRequest,
    ResumableUploadInitResponse, ResumableUploadStatus, RotateStaticInviteResponse,
    SearchMessagesQuery, SearchMessagesResponse, SendMessageRequest, ServerInfoDto,
    StartCallRequest, StartCallResponse, StickerItemDto, StickerSearchResponse,
    TelemetryBatchRequest, TelemetryBatchResponse, TelemetryEventInput, TelemetryEventKind,
    UpdateAdminSettingsRequest, UpdateAdminUserRequest, UpdateCallStateRequest, UpdateChatRequest,
    UpdateProfileRequest, UpdateRemoteAudioRequest, UpdateRemoteAudioResponse, UpgradeGuestRequest,
    UserDto, UserKind, UserSummaryDto, VAD_THRESHOLD_MAX_DB, VAD_THRESHOLD_MAX_TENTHS,
    VAD_THRESHOLD_MIN_DB, VAD_THRESHOLD_MIN_TENTHS, WsTicketResponse, mic_gain_permille_to_f32,
    mic_gain_to_permille, vad_db_to_tenths, vad_tenths_to_db,
};
pub use updates::{
    ALLOWED_TARGETS, AppVersion, LOCAL_ARTIFACT_PREFIX, MAX_ARTIFACT_BYTES, MAX_MANIFEST_BYTES,
    MAX_RELEASE_NOTES_BYTES, ManifestValidationError, UpdateEvaluation, UpdateManifestDto,
    UpdateTargetDto, evaluate_update, normalize_release_notes, validate_artifact_filename,
};
pub use validation::{
    DEFAULT_MAX_ATTACHMENT_BYTES, DEFAULT_MESSAGES_LIMIT, DEFAULT_SEARCH_LIMIT,
    MAX_ATTACHMENT_BYTES_SETTING, MAX_ATTACHMENTS_PER_MSG, MAX_DEVICE_LABEL_LEN,
    MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES, MAX_DIAGNOSTIC_METADATA_JSON_BYTES,
    MAX_DIAGNOSTIC_SUMMARY_LEN, MAX_EMOJI_LEN, MAX_FILENAME_LEN, MAX_GROUP_MEMBERS,
    MAX_GROUP_TITLE_LEN, MAX_IMAGE_UPLOAD_BYTES, MAX_INVITE_CODE_LEN, MAX_MESSAGE_LEN,
    MAX_MESSAGES_LIMIT, MAX_PASSWORD_BYTES, MAX_REACTIONS_PER_MSG, MAX_SEARCH_LIMIT,
    MAX_SEARCH_QUERY_LEN, MAX_TELEMETRY_BATCH_EVENTS, MAX_TELEMETRY_DETAIL_LEN,
    MAX_TELEMETRY_ERROR_CODE_LEN, MAX_TELEMETRY_META_LEN, MAX_TELEMETRY_METRICS_JSON_BYTES,
    MAX_TELEMETRY_METRICS_JSON_KEYS, MAX_TELEMETRY_MS, MAX_TELEMETRY_OS_VERSION_LEN,
    MAX_TELEMETRY_SESSION_ID_LEN, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS, MAX_USERNAME_LEN,
    MIN_ATTACHMENT_BYTES_SETTING, MIN_DISPLAY_NAME_LEN, MIN_GROUP_TITLE_LEN, MIN_INVITE_CODE_LEN,
    MIN_PASSWORD_BYTES, MIN_USERNAME_LEN, PROTO_VERSION, ValidationError, canonicalize_invite_code,
    canonicalize_username, is_single_emoji_cluster, sanitize_filename, validate_device_label,
    validate_diagnostic_report, validate_display_name, validate_group_title,
    validate_max_attachment_bytes, validate_message_body, validate_password,
    validate_reaction_emoji, validate_telemetry_batch, validate_telemetry_event,
};
pub use ws::{
    ChatMemberChangeKind, ChatSyncSummary, ClientWsFrame, ServerWsFrame, WS_CAP_CALL_TELEMETRY,
    WS_CAP_USER_UPDATED, WS_CAP_ZSTD_V1,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{TimeZone, Utc};
    use uuid::Uuid;

    use super::*;

    fn sample_ts() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap()
    }

    #[test]
    fn error_code_serde_roundtrip() {
        assert_eq!(ErrorCode::ALL.len(), 27);
        assert_eq!(ErrorCode::UpdatesNotConfigured.http_status(), 404);
        assert_eq!(ErrorCode::UpdateManifestInvalid.http_status(), 503);

        for &code in ErrorCode::ALL {
            let json = serde_json::to_string(&code).unwrap();
            let back: ErrorCode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, code);
            assert_eq!(json, format!("\"{code}\""));
            assert!(code.http_status() >= 400);
        }

        // ApiError without active_call_id omits the field on the wire.
        let plain = ApiError::new(ErrorCode::LastAdmin, "cannot remove last admin");
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("active_call_id"));
        assert_eq!(
            serde_json::from_str::<ApiError>(&plain_json).unwrap(),
            plain
        );

        // DM glare 409 CALL_ALREADY_EXISTS includes active_call_id.
        let call_id = Uuid::new_v4();
        let glare = ApiError::call_already_exists("dm call already active", call_id);
        let glare_json = serde_json::to_string(&glare).unwrap();
        assert!(glare_json.contains("\"CALL_ALREADY_EXISTS\""));
        assert!(glare_json.contains(&call_id.to_string()));
        assert_eq!(
            serde_json::from_str::<ApiError>(&glare_json).unwrap(),
            glare
        );

        // Negative cases: unknown code, non-object JSON, malformed UUID.
        assert!(serde_json::from_str::<ErrorCode>("\"NO_SUCH_CODE\"").is_err());
        assert!(serde_json::from_str::<ApiError>("123").is_err());
        assert!(serde_json::from_str::<ApiError>("not json").is_err());
        assert!(
            serde_json::from_str::<ApiError>(
                r#"{"code":"CALL_ALREADY_EXISTS","message":"x","active_call_id":"not-a-uuid"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn ws_frames_serde_roundtrip() {
        let chat_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let ts = sample_ts();

        let mut cursors = BTreeMap::new();
        cursors.insert(chat_id, 42);

        let client_frames = vec![
            ClientWsFrame::Hello {
                ticket: "ticket-abc".to_owned(),
                cursors,
                capabilities: vec![WS_CAP_USER_UPDATED.to_owned()],
            },
            ClientWsFrame::Typing { chat_id },
            ClientWsFrame::Ping { seq: 7 },
        ];
        for frame in client_frames {
            let json = serde_json::to_string(&frame).unwrap();
            let back: ClientWsFrame = serde_json::from_str(&json).unwrap();
            assert_eq!(back, frame);
        }

        // Legacy Hello without `capabilities` deserializes with empty capabilities.
        let legacy_hello: ClientWsFrame =
            serde_json::from_str(r#"{"type":"hello","ticket":"old-ticket"}"#).unwrap();
        assert_eq!(
            legacy_hello,
            ClientWsFrame::Hello {
                ticket: "old-ticket".to_owned(),
                cursors: BTreeMap::new(),
                capabilities: Vec::new(),
            }
        );

        let call_summary = CallSummaryDto {
            id: call_id,
            chat_id,
            kind: CallKind::Dm,
            status: CallStatus::Active,
            started_by: user_id,
            started_at: ts,
            participants: vec![CallParticipantDto {
                user_id,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                joined_at: Some(ts),
            }],
        };

        let message = MessageDto {
            id: msg_id,
            chat_id,
            seq: 10,
            sender_id: user_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: "hello".to_owned(),
            attachments: vec![],
            reactions: vec![ReactionDto {
                emoji: "\u{1F44D}".to_owned(),
                user_ids: vec![user_id],
            }],
            created_at: ts,
            edited_at: None,
            deleted_at: None,
        };

        let chat = ChatDto {
            id: chat_id,
            kind: ChatKind::Group,
            title: Some("General".to_owned()),
            members: vec![ChatMemberDto {
                user_id,
                username: Some("alice".to_owned()),
                display_name: "Alice".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: ts,
                last_seen_at: Some(ts),
                avatar_hash: None,
            }],
            last_msg_seq: 10,
            last_event_seq: 12,
            last_read_seq: 9,
            unread_count: 1,
            muted_until: None,
            last_message: Some(message.clone()),
            active_call: Some(call_summary.clone()),
            created_at: ts,
        };

        let server_frames = vec![
            ServerWsFrame::HelloAck {
                chats: vec![ChatSyncSummary {
                    chat_id,
                    last_event_seq: 12,
                    last_msg_seq: 10,
                    unread_count: 1,
                    resync_required: false,
                }],
                online_user_ids: vec![user_id],
                active_calls: vec![call_summary.clone()],
                negotiated_capabilities: Vec::new(),
            },
            ServerWsFrame::Pong { seq: 7 },
            ServerWsFrame::Error {
                error: ApiError::new(ErrorCode::Unauthorized, "invalid ticket"),
            },
            ServerWsFrame::MessageCreated {
                chat_id,
                event_seq: 13,
                message: Box::new(message),
            },
            ServerWsFrame::MessageEdited {
                chat_id,
                event_seq: 14,
                message_id: msg_id,
                body: "edited".to_owned(),
                edited_at: ts,
            },
            ServerWsFrame::MessageDeleted {
                chat_id,
                event_seq: 15,
                message_id: msg_id,
                deleted_at: ts,
            },
            ServerWsFrame::ReactionAdded {
                chat_id,
                event_seq: 16,
                message_id: msg_id,
                user_id,
                emoji: "\u{2764}\u{FE0F}".to_owned(),
            },
            ServerWsFrame::ReactionRemoved {
                chat_id,
                event_seq: 17,
                message_id: msg_id,
                user_id,
                emoji: "\u{2764}\u{FE0F}".to_owned(),
            },
            ServerWsFrame::ChatUpdated {
                chat_id,
                event_seq: 18,
                title: Some("Renamed".to_owned()),
            },
            ServerWsFrame::ChatMemberChanged {
                chat_id,
                event_seq: 19,
                user_id,
                change: ChatMemberChangeKind::Added,
                role: Some(ChatMemberRole::Member),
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
                online: false,
                last_seen_at: Some(ts),
            },
            ServerWsFrame::Typing { chat_id, user_id },
            ServerWsFrame::CallRinging {
                call: Box::new(call_summary.clone()),
            },
            ServerWsFrame::CallUpdated {
                call: Box::new(call_summary),
                accepted_session_id: Some(session_id),
            },
            ServerWsFrame::CallEnded {
                call_id,
                chat_id,
                end_reason: Some("timeout".to_owned()),
            },
            ServerWsFrame::SessionRevoked { session_id },
        ];

        for frame in server_frames {
            let json = serde_json::to_string(&frame).unwrap();
            let back: ServerWsFrame = serde_json::from_str(&json).unwrap();
            assert_eq!(back, frame);
        }

        // Persistent vs ephemeral cursor check.
        let persistent = ServerWsFrame::ChatUpdated {
            chat_id,
            event_seq: 99,
            title: None,
        };
        assert_eq!(persistent.persistent_event_cursor(), Some((chat_id, 99)));
        assert_eq!(
            ServerWsFrame::Pong { seq: 1 }.persistent_event_cursor(),
            None
        );

        // Negative JSON cases for WS frames.
        assert!(serde_json::from_str::<ClientWsFrame>("[]").is_err());
        assert!(serde_json::from_str::<ClientWsFrame>(r#"{"type":"unknown"}"#).is_err());
        assert!(
            serde_json::from_str::<ClientWsFrame>(r#"{"type":"typing","chat_id":"bad-uuid"}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<ServerWsFrame>("{broken").is_err());
    }

    #[test]
    fn canonicalize_username_valid_and_invalid() {
        assert_eq!(
            canonicalize_username("  Alice_01.dev-2  ").unwrap(),
            "alice_01.dev-2"
        );
        assert_eq!(canonicalize_username("abc").unwrap(), "abc");
        assert_eq!(
            canonicalize_username(&"a".repeat(32)).unwrap(),
            "a".repeat(32)
        );

        assert!(matches!(
            canonicalize_username(""),
            Err(ValidationError::EmptyField("username"))
        ));
        assert!(matches!(
            canonicalize_username("   "),
            Err(ValidationError::EmptyField("username"))
        ));
        assert!(matches!(
            canonicalize_username("ab"),
            Err(ValidationError::InvalidLength {
                field: "username",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_username(&"a".repeat(33)),
            Err(ValidationError::InvalidLength {
                field: "username",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_username("bad name"),
            Err(ValidationError::InvalidCharacters {
                field: "username",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_username("иван"),
            Err(ValidationError::InvalidCharacters {
                field: "username",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_username("user\0name"),
            Err(ValidationError::InvalidCharacters {
                field: "username",
                ..
            })
        ));
    }

    #[test]
    fn sanitize_filename_strips_traversal_and_nul() {
        assert_eq!(sanitize_filename("photo.png").unwrap(), "photo.png");
        assert_eq!(
            sanitize_filename("archive.tar.gz").unwrap(),
            "archive.tar.gz"
        );
        assert_eq!(sanitize_filename("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_filename(r"C:\Windows\System32\..\cmd.exe").unwrap(),
            "cmd.exe"
        );
        assert_eq!(
            sanitize_filename("bad\0name\r\n.png").unwrap(),
            "badname.png"
        );
        assert_eq!(sanitize_filename("foo..bar.txt").unwrap(), "foo.bar.txt");

        let long_name = format!("{}.txt", "a".repeat(300));
        let clamped = sanitize_filename(&long_name).unwrap();
        assert_eq!(clamped.chars().count(), MAX_FILENAME_LEN);
        assert!(!clamped.contains(".."));
        assert!(!clamped.contains('\0'));

        assert!(sanitize_filename("").is_err());
        assert!(sanitize_filename("   ").is_err());
        assert!(sanitize_filename("..").is_err());
        assert!(sanitize_filename(".").is_err());
        assert!(sanitize_filename("../../..").is_err());
        assert!(sanitize_filename("\0\0/..").is_err());
    }

    #[test]
    fn is_single_emoji_cluster_accepts_base_and_zwj_rejects_multi_and_text() {
        // Base emoji, skin tone, VS16, keycap, ZWJ, regional flag.
        assert!(is_single_emoji_cluster("\u{1F600}")); // grinning face
        assert!(is_single_emoji_cluster("\u{1F44D}\u{1F3FD}")); // thumbs up + medium skin tone
        assert!(is_single_emoji_cluster("\u{2764}\u{FE0F}")); // red heart + VS16
        assert!(is_single_emoji_cluster("1\u{FE0F}\u{20E3}")); // keycap 1
        assert!(is_single_emoji_cluster("\u{1F469}\u{200D}\u{1F4BB}")); // woman technologist ZWJ
        assert!(is_single_emoji_cluster("\u{1F1EF}\u{1F1F5}")); // JP flag

        // Reject empty, plain text, text presentation, >1 cluster, dangling ZWJ, overlong.
        assert!(!is_single_emoji_cluster(""));
        assert!(!is_single_emoji_cluster("hello"));
        assert!(!is_single_emoji_cluster("a\u{1F600}"));
        assert!(!is_single_emoji_cluster("\u{1F600}a"));
        assert!(!is_single_emoji_cluster("\u{2764}")); // heart without VS16
        assert!(!is_single_emoji_cluster("\u{2764}\u{FE0E}")); // text presentation VS15
        assert!(!is_single_emoji_cluster("\u{1F600}\u{1F600}")); // 2 clusters
        assert!(!is_single_emoji_cluster("\u{1F1EF}\u{1F1F5}\u{1F1EF}")); // flag + trailing regional
        assert!(!is_single_emoji_cluster("\u{1F469}\u{200D}")); // dangling ZWJ
        // Control characters must never pass via VS16 or ZWJ.
        assert!(!is_single_emoji_cluster("\0\u{FE0F}"));
        assert!(!is_single_emoji_cluster("\n\u{FE0F}"));
        assert!(!is_single_emoji_cluster("\u{1F600}\u{200D}\0"));
        assert!(!is_single_emoji_cluster("\u{1F600}\u{200D}\n"));
        assert!(validate_reaction_emoji("not-emoji").is_err());
    }

    #[test]
    fn messages_query_rejects_multiple_cursors() {
        let default_q = MessagesQuery::default();
        assert_eq!(default_q.validate().unwrap(), DEFAULT_MESSAGES_LIMIT);

        let valid_before = MessagesQuery {
            before_seq: Some(100),
            limit: Some(25),
            ..MessagesQuery::default()
        };
        assert_eq!(valid_before.validate().unwrap(), 25);

        let valid_after = MessagesQuery {
            after_seq: Some(10),
            limit: Some(MAX_MESSAGES_LIMIT),
            ..MessagesQuery::default()
        };
        assert_eq!(valid_after.validate().unwrap(), MAX_MESSAGES_LIMIT);

        let valid_around = MessagesQuery {
            around_seq: Some(50),
            limit: None,
            ..MessagesQuery::default()
        };
        assert_eq!(valid_around.validate().unwrap(), DEFAULT_MESSAGES_LIMIT);

        // Mutually exclusive cursors.
        let both_before_after = MessagesQuery {
            before_seq: Some(100),
            after_seq: Some(10),
            ..MessagesQuery::default()
        };
        assert_eq!(
            both_before_after.validate(),
            Err(ValidationError::MultipleCursors)
        );

        let both_before_around = MessagesQuery {
            before_seq: Some(100),
            around_seq: Some(50),
            ..MessagesQuery::default()
        };
        assert_eq!(
            both_before_around.validate(),
            Err(ValidationError::MultipleCursors)
        );

        let all_three = MessagesQuery {
            before_seq: Some(100),
            after_seq: Some(10),
            around_seq: Some(50),
            limit: Some(20),
        };
        assert_eq!(all_three.validate(), Err(ValidationError::MultipleCursors));

        // Non-positive cursors and out-of-range limits.
        let zero_cursor = MessagesQuery {
            before_seq: Some(0),
            ..MessagesQuery::default()
        };
        assert!(matches!(
            zero_cursor.validate(),
            Err(ValidationError::OutOfRangeI64 {
                field: "before_seq",
                ..
            })
        ));

        let zero_limit = MessagesQuery {
            limit: Some(0),
            ..MessagesQuery::default()
        };
        assert!(matches!(
            zero_limit.validate(),
            Err(ValidationError::LimitOutOfRange { .. })
        ));

        let huge_limit = MessagesQuery {
            limit: Some(MAX_MESSAGES_LIMIT + 1),
            ..MessagesQuery::default()
        };
        assert!(matches!(
            huge_limit.validate(),
            Err(ValidationError::LimitOutOfRange { .. })
        ));
    }

    #[test]
    fn password_length_validation() {
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password(&"p".repeat(128)).is_ok());
        // 4 Cyrillic chars = 8 UTF-8 bytes -> valid.
        assert!(validate_password("абвг").is_ok());

        assert!(matches!(
            validate_password(""),
            Err(ValidationError::InvalidLength {
                field: "password",
                ..
            })
        ));
        assert!(matches!(
            validate_password("1234567"),
            Err(ValidationError::InvalidLength {
                field: "password",
                ..
            })
        ));
        assert!(matches!(
            validate_password(&"p".repeat(129)),
            Err(ValidationError::InvalidLength {
                field: "password",
                ..
            })
        ));
        // 65 Cyrillic chars = 130 UTF-8 bytes > 128 -> invalid.
        assert!(matches!(
            validate_password(&"а".repeat(65)),
            Err(ValidationError::InvalidLength {
                field: "password",
                ..
            })
        ));
    }

    #[test]
    fn invite_code_canonicalization() {
        assert_eq!(
            canonicalize_invite_code("  ab12-cd_34 ").unwrap(),
            "AB12-CD_34"
        );
        assert_eq!(canonicalize_invite_code("abcd").unwrap(), "ABCD");

        assert!(matches!(
            canonicalize_invite_code(""),
            Err(ValidationError::EmptyField("invite_code"))
        ));
        assert!(matches!(
            canonicalize_invite_code("abc"),
            Err(ValidationError::InvalidLength {
                field: "invite_code",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_invite_code(&"X".repeat(65)),
            Err(ValidationError::InvalidLength {
                field: "invite_code",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_invite_code("AB 12"),
            Err(ValidationError::InvalidCharacters {
                field: "invite_code",
                ..
            })
        ));
        assert!(matches!(
            canonicalize_invite_code("AB!12"),
            Err(ValidationError::InvalidCharacters {
                field: "invite_code",
                ..
            })
        ));
    }

    #[test]
    fn display_name_message_and_admin_validation() {
        assert_eq!(validate_display_name("  Сергей  ").unwrap(), "Сергей");
        assert!(validate_display_name("").is_err());
        assert!(validate_display_name("bad\nname").is_err());
        assert!(validate_display_name(&"x".repeat(49)).is_err());

        assert!(validate_message_body("hi", 0).is_ok());
        assert!(validate_message_body("   ", 1).is_ok());
        assert!(validate_message_body("   ", 0).is_err());
        assert!(validate_message_body("a\0b", 0).is_err());
        assert!(validate_message_body(&"a".repeat(MAX_MESSAGE_LEN + 1), 0).is_err());
        assert!(validate_message_body("hi", MAX_ATTACHMENTS_PER_MSG + 1).is_err());

        assert!(validate_max_attachment_bytes(DEFAULT_MAX_ATTACHMENT_BYTES).is_ok());
        assert!(validate_max_attachment_bytes(MIN_ATTACHMENT_BYTES_SETTING - 1).is_err());
        assert!(validate_max_attachment_bytes(MAX_ATTACHMENT_BYTES_SETTING + 1).is_err());
    }

    #[test]
    fn search_messages_query_validation() {
        let valid = SearchMessagesQuery {
            q: "hello".to_owned(),
            limit: None,
        };
        assert_eq!(valid.validate().unwrap(), DEFAULT_SEARCH_LIMIT);

        let max_len = SearchMessagesQuery {
            q: "a".repeat(MAX_SEARCH_QUERY_LEN),
            limit: Some(MAX_SEARCH_LIMIT),
        };
        assert_eq!(max_len.validate().unwrap(), MAX_SEARCH_LIMIT);

        let empty = SearchMessagesQuery {
            q: "   ".to_owned(),
            limit: None,
        };
        assert_eq!(empty.validate(), Err(ValidationError::EmptyField("q")));

        let with_nul = SearchMessagesQuery {
            q: "hello\0world".to_owned(),
            limit: None,
        };
        assert!(matches!(
            with_nul.validate(),
            Err(ValidationError::InvalidCharacters { field: "q", .. })
        ));

        let too_long = SearchMessagesQuery {
            q: "a".repeat(MAX_SEARCH_QUERY_LEN + 1),
            limit: None,
        };
        assert!(matches!(
            too_long.validate(),
            Err(ValidationError::InvalidLength {
                field: "q",
                max: MAX_SEARCH_QUERY_LEN,
                ..
            })
        ));

        let zero_limit = SearchMessagesQuery {
            q: "hello".to_owned(),
            limit: Some(0),
        };
        assert!(matches!(
            zero_limit.validate(),
            Err(ValidationError::LimitOutOfRange { .. })
        ));
    }

    #[test]
    fn telemetry_kind_and_batch_validation() {
        for kind in [
            TelemetryEventKind::CallSample,
            TelemetryEventKind::CallEnded,
            TelemetryEventKind::MessageE2e,
            TelemetryEventKind::WsError,
            TelemetryEventKind::RtcError,
            TelemetryEventKind::UploadError,
        ] {
            assert_eq!(TelemetryEventKind::from_str_opt(kind.as_str()), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            let back: TelemetryEventKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
        assert_eq!(TelemetryEventKind::from_str_opt("unknown"), None);

        let valid_event = TelemetryEventInput {
            kind: TelemetryEventKind::CallSample,
            occurred_at: sample_ts(),
            rtt_ms: Some(45),
            jitter_ms: Some(6),
            packet_loss_pct: Some(0.5),
            message_e2e_ms: None,
            error_code: None,
            client_version: Some("0.1.0".to_owned()),
            platform: Some("linux".to_owned()),
            call_id: None,
            session_id: None,
            os_version: None,
            detail: None,
            metrics_json: None,
        };
        assert!(
            validate_telemetry_batch(&TelemetryBatchRequest {
                events: vec![valid_event.clone()],
            })
            .is_ok()
        );

        assert!(validate_telemetry_batch(&TelemetryBatchRequest { events: vec![] }).is_err());
        assert!(
            validate_telemetry_batch(&TelemetryBatchRequest {
                events: vec![valid_event.clone(); MAX_TELEMETRY_BATCH_EVENTS + 1],
            })
            .is_err()
        );

        let mut bad_loss = valid_event.clone();
        bad_loss.packet_loss_pct = Some(f32::NAN);
        assert!(
            validate_telemetry_batch(&TelemetryBatchRequest {
                events: vec![bad_loss]
            })
            .is_err()
        );

        let mut bad_ms = valid_event.clone();
        bad_ms.rtt_ms = Some(MAX_TELEMETRY_MS + 1);
        assert!(
            validate_telemetry_batch(&TelemetryBatchRequest {
                events: vec![bad_ms]
            })
            .is_err()
        );

        let mut bad_ctrl = valid_event;
        bad_ctrl.error_code = Some("bad\ncode".to_owned());
        assert!(
            validate_telemetry_batch(&TelemetryBatchRequest {
                events: vec![bad_ctrl]
            })
            .is_err()
        );
    }

    #[test]
    fn call_telemetry_and_remote_audio_ws_frames_serde_and_cursor() {
        let call_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let actor_user_id = Uuid::new_v4();
        let target_user_id = Uuid::new_v4();

        assert_eq!(WS_CAP_CALL_TELEMETRY, "call_telemetry");

        // ClientWsFrame::CallPeerTelemetry with optional fields present and omitted.
        let client_full = ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 42,
            vad_threshold_db_tenths: Some(-355),
            mic_gain_permille: Some(1250),
        };
        let client_full_json = serde_json::to_string(&client_full).unwrap();
        assert!(client_full_json.contains("\"type\":\"call_peer_telemetry\""));
        assert!(client_full_json.contains("\"vad_threshold_db_tenths\":-355"));
        assert!(client_full_json.contains("\"mic_gain_permille\":1250"));
        assert_eq!(
            serde_json::from_str::<ClientWsFrame>(&client_full_json).unwrap(),
            client_full
        );

        let client_minimal = ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 0,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        };
        let client_minimal_json = serde_json::to_string(&client_minimal).unwrap();
        assert!(!client_minimal_json.contains("vad_threshold_db_tenths"));
        assert!(!client_minimal_json.contains("mic_gain_permille"));
        assert_eq!(
            serde_json::from_str::<ClientWsFrame>(&client_minimal_json).unwrap(),
            client_minimal
        );

        // Legacy/minimal JSON without optional fields deserializes cleanly.
        let legacy_client_json =
            format!(r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":17}}"#);
        assert_eq!(
            serde_json::from_str::<ClientWsFrame>(&legacy_client_json).unwrap(),
            ClientWsFrame::CallPeerTelemetry {
                call_id,
                rtt_ms: 17,
                vad_threshold_db_tenths: None,
                mic_gain_permille: None,
            }
        );

        // ServerWsFrame::CallPeerTelemetry with and without optional fields.
        let server_telemetry_full = ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: 88,
            vad_threshold_db_tenths: Some(-420),
            mic_gain_permille: Some(1500),
        };
        let server_telemetry_full_json = serde_json::to_string(&server_telemetry_full).unwrap();
        assert!(server_telemetry_full_json.contains("\"type\":\"call_peer_telemetry\""));
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&server_telemetry_full_json).unwrap(),
            server_telemetry_full
        );
        assert_eq!(server_telemetry_full.persistent_event_cursor(), None);

        let server_telemetry_min = ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: 88,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        };
        let server_telemetry_min_json = serde_json::to_string(&server_telemetry_min).unwrap();
        assert!(!server_telemetry_min_json.contains("vad_threshold_db_tenths"));
        assert!(!server_telemetry_min_json.contains("mic_gain_permille"));
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&server_telemetry_min_json).unwrap(),
            server_telemetry_min
        );

        let legacy_server_telemetry_json = format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","user_id":"{user_id}","rtt_ms":55}}"#
        );
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&legacy_server_telemetry_json).unwrap(),
            ServerWsFrame::CallPeerTelemetry {
                call_id,
                user_id,
                rtt_ms: 55,
                vad_threshold_db_tenths: None,
                mic_gain_permille: None,
            }
        );

        // ServerWsFrame::CallRemoteAudioControl with and without optional fields.
        let control_full = ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id,
            target_user_id,
            vad_threshold_db_tenths: Some(-250),
            mic_gain_permille: Some(800),
        };
        let control_full_json = serde_json::to_string(&control_full).unwrap();
        assert!(control_full_json.contains("\"type\":\"call_remote_audio_control\""));
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&control_full_json).unwrap(),
            control_full
        );
        assert_eq!(control_full.persistent_event_cursor(), None);

        let control_min = ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id,
            target_user_id,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        };
        let control_min_json = serde_json::to_string(&control_min).unwrap();
        assert!(!control_min_json.contains("vad_threshold_db_tenths"));
        assert!(!control_min_json.contains("mic_gain_permille"));
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&control_min_json).unwrap(),
            control_min
        );

        let legacy_control_json = format!(
            r#"{{"type":"call_remote_audio_control","call_id":"{call_id}","actor_user_id":"{actor_user_id}","target_user_id":"{target_user_id}"}}"#
        );
        assert_eq!(
            serde_json::from_str::<ServerWsFrame>(&legacy_control_json).unwrap(),
            control_min
        );
    }

    #[test]
    fn call_audio_validation_helpers_boundaries_and_invalid() {
        assert_eq!(CALL_TELEMETRY_MAX_RTT_MS, 60_000);

        // VAD dB -> tenths
        assert_eq!(vad_db_to_tenths(-60.0), Some(-600));
        assert_eq!(vad_db_to_tenths(-10.0), Some(-100));
        assert_eq!(vad_db_to_tenths(-35.5), Some(-355));
        assert_eq!(vad_db_to_tenths(-60.1), None);
        assert_eq!(vad_db_to_tenths(-9.9), None);
        assert_eq!(vad_db_to_tenths(f32::NAN), None);
        assert_eq!(vad_db_to_tenths(f32::INFINITY), None);
        assert_eq!(vad_db_to_tenths(f32::NEG_INFINITY), None);

        // VAD tenths -> dB
        assert_eq!(vad_tenths_to_db(-600), Some(-60.0));
        assert_eq!(vad_tenths_to_db(-100), Some(-10.0));
        assert_eq!(vad_tenths_to_db(-355), Some(-35.5));
        assert_eq!(vad_tenths_to_db(-601), None);
        assert_eq!(vad_tenths_to_db(-99), None);
        assert_eq!(vad_tenths_to_db(0), None);

        // Mic gain -> permille
        assert_eq!(mic_gain_to_permille(0.0), Some(0));
        assert_eq!(mic_gain_to_permille(1.0), Some(1000));
        assert_eq!(mic_gain_to_permille(2.0), Some(2000));
        assert_eq!(mic_gain_to_permille(1.25), Some(1250));
        assert_eq!(mic_gain_to_permille(-0.01), None);
        assert_eq!(mic_gain_to_permille(2.01), None);
        assert_eq!(mic_gain_to_permille(f32::NAN), None);
        assert_eq!(mic_gain_to_permille(f32::INFINITY), None);
        assert_eq!(mic_gain_to_permille(f32::NEG_INFINITY), None);

        // Mic gain permille -> f32
        assert_eq!(mic_gain_permille_to_f32(0), Some(0.0));
        assert_eq!(mic_gain_permille_to_f32(1000), Some(1.0));
        assert_eq!(mic_gain_permille_to_f32(2000), Some(2.0));
        assert_eq!(mic_gain_permille_to_f32(2001), None);
    }

    #[test]
    fn update_remote_audio_dto_serde_roundtrip() {
        let req_full = UpdateRemoteAudioRequest {
            vad_threshold_db: Some(-38.5),
            mic_gain: Some(1.25),
        };
        let req_full_json = serde_json::to_string(&req_full).unwrap();
        assert_eq!(
            serde_json::from_str::<UpdateRemoteAudioRequest>(&req_full_json).unwrap(),
            req_full
        );

        let req_empty = UpdateRemoteAudioRequest {
            vad_threshold_db: None,
            mic_gain: None,
        };
        let req_empty_json = serde_json::to_string(&req_empty).unwrap();
        assert_eq!(req_empty_json, "{}");
        assert_eq!(
            serde_json::from_str::<UpdateRemoteAudioRequest>("{}").unwrap(),
            req_empty
        );

        let call_id = Uuid::new_v4();
        let target_user_id = Uuid::new_v4();
        let resp_full = UpdateRemoteAudioResponse {
            call_id,
            target_user_id,
            vad_threshold_db: Some(-20.0),
            mic_gain: Some(0.75),
        };
        let resp_full_json = serde_json::to_string(&resp_full).unwrap();
        assert_eq!(
            serde_json::from_str::<UpdateRemoteAudioResponse>(&resp_full_json).unwrap(),
            resp_full
        );

        let resp_min = UpdateRemoteAudioResponse {
            call_id,
            target_user_id,
            vad_threshold_db: None,
            mic_gain: None,
        };
        let resp_min_json = serde_json::to_string(&resp_min).unwrap();
        assert!(!resp_min_json.contains("vad_threshold_db"));
        assert!(!resp_min_json.contains("mic_gain"));
        assert_eq!(
            serde_json::from_str::<UpdateRemoteAudioResponse>(&resp_min_json).unwrap(),
            resp_min
        );
    }

    #[test]
    fn avatar_and_gif_metadata_backward_compat_serde() {
        let user_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let attachment_id = Uuid::new_v4();
        let ts = sample_ts();
        let ts_json = serde_json::to_string(&ts).unwrap();

        // Legacy UserDto without avatar_hash deserializes cleanly and omits field when None.
        let legacy_user_json = format!(
            r#"{{"id":"{user_id}","username":"alice","display_name":"Alice","kind":"registered","is_admin":false,"disabled_at":null,"created_at":{ts_json},"last_seen_at":null}}"#
        );
        let user: UserDto = serde_json::from_str(&legacy_user_json).unwrap();
        assert_eq!(user.avatar_hash, None);
        let serialized_user = serde_json::to_string(&user).unwrap();
        assert!(!serialized_user.contains("avatar_hash"));

        let user_with_avatar = UserDto {
            avatar_hash: Some("deadbeef".to_owned()),
            ..user
        };
        let roundtrip_user: UserDto =
            serde_json::from_str(&serde_json::to_string(&user_with_avatar).unwrap()).unwrap();
        assert_eq!(roundtrip_user, user_with_avatar);

        // Legacy UserSummaryDto without avatar_hash.
        let legacy_summary_json = format!(
            r#"{{"id":"{user_id}","username":"alice","display_name":"Alice","kind":"registered","online":true,"last_seen_at":{ts_json}}}"#
        );
        let summary: UserSummaryDto = serde_json::from_str(&legacy_summary_json).unwrap();
        assert_eq!(summary.avatar_hash, None);
        assert!(
            !serde_json::to_string(&summary)
                .unwrap()
                .contains("avatar_hash")
        );

        let summary_with_avatar = UserSummaryDto {
            avatar_hash: Some("cafe0123".to_owned()),
            ..summary
        };
        let roundtrip_summary: UserSummaryDto =
            serde_json::from_str(&serde_json::to_string(&summary_with_avatar).unwrap()).unwrap();
        assert_eq!(roundtrip_summary, summary_with_avatar);

        // Legacy ChatMemberDto without avatar_hash.
        let legacy_member_json = format!(
            r#"{{"user_id":"{user_id}","username":"alice","display_name":"Alice","kind":"registered","role":"owner","online":true,"joined_at":{ts_json},"last_seen_at":null}}"#
        );
        let member: ChatMemberDto = serde_json::from_str(&legacy_member_json).unwrap();
        assert_eq!(member.avatar_hash, None);
        assert!(
            !serde_json::to_string(&member)
                .unwrap()
                .contains("avatar_hash")
        );

        let member_with_avatar = ChatMemberDto {
            avatar_hash: Some("9988aabb".to_owned()),
            ..member
        };
        let roundtrip_member: ChatMemberDto =
            serde_json::from_str(&serde_json::to_string(&member_with_avatar).unwrap()).unwrap();
        assert_eq!(roundtrip_member, member_with_avatar);

        // Legacy FavoriteGifDto without content_sha256.
        let legacy_fav_json = format!(
            r#"{{"gif_key":"klipy:1","title":"Cat","attachment_id":null,"gif_url":"https://example.com/a.gif","preview_url":"https://example.com/p.gif","width":320,"height":240,"created_at":{ts_json}}}"#
        );
        let fav: FavoriteGifDto = serde_json::from_str(&legacy_fav_json).unwrap();
        assert_eq!(fav.content_sha256, None);
        assert!(
            !serde_json::to_string(&fav)
                .unwrap()
                .contains("content_sha256")
        );

        let fav_with_hash = FavoriteGifDto {
            content_sha256: Some("abc123def456".to_owned()),
            ..fav
        };
        let roundtrip_fav: FavoriteGifDto =
            serde_json::from_str(&serde_json::to_string(&fav_with_hash).unwrap()).unwrap();
        assert_eq!(roundtrip_fav, fav_with_hash);

        // Legacy AttachmentDto without sha256 and source_gif_key.
        let legacy_att_json = format!(
            r#"{{"id":"{attachment_id}","chat_id":"{chat_id}","uploader_id":"{user_id}","kind":"image","original_filename":"cat.gif","mime_type":"image/gif","size_bytes":1024,"width":320,"height":240,"created_at":{ts_json}}}"#
        );
        let att: AttachmentDto = serde_json::from_str(&legacy_att_json).unwrap();
        assert_eq!(att.thumbhash, None);
        assert_eq!(att.sha256, None);
        assert_eq!(att.source_gif_key, None);
        let serialized_att = serde_json::to_string(&att).unwrap();
        assert!(!serialized_att.contains("sha256"));
        assert!(!serialized_att.contains("source_gif_key"));

        let att_with_meta = AttachmentDto {
            sha256: Some("0123456789abcdef".to_owned()),
            source_gif_key: Some("klipy:1".to_owned()),
            ..att
        };
        let roundtrip_att: AttachmentDto =
            serde_json::from_str(&serde_json::to_string(&att_with_meta).unwrap()).unwrap();
        assert_eq!(roundtrip_att, att_with_meta);

        // Legacy ImportGifRequest without gif_key.
        let legacy_import: ImportGifRequest =
            serde_json::from_str(r#"{"gif_url":"https://example.com/a.gif","title":"Cat"}"#)
                .unwrap();
        assert_eq!(legacy_import.gif_key, None);
        assert_eq!(legacy_import.attachment_id, None);

        let import_with_key = ImportGifRequest {
            gif_url: Some("https://example.com/a.gif".to_owned()),
            attachment_id: Some(attachment_id),
            title: Some("Cat".to_owned()),
            gif_key: Some("klipy:1".to_owned()),
        };
        let roundtrip_import: ImportGifRequest =
            serde_json::from_str(&serde_json::to_string(&import_with_key).unwrap()).unwrap();
        assert_eq!(roundtrip_import, import_with_key);
    }

    #[test]
    fn gif_categories_and_stickers_serde_roundtrip() {
        let categories = GifCategoriesResponse {
            configured: true,
            categories: vec![GifCategoryDto {
                name: "Reactions".to_owned(),
                query: "reactions".to_owned(),
                preview_url: "https://example.com/reactions.gif".to_owned(),
            }],
        };
        let roundtrip_categories: GifCategoriesResponse =
            serde_json::from_str(&serde_json::to_string(&categories).unwrap()).unwrap();
        assert_eq!(roundtrip_categories, categories);

        let stickers = StickerSearchResponse {
            configured: true,
            items: vec![StickerItemDto {
                id: "stk-1".to_owned(),
                title: "Wave".to_owned(),
                sticker_url: "https://example.com/wave.webp".to_owned(),
                preview_url: "https://example.com/wave-preview.webp".to_owned(),
                width: 256,
                height: 256,
            }],
            has_next: true,
            next_page: 2,
        };
        let roundtrip_stickers: StickerSearchResponse =
            serde_json::from_str(&serde_json::to_string(&stickers).unwrap()).unwrap();
        assert_eq!(roundtrip_stickers, stickers);

        // Minimal StickerSearchResponse / StickerItemDto rely on #[serde(default)].
        let minimal_stickers: StickerSearchResponse = serde_json::from_str(
            r#"{"configured":true,"items":[{"id":"stk-2","sticker_url":"https://example.com/s.png"}]}"#,
        )
        .unwrap();
        assert_eq!(
            minimal_stickers,
            StickerSearchResponse {
                configured: true,
                items: vec![StickerItemDto {
                    id: "stk-2".to_owned(),
                    title: String::new(),
                    sticker_url: "https://example.com/s.png".to_owned(),
                    preview_url: String::new(),
                    width: 0,
                    height: 0,
                }],
                has_next: false,
                next_page: 0,
            }
        );

        let import_sticker = ImportStickerRequest {
            sticker_url: "https://example.com/wave.webp".to_owned(),
            title: Some("Wave".to_owned()),
        };
        let roundtrip_import_sticker: ImportStickerRequest =
            serde_json::from_str(&serde_json::to_string(&import_sticker).unwrap()).unwrap();
        assert_eq!(roundtrip_import_sticker, import_sticker);

        let minimal_import_sticker: ImportStickerRequest =
            serde_json::from_str(r#"{"sticker_url":"https://example.com/wave.webp"}"#).unwrap();
        assert_eq!(
            minimal_import_sticker,
            ImportStickerRequest {
                sticker_url: "https://example.com/wave.webp".to_owned(),
                title: None,
            }
        );
    }

    #[test]
    fn hello_ack_backward_compat_omits_empty_negotiated_capabilities() {
        let legacy_json =
            r#"{"type":"hello_ack","chats":[],"online_user_ids":[],"active_calls":[]}"#;
        let parsed: ServerWsFrame = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(
            parsed,
            ServerWsFrame::HelloAck {
                chats: Vec::new(),
                online_user_ids: Vec::new(),
                active_calls: Vec::new(),
                negotiated_capabilities: Vec::new(),
            }
        );
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(
            !serialized.contains("negotiated_capabilities"),
            "empty negotiated_capabilities must be omitted on the wire: {serialized}"
        );
    }

    #[test]
    fn hello_ack_roundtrip_with_ws_zstd_v1() {
        assert_eq!(WS_CAP_ZSTD_V1, "ws_zstd_v1");
        let frame = ServerWsFrame::HelloAck {
            chats: Vec::new(),
            online_user_ids: Vec::new(),
            active_calls: Vec::new(),
            negotiated_capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
        };
        let json = serde_json::to_string(&frame).unwrap();
        assert!(json.contains("\"negotiated_capabilities\":[\"ws_zstd_v1\"]"));
        let back: ServerWsFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn lowbw_control_message_roundtrip_all_variants() {
        assert_eq!(LOWBW_DATA_TOPIC, "rudis.lowbw.v1");
        assert_eq!(SCREEN_TILE_DATA_TOPIC, "rudis.screen_tile.v1");

        let target_user_id = Uuid::new_v4();
        let want = LowBwControlMessage::WantScreenTiles {
            target_user_id,
            max_w: 1280,
            max_h: 720,
            budget_kbps: 45,
        };
        let want_json = serde_json::to_string(&want).unwrap();
        assert_eq!(
            want_json,
            format!(
                r#"{{"type":"want_screen_tiles","target_user_id":"{target_user_id}","max_w":1280,"max_h":720,"budget_kbps":45}}"#
            )
        );
        assert!(!want_json.contains("stream_epoch"));

        let variants = [
            LowBwControlMessage::PeerModeAnnounce {
                mode: EffectiveNetworkMode::Survival,
                max_video_kbps: 45,
            },
            LowBwControlMessage::PeerModeAnnounce {
                mode: EffectiveNetworkMode::Normal,
                max_video_kbps: 2500,
            },
            want,
            LowBwControlMessage::StopScreenTiles { target_user_id },
        ];
        for msg in variants {
            let json = serde_json::to_string(&msg).unwrap();
            let back: LowBwControlMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(back, msg);
        }
    }

    #[test]
    fn lowbw_control_message_rejects_unknown_type() {
        assert!(serde_json::from_str::<LowBwControlMessage>(r#"{"type":"unknown_msg"}"#).is_err());
        assert!(
            serde_json::from_str::<LowBwControlMessage>(
                r#"{"type":"want_screen_tiles","target_user_id":"not-a-uuid","max_w":1280,"max_h":720,"budget_kbps":45}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<LowBwControlMessage>(
                r#"{"type":"stop_screen_tiles","target_user_id":"bad"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn resumable_upload_dtos_roundtrip() {
        let client_upload_id = Uuid::new_v4();
        let upload_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let uploader_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();
        let ts = sample_ts();

        let init_req = ResumableUploadInitRequest {
            client_upload_id,
            mode: AttachmentUploadMode::File,
            filename: "archive.zip".to_owned(),
            mime_type: "application/zip".to_owned(),
            total_bytes: 5_242_880,
            sha256_expected: Some("deadbeef".to_owned()),
        };
        let init_req_json = serde_json::to_string(&init_req).unwrap();
        assert_eq!(
            serde_json::from_str::<ResumableUploadInitRequest>(&init_req_json).unwrap(),
            init_req
        );

        // Missing required fields must fail deserialization.
        assert!(
            serde_json::from_str::<ResumableUploadInitRequest>(
                r#"{"client_upload_id":"not-a-uuid","filename":"a.bin","mime_type":"application/octet-stream","total_bytes":10}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ResumableUploadInitRequest>(&format!(
                r#"{{"client_upload_id":"{client_upload_id}","filename":"a.bin"}}"#
            ))
            .is_err()
        );

        // Extra unknown field is ignored for forward compatibility, default mode is File.
        let with_extra: ResumableUploadInitRequest = serde_json::from_str(&format!(
            r#"{{"client_upload_id":"{client_upload_id}","filename":"a.bin","mime_type":"application/octet-stream","total_bytes":10,"future_field":true}}"#
        ))
        .unwrap();
        assert_eq!(with_extra.mode, AttachmentUploadMode::File);
        assert_eq!(with_extra.sha256_expected, None);

        // Uploading init response omits null attachment.
        let uploading_resp = ResumableUploadInitResponse {
            upload_id,
            chunk_size: 16_384,
            received_bytes: 32_768,
            status: ResumableUploadStatus::Uploading,
            attachment: None,
        };
        let uploading_json = serde_json::to_string(&uploading_resp).unwrap();
        assert!(!uploading_json.contains("attachment"));
        assert_eq!(
            serde_json::from_str::<ResumableUploadInitResponse>(&uploading_json).unwrap(),
            uploading_resp
        );

        // Completed init response carries AttachmentDto.
        let completed_resp = ResumableUploadInitResponse {
            upload_id,
            chunk_size: 262_144,
            received_bytes: 1024,
            status: ResumableUploadStatus::Completed,
            attachment: Some(AttachmentDto {
                id: att_id,
                chat_id,
                uploader_id,
                kind: AttachmentKind::File,
                original_filename: "archive.zip".to_owned(),
                mime_type: "application/zip".to_owned(),
                size_bytes: 1024,
                width: None,
                height: None,
                thumbhash: None,
                sha256: Some("deadbeef".to_owned()),
                source_gif_key: None,
                created_at: ts,
            }),
        };
        let completed_json = serde_json::to_string(&completed_resp).unwrap();
        assert_eq!(
            serde_json::from_str::<ResumableUploadInitResponse>(&completed_json).unwrap(),
            completed_resp
        );

        let chunk_resp = ResumableUploadChunkResponse {
            upload_id,
            received_bytes: 65_536,
            total_bytes: 5_242_880,
        };
        assert_eq!(
            serde_json::from_str::<ResumableUploadChunkResponse>(
                &serde_json::to_string(&chunk_resp).unwrap()
            )
            .unwrap(),
            chunk_resp
        );

        let conflict = ResumableUploadConflict {
            received_bytes: 32_768,
        };
        assert_eq!(
            serde_json::from_str::<ResumableUploadConflict>(
                &serde_json::to_string(&conflict).unwrap()
            )
            .unwrap(),
            conflict
        );

        // Invalid status variant is rejected.
        assert!(serde_json::from_str::<ResumableUploadStatus>("\"paused\"").is_err());
    }

    #[test]
    fn network_mode_preference_default_is_auto() {
        assert_eq!(
            NetworkModePreference::default(),
            NetworkModePreference::Auto
        );
        assert_eq!(
            NetworkTransportClass::default(),
            NetworkTransportClass::Unknown
        );
        assert_eq!(
            EffectiveNetworkMode::default(),
            EffectiveNetworkMode::Normal
        );

        for pref in [
            NetworkModePreference::Auto,
            NetworkModePreference::Normal,
            NetworkModePreference::LowBandwidth,
        ] {
            let json = serde_json::to_string(&pref).unwrap();
            assert_eq!(
                serde_json::from_str::<NetworkModePreference>(&json).unwrap(),
                pref
            );
        }
        assert_eq!(
            serde_json::to_string(&NetworkModePreference::LowBandwidth).unwrap(),
            "\"low_bandwidth\""
        );

        for transport in [
            NetworkTransportClass::Unknown,
            NetworkTransportClass::WifiOrEthernet,
            NetworkTransportClass::Cellular,
            NetworkTransportClass::Offline,
        ] {
            let json = serde_json::to_string(&transport).unwrap();
            assert_eq!(
                serde_json::from_str::<NetworkTransportClass>(&json).unwrap(),
                transport
            );
        }

        for mode in [EffectiveNetworkMode::Normal, EffectiveNetworkMode::Survival] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(
                serde_json::from_str::<EffectiveNetworkMode>(&json).unwrap(),
                mode
            );
        }

        assert!(serde_json::from_str::<NetworkModePreference>("\"turbo\"").is_err());
        assert!(serde_json::from_str::<EffectiveNetworkMode>("\"degraded\"").is_err());
    }
}
