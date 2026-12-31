use std::sync::Mutex;

use rudis_proto::{CallParticipantState, UserDto, UserKind};

use super::*;
use crate::traits::MockMediaEngine;

#[derive(Default)]
struct SoundRecorder {
    events: Mutex<Vec<&'static str>>,
}

impl SoundRecorder {
    fn events(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

impl NotificationSink for SoundRecorder {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}
    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
    fn stop_ringtone(&self) {}
    fn play_message_sound(&self) {}
    fn set_unread_badge(&self, _count: u32) {}

    fn play_mute_sound(&self) {
        self.events.lock().unwrap().push("mute");
    }

    fn play_unmute_sound(&self) {
        self.events.lock().unwrap().push("unmute");
    }

    fn play_deafen_sound(&self) {
        self.events.lock().unwrap().push("deafen");
    }

    fn play_undeafen_sound(&self) {
        self.events.lock().unwrap().push("undeafen");
    }

    fn play_call_join_sound(&self) {
        self.events.lock().unwrap().push("join");
    }

    fn play_call_leave_sound(&self) {
        self.events.lock().unwrap().push("leave");
    }
}

fn make_state_with_me(me_id: Uuid) -> AppState {
    let mut state = AppState::new();
    state.me = Some(UserDto {
        id: me_id,
        username: Some("me".to_string()),
        display_name: "Me".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: Utc::now(),
        last_seen_at: None,
    });
    state
}

fn make_start_resp(call_id: Uuid, chat_id: Uuid, me_id: Uuid, peer_id: Uuid) -> StartCallResponse {
    let now = Utc::now();
    StartCallResponse {
        call: CallDto {
            id: call_id,
            chat_id,
            kind: CallKind::Dm,
            status: CallStatus::Active,
            livekit_room: format!("room-{call_id}"),
            started_by: me_id,
            started_at: now,
            activated_at: Some(now),
            ended_at: None,
            end_reason: None,
            participants: vec![
                CallParticipantDto {
                    user_id: me_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(now),
                },
                CallParticipantDto {
                    user_id: peer_id,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(now),
                },
            ],
        },
        livekit_url: "wss://lk.test".to_string(),
        token: "jwt-test".to_string(),
        expires_in_secs: 600,
    }
}

fn is_speaking(state: &AppState, user_id: Uuid) -> bool {
    state
        .active_call
        .as_ref()
        .and_then(|c| c.participants.iter().find(|p| p.user_id == user_id))
        .is_some_and(|p| p.speaking)
}

#[tokio::test]
async fn persistent_mute_and_deafen_outside_call_applied_on_join_and_synced_in_call() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    assert!(!state.is_muted());
    assert!(!state.is_deafened());

    // Toggle mute outside a call
    fsm.set_muted(true, None, &media, &sounds, &mut state).await;
    assert!(state.is_muted());
    assert!(state.snapshot().is_muted());
    assert!(!state.is_deafened());

    // Deafen outside a call also forces mute; unmute clears deafen
    fsm.set_deafened(true, None, &media, &sounds, &mut state)
        .await;
    assert!(state.is_deafened());
    assert!(state.is_muted());

    fsm.set_muted(false, None, &media, &sounds, &mut state)
        .await;
    assert!(!state.is_muted());
    assert!(!state.is_deafened());

    // Re-enable deafen before joining a call
    fsm.set_deafened(true, None, &media, &sounds, &mut state)
        .await;
    assert!(state.is_deafened());
    assert!(state.is_muted());

    // Joining applies persisted muted + deafened to active_call and media engine
    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let active = state.active_call.as_ref().unwrap();
    assert!(active.muted);
    assert!(active.deafened);
    assert!(media.snapshot().muted);
    assert!(media.snapshot().deafened);
    assert!(
        active
            .participants
            .iter()
            .find(|p| p.user_id == me_id)
            .is_some_and(|p| p.muted && p.deafened)
    );

    // Unmuting inside the call clears both active_call and persistent state
    fsm.set_muted(false, None, &media, &sounds, &mut state)
        .await;
    assert!(!state.is_muted());
    assert!(!state.is_deafened());
    assert!(!state.active_call.as_ref().unwrap().muted);
    assert!(!state.active_call.as_ref().unwrap().deafened);

