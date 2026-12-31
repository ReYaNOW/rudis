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
        local_screen_share: None,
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
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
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
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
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
