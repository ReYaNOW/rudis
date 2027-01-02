//! Platform-independent client core for Rudis.

pub mod call_fsm;
pub mod diagnostics;
pub mod format;
pub mod http_client;
pub mod network_mode;
pub mod outbox;
pub mod picker_cache;
pub mod runtime;
pub mod store;
pub mod survival_arbiter;
pub mod telemetry;
pub mod traits;
pub mod ui_contract;
pub mod updater;
pub mod ws_codec;
pub mod ws_sync;

use rudis_proto::AppVersion;
pub use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, NetworkTransportClass};

/// Default Rudis server URL used on the login screen and for startup update checks.
pub const DEFAULT_SERVER_URL: &str = match option_env!("RUDIS_DEFAULT_SERVER_URL") {
    Some(url) if !url.is_empty() => url,
    _ => "https://rudis.wexy-dev.ru",
};

/// Returns the compile-time application version parsed from `CARGO_PKG_VERSION`.
#[must_use]
pub fn current_app_version() -> AppVersion {
    env!("CARGO_PKG_VERSION")
        .parse()
        .unwrap_or(AppVersion::new(0, 1, 0))
}

/// Returns the compile-time update target platform key (e.g. `linux-x86_64`, `macos-aarch64`).
#[must_use]
pub fn current_target_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub use call_fsm::{
    CallFsm, CallFsmConfig, DEFAULT_MASTER_OUTPUT_VOLUME, DEFAULT_MIC_GAIN, DEFAULT_PEER_VOLUME,
    DEFAULT_RINGING_TIMEOUT, DEFAULT_VAD_THRESHOLD_DB, MAX_PEER_VOLUME, MIN_PEER_VOLUME,
    SPEAKING_HOLD_DURATION, SPEAKING_LEVEL_THRESHOLD, clamp_peer_volume, sanitize_audio_gain,
    sanitize_vad_threshold,
};
pub use diagnostics::{
    DEFAULT_DIAGNOSTIC_LOG_BYTES, DEFAULT_DIAGNOSTIC_LOG_LINES, DiagnosticContext,
    PENDING_CRASH_DIR, PENDING_CRASH_STORAGE_PATH, PendingCrashMarker,
    TELEMETRY_QUEUE_STORAGE_PATH, build_pending_crash_marker, current_diagnostic_context,
    decode_pending_crash_marker, detect_os_version, encode_pending_crash_marker,
    is_pending_crash_path, normalize_diagnostic_server_url, pending_crash_storage_path,
    read_tail_sanitized_log, sanitize_diagnostic_text, set_active_diagnostic_context,
    set_os_version_override, telemetry_queue_storage_path,
};
pub use format::format_human_bytes;
pub use http_client::{
    AvatarFetchOutcome, HttpClient, HttpError, ProbeMeasurement, ResumableDownloadOutcome,
    ResumableDownloadSpec, ResumableUploadSpec, SessionTokens, TokenRefreshHook,
};
pub use outbox::{
    DiskOutbox, DiskOutboxEntry, DiskOutboxStatus, OUTBOX_ATTACHMENT_EXPIRED_MESSAGE,
    OUTBOX_BACKOFF_SECS, OUTBOX_STORAGE_PATH, classify_outbox_error, outbox_backoff_delay,
};
pub use runtime::{CoreRuntime, CoreRuntimeConfig, IMAGE_PREVIEW_RETRY_DELAYS};
pub use store::{
    AppState, AttachmentCache, AvatarImageCache, DEFAULT_ATTACHMENT_CACHE_BYTES, GifPreviewCache,
    MAX_AVATAR_IMAGE_BYTES, MAX_AVATAR_IMAGE_COUNT, MAX_DECODED_IMAGE_BYTES,
    MAX_DECODED_IMAGE_COUNT, MAX_GIF_ANIMATED_BYTES, MAX_GIF_ANIMATED_COUNT, MAX_GIF_COMPACT_BYTES,
    MAX_GIF_COMPACT_COUNT, MAX_GIF_PREVIEW_COUNT, OutboxEntry, PEER_TELEMETRY_TTL,
    PeerTelemetryEntry, SECRET_STORE_CORRUPTED_WARNING, SECRET_STORE_WARNING, SESSION_SECRET_KEY,
    StoredSession, dedup_favorite_gifs, normalize_gif_url_key,
};
pub use telemetry::{
    CALL_SAMPLE_MIN_INTERVAL, DEFAULT_TELEMETRY_RETRY_BASE_DELAY, MAX_BUFFERED_EVENTS,
    MAX_PERSISTED_TELEMETRY_EVENTS, MAX_TELEMETRY_BATCH_SIZE, PIPELINE_LOG_SUMMARY_INTERVAL,
    PipelineCounterDeltas, PipelineTelemetryTracker, SCREEN_LOW_BITRATE_THRESHOLD_KBPS,
    SCREEN_LOW_BITRATE_TICKS_THRESHOLD, ScreenShareTelemetryTracker, TELEMETRY_EVENT_TTL_DAYS,
    TELEMETRY_FLUSH_INTERVAL, TelemetryCollector, classify_screen_share_stop_reason,
    screen_audio_fallback_code, screen_share_failed_code,
};
pub use traits::{
    AudioAppSourceInfo, BoxFuture, CallPipelineTelemetry, CorePreparedUpdate,
    CoreStagedArtifactKind, CoreUpdateError, CoreUpdateTargetAccess, CountingUiWaker, DeviceId,
    FrameSink, GlobalHotkeyAction, GlobalHotkeyBackendStatus, GlobalHotkeysConfig, HotkeyBinding,
    HotkeyKey, InMemorySecretStore, InMemoryStorage, JoinParams, LocalScreenShareState,
    MediaDevice, MediaEngine, MediaEngineError, MediaEvent, MemoryPartFileStorage, MockMediaEngine,
    MockMediaSnapshot, MockNetworkProfileCall, MockRoomDataCall, MockTrackSubscriptionCall,
    ModifierSet, NoopNotificationSink, NoopUpdateInstaller, NotificationSink, PartFileStorage,
    RemoteScreenState, RemoteTrackKind, RemoteVideoQuality, ScreenAudioMode, ScreenContentType,
    ScreenFrameRate, ScreenResolution, ScreenShareConfig, ScreenShareDefaults, ScreenSourceInfo,
    ScreenSourceKind, SecretStore, SecretStoreError, StateStorage, StorageError, StoredFileEntry,
    TileScreenSubscription, UiVideoFrame, UiWaker, UpdateInstaller, VideoColorSpace, VideoSlot,
    VoiceMode, YuvI420Frame, parse_legacy_ptt_key,
};
pub use ui_contract::{
    ActiveCallState, AppStateSnapshot, AttachmentLoadState, AuthPhase, CallParticipantView,
    ChatSummaryView, ClientSettingsView, ConnectionQuality, CoreCommand, DiagnosticReportStatus,
    GifPreviewState, IncomingCallState, MemoryTrimLevel, OutboxItemView, OutboxStatus,
    SurvivalVideoStatus, UpdateOfferView, UpdateUiState, WsConnectionState,
};
pub use ws_sync::{
    BackoffPolicy, HelloSyncPlan, WsSyncClient, WsSyncEvent, WsSyncHandle, compute_hello_sync_plan,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rudis_proto::{AttachmentUploadMode, CreateInviteRequest, UpdateAdminSettingsRequest};
    use uuid::Uuid;

    use super::*;

    struct CollectingSink {
        frames: Vec<UiVideoFrame>,
    }

    impl FrameSink for CollectingSink {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.frames.push(frame.clone());
        }
    }

    #[tokio::test]
    async fn mock_media_engine_supports_arc_dyn_and_video_polling() {
        let mock = Arc::new(MockMediaEngine::new());
        let engine: Arc<dyn MediaEngine> = mock.clone();

        mock.set_devices(
            vec![MediaDevice {
                id: "mic-1".to_string(),
                name: "Desk Mic".to_string(),
                is_default: true,
            }],
            vec![MediaDevice {
                id: "spk-1".to_string(),
                name: "Headphones".to_string(),
                is_default: true,
            }],
            vec![MediaDevice {
                id: "cam-1".to_string(),
                name: "Webcam".to_string(),
                is_default: true,
            }],
        );

        assert_eq!(engine.list_audio_inputs().unwrap().len(), 1);
        assert_eq!(engine.list_audio_outputs().unwrap().len(), 1);
        assert_eq!(engine.list_cameras().unwrap().len(), 1);

        let mut rx = engine.subscribe_events();
        let local_user_id = Uuid::new_v4();
        let remote_user_id = Uuid::new_v4();

        engine
            .join_room(JoinParams {
                url: "wss://lk.example.test".to_string(),
                token: "jwt-1".to_string(),
                local_user_id,
                with_video: true,
                audio_in: Some("mic-1".to_string()),
                audio_out: Some("spk-1".to_string()),
                camera: Some("cam-1".to_string()),
                ai_noise_suppression: true,
                effective_mode: rudis_proto::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .unwrap();
        assert_eq!(rx.recv().await.unwrap(), MediaEvent::Connected);

        engine.refresh_token("jwt-2".to_string()).await.unwrap();
        engine.set_deafened(true).unwrap();
        engine
            .set_voice_mode(VoiceMode::PushToTalk { active: true })
            .unwrap();
        engine.set_peer_volume(remote_user_id, 1.5).unwrap();
        assert!(engine.set_peer_volume(remote_user_id, 2.5).is_err());

        let frame = UiVideoFrame {
            slot: VideoSlot::Remote(remote_user_id),
            version: 7,
            width: 2,
            height: 2,
            premul_rgba: Arc::from(vec![255u8; 16]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: false,
        };
        mock.set_video_frames(vec![frame.clone()]);
        let mut sink = CollectingSink { frames: Vec::new() };
        engine.poll_video_frames(&mut sink);
        assert_eq!(sink.frames, vec![frame]);

        engine.leave_room().await.unwrap();
        assert_eq!(
            rx.recv().await.unwrap(),
            MediaEvent::Disconnected {
                reason: "local_leave".to_string()
            }
        );

        let snap = mock.snapshot();
        assert!(snap.active_room.is_none());
        assert_eq!(snap.refreshed_tokens, vec!["jwt-2".to_string()]);
        assert_eq!(snap.leave_count, 1);
        assert!(snap.muted);
        assert!(snap.deafened);
        assert_eq!(snap.peer_volumes.get(&remote_user_id), Some(&1.5));
    }

    #[test]
    fn in_memory_storage_supports_scoped_cache_listing_and_cleanup() {
        let storage = InMemoryStorage::new();
        storage.write_file("settings.json", b"{}").unwrap();
        storage
            .write_file("cache/scope-a/att1.bin", b"abc")
            .unwrap();
        storage
            .write_file("cache/scope-a/att2.bin", b"abcdef")
            .unwrap();
        storage.write_file("cache/scope-b/att3.bin", b"z").unwrap();

        assert_eq!(
            storage.read_file("cache/scope-a/att1.bin").unwrap(),
            Some(b"abc".to_vec())
        );

        let scope_a = storage.list_files("cache/scope-a").unwrap();
        assert_eq!(scope_a.len(), 2);
        assert_eq!(scope_a[0].size_bytes, 3);
        assert_eq!(scope_a[1].size_bytes, 6);
        assert!(scope_a[1].modified_unix_ms > scope_a[0].modified_unix_ms);

        storage.remove_dir_all("cache/scope-a").unwrap();
        assert!(storage.list_files("cache/scope-a").unwrap().is_empty());
        assert_eq!(storage.list_files("cache/scope-b").unwrap().len(), 1);
        assert!(storage.read_file("settings.json").unwrap().is_some());

        storage.delete_file("settings.json").unwrap();
        assert!(storage.read_file("settings.json").unwrap().is_none());
        assert!(storage.write_file("../escape.txt", b"no").is_err());
    }

    #[test]
    fn in_memory_secret_store_handles_crud_and_unavailable_fallback() {
        let store = InMemorySecretStore::new();
        store.save_secret("refresh_token", b"secret-1").unwrap();
        assert_eq!(
            store.load_secret("refresh_token").unwrap(),
            Some(b"secret-1".to_vec())
        );
        store.delete_secret("refresh_token").unwrap();
        assert_eq!(store.load_secret("refresh_token").unwrap(), None);

        store.set_unavailable(true);
        assert!(matches!(
            store.save_secret("refresh_token", b"secret-2"),
            Err(SecretStoreError::Unavailable(_))
        ));
    }

    #[test]
    fn ui_contract_defaults_and_commands_cover_stage1_flows() {
        let snap = AppStateSnapshot::default();
        assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
        assert_eq!(snap.ws_state, WsConnectionState::Disconnected);
        assert!(snap.settings.minimize_to_tray);
        assert!(snap.settings.notifications_enabled);
        assert!(snap.settings.sounds_enabled);
        assert!(!snap.settings.autoscroll_on_typing);

        let chat_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let commands = [
            CoreCommand::ProbeServerInfo {
                server_url: "https://chat.example.test".to_string(),
            },
            CoreCommand::LoadUsers,
            CoreCommand::SetWindowFocused(true),
            CoreCommand::UploadAttachment {
                chat_id,
                filename: "photo.png".to_string(),
                mime_type: "image/png".to_string(),
                bytes: vec![1, 2, 3],
                mode: AttachmentUploadMode::Image,
            },
            CoreCommand::SetPeerVolume {
                user_id,
                gain: 1.25,
            },
            CoreCommand::AdminUpdateSettings(UpdateAdminSettingsRequest::default()),
            CoreCommand::AdminCreateInvite(CreateInviteRequest::default()),
        ];
        assert_eq!(commands.len(), 7);

        let waker = CountingUiWaker::new();
        waker.wake();
        assert_eq!(waker.wake_count(), 1);
    }

    #[test]
    fn parse_legacy_ptt_key_accepts_valid_and_rejects_invalid() {
        assert_eq!(
            parse_legacy_ptt_key("V"),
            Some(HotkeyBinding {
                key: HotkeyKey::KeyV,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("KeyV"),
            Some(HotkeyBinding {
                key: HotkeyKey::KeyV,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Space"),
            Some(HotkeyBinding {
                key: HotkeyKey::Space,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("F1"),
            Some(HotkeyBinding {
                key: HotkeyKey::F1,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Backquote"),
            Some(HotkeyBinding {
                key: HotkeyKey::Backquote,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Mouse4"),
            Some(HotkeyBinding {
                key: HotkeyKey::Mouse4,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Mouse5"),
            Some(HotkeyBinding {
                key: HotkeyKey::Mouse5,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Digit0"),
            Some(HotkeyBinding {
                key: HotkeyKey::Digit0,
                modifiers: ModifierSet::default(),
            })
        );
        assert_eq!(
            parse_legacy_ptt_key("Ctrl+Shift+M"),
            Some(HotkeyBinding {
                key: HotkeyKey::KeyM,
                modifiers: ModifierSet {
                    ctrl: true,
                    alt: false,
                    shift: true,
                    super_key: false,
                },
            })
        );

        for bad in [
            "",
            "   ",
            "garbage",
            "UnknownKey",
            "KeyZZ",
            "F0",
            "F25",
            "Mouse6",
            "Ctrl+",
            "+V",
            "Ctrl++V",
            "NotAMod+V",
            "Key()",
            "Key(abc)",
            "Key(-1)",
            "Key(114)",
            "Key(999)",
        ] {
            assert_eq!(parse_legacy_ptt_key(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn parse_legacy_ptt_key_migrates_winit_keycode_discriminants() {
        let cases = [
            ("Key(0)", HotkeyKey::Backquote),
            ("Key(5)", HotkeyKey::Digit0),
            ("Key(14)", HotkeyKey::Digit9),
            ("Key(19)", HotkeyKey::KeyA),
            ("Key(20)", HotkeyKey::KeyB),
            ("Key(40)", HotkeyKey::KeyV),
            ("Key(44)", HotkeyKey::KeyZ),
            ("Key(53)", HotkeyKey::CapsLock),
            ("Key(62)", HotkeyKey::Space),
            ("Key(63)", HotkeyKey::Tab),
            ("Key(84)", HotkeyKey::Numpad0),
            ("Key(93)", HotkeyKey::Numpad9),
            ("Key(119)", HotkeyKey::Pause),
            ("Key(159)", HotkeyKey::F1),
            ("Key(170)", HotkeyKey::F12),
            ("Key(182)", HotkeyKey::F24),
            ("key( 159 )", HotkeyKey::F1),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_legacy_ptt_key(raw),
                Some(HotkeyBinding {
                    key: expected,
                    modifiers: ModifierSet::default(),
                }),
                "failed for {raw:?}"
            );
        }

        assert_eq!(
            parse_legacy_ptt_key("Ctrl+Key(159)"),
            Some(HotkeyBinding {
                key: HotkeyKey::F1,
                modifiers: ModifierSet {
                    ctrl: true,
                    alt: false,
                    shift: false,
                    super_key: false,
                },
            })
        );
    }

    #[test]
    fn hotkey_binding_display_label_formats_modifiers_and_keys() {
        let plain = HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        };
        assert_eq!(plain.display_label(), "V");

        let chord = HotkeyBinding {
            key: HotkeyKey::Mouse4,
            modifiers: ModifierSet {
                ctrl: true,
                alt: true,
                shift: false,
                super_key: true,
            },
        };
        assert_eq!(chord.display_label(), "Ctrl+Alt+Super+Mouse4");
    }

    #[test]
    fn client_settings_view_serde_backward_compatibility() {
        let legacy_json = r#"{
            "minimize_to_tray": true,
            "notifications_enabled": true,
            "sounds_enabled": false,
            "voice_mode": { "mode": "vad", "threshold_db": -40.0 },
            "vad_threshold": -40.0,
            "ptt_key": "Space",
            "selected_audio_input": null,
            "selected_audio_output": null,
            "selected_camera": null
        }"#;
        let legacy: ClientSettingsView =
            serde_json::from_str(legacy_json).expect("legacy settings must deserialize");
        assert_eq!(legacy.ptt_key, "Space");
        assert_eq!(legacy.hotkeys, None);
        assert_eq!(legacy.call_panel_height_dp, None);
        assert!(legacy.screen_volumes.is_empty());
        assert_eq!(legacy.screen_share_defaults, ScreenShareDefaults::default());

        let new_json = r#"{
            "minimize_to_tray": true,
            "notifications_enabled": true,
            "sounds_enabled": true,
            "voice_mode": { "mode": "vad", "threshold_db": -42.0 },
            "vad_threshold": -42.0,
            "selected_audio_input": null,
            "selected_audio_output": null,
            "selected_camera": null,
            "hotkeys": {
                "push_to_talk": null,
                "toggle_mute": { "key": "KeyM", "modifiers": { "ctrl": true } }
            }
        }"#;
        let new_cfg: ClientSettingsView =
            serde_json::from_str(new_json).expect("new settings without ptt_key must deserialize");
        assert_eq!(new_cfg.ptt_key, "KeyV");
        let hotkeys = new_cfg.hotkeys.expect("hotkeys must be Some");
        assert_eq!(hotkeys.push_to_talk, None);
        assert_eq!(
            hotkeys.toggle_mute,
            Some(HotkeyBinding {
                key: HotkeyKey::KeyM,
                modifiers: ModifierSet {
                    ctrl: true,
                    alt: false,
                    shift: false,
                    super_key: false,
                },
            })
        );
        assert_eq!(hotkeys.toggle_deafen, None);

        let omitted_tray_json = r#"{
            "notifications_enabled": true,
            "sounds_enabled": true,
            "voice_mode": { "mode": "vad", "threshold_db": -42.0 },
            "vad_threshold": -42.0,
            "selected_audio_input": null,
            "selected_audio_output": null,
            "selected_camera": null
        }"#;
        let omitted_tray: ClientSettingsView = serde_json::from_str(omitted_tray_json)
            .expect("settings without minimize_to_tray must deserialize");
        assert!(omitted_tray.minimize_to_tray);

        let empty_nested_json = r#"{
            "minimize_to_tray": false,
            "notifications_enabled": true,
            "sounds_enabled": true,
            "voice_mode": { "mode": "vad", "threshold_db": -42.0 },
            "vad_threshold": -42.0,
            "selected_audio_input": null,
            "selected_audio_output": null,
            "selected_camera": null,
            "hotkeys": {},
            "screen_share_defaults": {}
        }"#;
        let empty_nested: ClientSettingsView = serde_json::from_str(empty_nested_json)
            .expect("empty hotkeys and screen_share_defaults objects must deserialize");
        assert_eq!(empty_nested.hotkeys, Some(GlobalHotkeysConfig::default()));
        assert_eq!(
            empty_nested.screen_share_defaults,
            ScreenShareDefaults::default()
        );
    }

    #[test]
    fn global_hotkey_backend_status_handles_action() {
        assert!(
            !GlobalHotkeyBackendStatus::Unavailable.handles_action(GlobalHotkeyAction::PushToTalk)
        );
        let active = GlobalHotkeyBackendStatus::Active {
            backend: "x11".to_string(),
            bound_actions: vec![
                GlobalHotkeyAction::PushToTalk,
                GlobalHotkeyAction::ToggleMute,
            ],
        };
        assert!(active.handles_action(GlobalHotkeyAction::PushToTalk));
        assert!(active.handles_action(GlobalHotkeyAction::ToggleMute));
        assert!(!active.handles_action(GlobalHotkeyAction::ToggleDeafen));
    }
}