    // Muting inside the call persists after leaving
    fsm.set_muted(true, None, &media, &sounds, &mut state).await;
    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    assert!(state.active_call.is_none());
    assert!(state.is_muted());
    assert!(!state.is_deafened());
}

#[tokio::test]
async fn instant_vad_local_and_remote_levels_with_hold_mute_and_server_fallback() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();

    state.active_call = Some(ActiveCallState {
        call_id: Uuid::new_v4(),
        chat_id: Uuid::new_v4(),
        kind: CallKind::Dm,
        status: CallStatus::Active,
        started_at: Utc::now(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        participants: vec![
            CallParticipantView {
                user_id: me_id,
                display_name: "Me".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: peer_id,
                display_name: "Peer".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });

    // Server SpeakingChanged works as fallback before any level event arrives
    fsm.on_media_event(
        MediaEvent::SpeakingChanged {
            user_id: peer_id,
            speaking: true,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, peer_id));
    fsm.on_media_event(
        MediaEvent::SpeakingChanged {
            user_id: peer_id,
            speaking: false,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!is_speaking(&state, peer_id));

    // Local mic level turns speaking on immediately; stale server event cannot overwrite it
    fsm.on_media_event(
        MediaEvent::LocalMicLevel(0.10),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, me_id));
    fsm.on_media_event(
        MediaEvent::SpeakingChanged {
            user_id: me_id,
            speaking: false,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, me_id));

    // Low level keeps speaking alive during 200ms hold, then expires
    fsm.on_media_event(
        MediaEvent::LocalMicLevel(0.005),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fsm.on_speaking_hold_timeout(&mut state));
    assert!(is_speaking(&state, me_id));

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(fsm.on_speaking_hold_timeout(&mut state));
    assert!(!is_speaking(&state, me_id));

    // Muting clears local speaking immediately and blocks subsequent levels
    fsm.on_media_event(
        MediaEvent::LocalMicLevel(0.25),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, me_id));
    fsm.set_muted(true, None, &media, &sounds, &mut state).await;
    assert!(!is_speaking(&state, me_id));
    fsm.on_media_event(
        MediaEvent::LocalMicLevel(0.50),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!is_speaking(&state, me_id));

    // Remote audio level turns speaking on immediately, ignores stale server event,
    // holds on low non-zero level, and turns off immediately on 0.0
    fsm.on_media_event(
        MediaEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.08,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, peer_id));
    fsm.on_media_event(
        MediaEvent::SpeakingChanged {
            user_id: peer_id,
            speaking: false,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, peer_id));

    fsm.on_media_event(
        MediaEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.01,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, peer_id));

    fsm.on_media_event(
        MediaEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.0,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!is_speaking(&state, peer_id));

    // Remote hold also expires via timer when stream stops without 0.0
    fsm.on_media_event(
        MediaEvent::RemoteAudioLevel {
            user_id: peer_id,
            level: 0.09,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(is_speaking(&state, peer_id));
    tokio::time::sleep(SPEAKING_HOLD_DURATION + Duration::from_millis(10)).await;
    assert!(fsm.on_speaking_hold_timeout(&mut state));
    assert!(!is_speaking(&state, peer_id));
}

#[tokio::test]
async fn sound_callbacks_fire_for_mute_deafen_join_and_leave() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    fsm.set_muted(true, None, &media, &sounds, &mut state).await;
    fsm.set_muted(false, None, &media, &sounds, &mut state)
        .await;
    fsm.set_deafened(true, None, &media, &sounds, &mut state)
        .await;
    fsm.set_deafened(false, None, &media, &sounds, &mut state)
        .await;

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    fsm.leave_call(&http, &media, &sounds, &mut state).await;

    assert_eq!(
        sounds.events(),
        vec!["mute", "unmute", "deafen", "undeafen", "join", "leave"]
    );

    // Disabling sounds suppresses all callbacks
    sounds.clear();
    state.settings.sounds_enabled = false;
    fsm.set_muted(false, None, &media, &sounds, &mut state)
        .await;
    fsm.set_deafened(true, None, &media, &sounds, &mut state)
        .await;
    let resp2 = make_start_resp(Uuid::new_v4(), chat_id, me_id, peer_id);
    fsm.enter_call_room(resp2, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    assert!(sounds.events().is_empty());
}

#[tokio::test]
async fn set_peer_volume_for_self_routes_to_mic_gain_without_touching_peer_volumes() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let applied = fsm.set_peer_volume(me_id, 1.45, &media, &mut state);
    assert!((applied - 1.45).abs() < 1e-6);
    assert!((state.settings.mic_gain - 1.45).abs() < 1e-6);
    assert!(!state.settings.peer_volumes.contains_key(&me_id));
    assert!(!media.snapshot().peer_volumes.contains_key(&me_id));
    assert!((media.snapshot().input_gain - 1.45).abs() < 1e-6);

    let snap = state.snapshot();
    let self_card = snap
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == me_id)
        .unwrap();
    assert!((self_card.local_volume - 1.45).abs() < 1e-6);
    assert_eq!(self_card.mic_gain, Some(1.45));

    // Remote peer still uses peer_volumes and media.set_peer_volume
    let peer_applied = fsm.set_peer_volume(peer_id, 0.75, &media, &mut state);
    assert!((peer_applied - 0.75).abs() < 1e-6);
    assert_eq!(state.settings.peer_volumes.get(&peer_id), Some(&0.75));
    assert_eq!(media.snapshot().peer_volumes.get(&peer_id), Some(&0.75));
}

#[test]
fn mic_gain_and_master_output_volume_clamp_and_sanitize_non_finite() {
    let me_id = Uuid::new_v4();
    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();

    for (input, expected) in [
        (-0.5_f32, 0.0_f32),
        (3.2_f32, 2.0_f32),
        (f32::NAN, 1.0_f32),
        (f32::INFINITY, 1.0_f32),
        (f32::NEG_INFINITY, 1.0_f32),
        (1.35_f32, 1.35_f32),
    ] {
        let got_mic = fsm.set_mic_gain(input, &media, &mut state);
        assert!((got_mic - expected).abs() < 1e-6);
        assert!((state.settings.mic_gain - expected).abs() < 1e-6);
        assert!((media.snapshot().input_gain - expected).abs() < 1e-6);

        let got_out = fsm.set_master_output_volume(input, &media, &mut state);
        assert!((got_out - expected).abs() < 1e-6);
        assert!((state.settings.master_output_volume - expected).abs() < 1e-6);
        assert!((media.snapshot().master_output_volume - expected).abs() < 1e-6);
    }

    // MockMediaEngine directly rejects out-of-range and non-finite gains
    assert!(media.set_input_gain(-0.1).is_err());
    assert!(media.set_input_gain(2.1).is_err());
    assert!(media.set_input_gain(f32::NAN).is_err());
    assert!(media.set_input_gain(f32::INFINITY).is_err());
    assert!(media.set_master_output_volume(-0.1).is_err());
    assert!(media.set_master_output_volume(2.1).is_err());
    assert!(media.set_master_output_volume(f32::NAN).is_err());
    assert!(media.set_master_output_volume(f32::NEG_INFINITY).is_err());
}

#[tokio::test]
async fn call_peer_telemetry_updates_rtt_and_expires_after_6s_ttl() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    // Local RTT comes from ConnectionQualityChanged
    fsm.on_media_event(
        MediaEvent::ConnectionQualityChanged {
            rtt_ms: 28,
            jitter_ms: 3,
            loss_pct: 0.0,
            transport: "udp".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;

    // Incoming peer telemetry frame for active call
    fsm.on_ws_frame(
        &ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id: peer_id,
            rtt_ms: 47,
            vad_threshold_db_tenths: Some(-355),
            mic_gain_permille: Some(1250),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;

    let recorded_at = state.peer_telemetry.get(&peer_id).unwrap().updated_at;
    let snap_fresh = state.snapshot_at(recorded_at + Duration::from_secs(6));
    let active_fresh = snap_fresh.active_call.as_ref().unwrap();
    let self_view = active_fresh
        .participants
        .iter()
        .find(|p| p.user_id == me_id)
        .unwrap();
    assert_eq!(self_view.rtt_ms, Some(28));
    assert_eq!(self_view.vad_threshold_db, Some(-42.0));
    assert_eq!(self_view.mic_gain, Some(1.0));

    let peer_view_fresh = active_fresh
        .participants
        .iter()
        .find(|p| p.user_id == peer_id)
        .unwrap();
    assert_eq!(peer_view_fresh.rtt_ms, Some(47));
    assert_eq!(peer_view_fresh.vad_threshold_db, Some(-35.5));
    assert_eq!(peer_view_fresh.mic_gain, Some(1.25));

    // Past 6s TTL -> peer RTT expires to None, VAD/gain retained
    let after_ttl = recorded_at + Duration::from_secs(6) + Duration::from_millis(1);
    let snap_stale = state.snapshot_at(after_ttl);
    let peer_view_stale = snap_stale
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == peer_id)
        .unwrap();
    assert_eq!(peer_view_stale.rtt_ms, None);
    assert_eq!(peer_view_stale.vad_threshold_db, Some(-35.5));
    assert_eq!(peer_view_stale.mic_gain, Some(1.25));

    assert!(state.prune_expired_peer_rtt(after_ttl));
    assert!(!state.prune_expired_peer_rtt(after_ttl));
}

#[tokio::test]
async fn remote_audio_control_applies_temporarily_and_restores_on_clear_leave_and_disconnect() {
    let me_id = Uuid::new_v4();
    let admin_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    state.settings.vad_threshold = -42.0;
    state.settings.voice_mode = VoiceMode::Vad {
        threshold_db: -42.0,
    };
    state.settings.mic_gain = 1.0;

    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, admin_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    // Wrong call_id is ignored
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id: Uuid::new_v4(),
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-300),
            mic_gain_permille: Some(1500),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_none());

    // Wrong target_user_id is ignored
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: admin_id,
            vad_threshold_db_tenths: Some(-300),
            mic_gain_permille: Some(1500),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_none());

    // Valid override applies temporarily without changing saved settings
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-300),
            mic_gain_permille: Some(1500),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.settings.vad_threshold, -42.0);
    assert_eq!(state.settings.mic_gain, 1.0);
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::Vad {
            threshold_db: -30.0
        }
    );
    assert!((media.snapshot().input_gain - 1.5).abs() < 1e-6);
    let ov = state.remote_audio_override.as_ref().unwrap();
    assert_eq!(ov.call_id, call_id);
    assert_eq!(ov.actor_user_id, admin_id);
    assert_eq!(ov.vad_threshold_db, Some(-30.0));
    assert_eq!(ov.mic_gain, Some(1.5));

    // Manual SetVadThreshold clears only VAD field of override; SetMicGain clears remaining override
    fsm.set_vad_threshold(-38.0, &media, &mut state);
    assert_eq!(
        state
            .remote_audio_override
            .as_ref()
            .unwrap()
            .vad_threshold_db,
        None
    );
    assert_eq!(
        state.remote_audio_override.as_ref().unwrap().mic_gain,
        Some(1.5)
    );
    fsm.set_mic_gain(1.1, &media, &mut state);
    assert!(state.remote_audio_override.is_none());

    // Re-apply override, then ClearRemoteAudioOverride restores saved settings
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-250),
            mic_gain_permille: Some(1750),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(fsm.clear_remote_audio_override(&media, &mut state));
    assert!(state.remote_audio_override.is_none());
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::Vad {
            threshold_db: -38.0
        }
    );
    assert!((media.snapshot().input_gain - 1.1).abs() < 1e-6);

    // In PushToTalk mode with muted/deafened, override does not touch PTT/muted/deafened
    fsm.set_voice_mode(VoiceMode::PushToTalk { active: false }, &media, &mut state);
    fsm.set_deafened(true, None, &media, &sounds, &mut state)
        .await;
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-200),
            mic_gain_permille: Some(1600),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert!(media.snapshot().muted);
    assert!(media.snapshot().deafened);
    assert!((media.snapshot().input_gain - 1.6).abs() < 1e-6);

    // MediaEvent::Disconnected clears override and restores mic_gain
    fsm.on_media_event(
        MediaEvent::Disconnected {
            reason: "network".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_none());
    assert!((media.snapshot().input_gain - 1.1).abs() < 1e-6);

    // Re-apply and verify LeaveCall clears override and restores saved gain
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: None,
            mic_gain_permille: Some(1800),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_some());
    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    assert!(state.remote_audio_override.is_none());
    assert!((media.snapshot().input_gain - 1.1).abs() < 1e-6);
}

#[tokio::test]
async fn remote_vad_override_ignored_in_ptt_and_cleared_on_voice_mode_transitions() {
    let me_id = Uuid::new_v4();
    let admin_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    state.settings.vad_threshold = -42.0;
    state.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    state.settings.mic_gain = 1.0;

    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, admin_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    // VAD-only override in PushToTalk must not apply, must not record a phantom banner, and must not bump revision.
    let rev_before = state.revision;
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-250),
            mic_gain_permille: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_none());
    assert_eq!(state.revision, rev_before);
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );

    // Combined VAD + mic_gain in PushToTalk records only mic_gain, never a phantom vad_threshold_db.
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-250),
            mic_gain_permille: Some(1400),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    let ov = state.remote_audio_override.as_ref().unwrap();
    assert_eq!(ov.vad_threshold_db, None);
    assert_eq!(ov.mic_gain, Some(1.4));

    // Switch to VAD, apply both VAD + mic_gain, then switch VAD -> PushToTalk:
    // vad_threshold_db must be cleared while mic_gain remains active.
    fsm.set_voice_mode(
        VoiceMode::Vad {
            threshold_db: -40.0,
        },
        &media,
        &mut state,
    );
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-280),
            mic_gain_permille: Some(1500),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(
        state
            .remote_audio_override
            .as_ref()
            .unwrap()
            .vad_threshold_db,
        Some(-28.0)
    );
    fsm.set_voice_mode(VoiceMode::PushToTalk { active: false }, &media, &mut state);
    let ov = state.remote_audio_override.as_ref().unwrap();
    assert_eq!(ov.vad_threshold_db, None);
    assert_eq!(ov.mic_gain, Some(1.5));

    // VAD-only override cleared completely when transitioning VAD -> PushToTalk via set_voice_mode or set_ptt_active.
    assert!(fsm.clear_remote_audio_override(&media, &mut state));
    fsm.set_voice_mode(
        VoiceMode::Vad {
            threshold_db: -40.0,
        },
        &media,
        &mut state,
    );
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-260),
            mic_gain_permille: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_some());
    fsm.set_voice_mode(VoiceMode::PushToTalk { active: false }, &media, &mut state);
    assert!(state.remote_audio_override.is_none());

    fsm.set_voice_mode(
        VoiceMode::Vad {
            threshold_db: -40.0,
        },
        &media,
        &mut state,
    );
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-260),
            mic_gain_permille: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.remote_audio_override.is_some());
    fsm.set_ptt_active(true, &media, &mut state);
    assert!(state.remote_audio_override.is_none());
}

#[tokio::test]
async fn pipeline_telemetry_preserves_video_render_ms_and_clears_on_leave() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    state.client_log_path = Some("/tmp/rudis-client.log".to_string());
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    state.call_pipeline_telemetry.video_render_ms = Some(2.75);
    let incoming = CallPipelineTelemetry {
        audio_capture_ms: Some(10.0),
        network_rtt_ms: Some(34),
        playout_underrun_events: 1,
        video_decode_ms: Some(4.5),
        video_render_ms: None,
        ..CallPipelineTelemetry::default()
    };
    fsm.on_media_event(
        MediaEvent::PipelineTelemetry(incoming),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;

    let snap = state.snapshot();
    assert_eq!(snap.call_pipeline_telemetry.audio_capture_ms, Some(10.0));
    assert_eq!(snap.call_pipeline_telemetry.network_rtt_ms, Some(34));
    assert_eq!(snap.call_pipeline_telemetry.playout_underrun_events, 1);
    assert_eq!(snap.call_pipeline_telemetry.video_decode_ms, Some(4.5));
    assert_eq!(snap.call_pipeline_telemetry.video_render_ms, Some(2.75));

    // Leaving call clears call_pipeline_telemetry and peer_telemetry, preserving client_log_path
    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    let snap_after = state.snapshot();
    assert_eq!(
        snap_after.call_pipeline_telemetry,
        CallPipelineTelemetry::default()
    );
    assert_eq!(
        snap_after.client_log_path.as_deref(),
        Some("/tmp/rudis-client.log")
    );
}
