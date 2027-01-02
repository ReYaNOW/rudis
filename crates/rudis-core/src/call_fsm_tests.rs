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
        avatar_hash: None,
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
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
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

struct RecordingMediaEngine {
    inner: MockMediaEngine,
    force_ptt_release_calls: std::sync::atomic::AtomicUsize,
    screen_volumes: Mutex<HashMap<Uuid, f32>>,
    order_log: Option<std::sync::Arc<Mutex<Vec<&'static str>>>>,
    call_log: Mutex<Vec<&'static str>>,
}

impl RecordingMediaEngine {
    fn new() -> Self {
        Self {
            inner: MockMediaEngine::new(),
            force_ptt_release_calls: std::sync::atomic::AtomicUsize::new(0),
            screen_volumes: Mutex::new(HashMap::new()),
            order_log: None,
            call_log: Mutex::new(Vec::new()),
        }
    }

    fn with_order_log(order_log: std::sync::Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            inner: MockMediaEngine::new(),
            force_ptt_release_calls: std::sync::atomic::AtomicUsize::new(0),
            screen_volumes: Mutex::new(HashMap::new()),
            order_log: Some(order_log),
            call_log: Mutex::new(Vec::new()),
        }
    }

    fn call_log(&self) -> Vec<&'static str> {
        self.call_log.lock().unwrap().clone()
    }

    fn force_ptt_release_count(&self) -> usize {
        self.force_ptt_release_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn screen_volume(&self, user_id: Uuid) -> Option<f32> {
        self.screen_volumes.lock().unwrap().get(&user_id).copied()
    }
}

impl MediaEngine for RecordingMediaEngine {
    fn list_audio_inputs(
        &self,
    ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
        self.inner.list_audio_inputs()
    }
    fn list_audio_outputs(
        &self,
    ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
        self.inner.list_audio_outputs()
    }
    fn list_cameras(
        &self,
    ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
        self.inner.list_cameras()
    }
    fn set_audio_input(
        &self,
        device_id: Option<crate::traits::DeviceId>,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.set_audio_input(device_id)
    }
    fn set_audio_output(
        &self,
        device_id: Option<crate::traits::DeviceId>,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.set_audio_output(device_id)
    }
    fn start_mic_test(
        &self,
        device_id: Option<crate::traits::DeviceId>,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.start_mic_test(device_id)
    }
    fn stop_mic_test(&self) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.stop_mic_test()
    }
    fn start_camera_preview(
        &self,
        device_id: Option<crate::traits::DeviceId>,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.start_camera_preview(device_id)
    }
    fn stop_camera_preview(&self) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.stop_camera_preview()
    }
    fn join_room(
        &self,
        params: JoinParams,
    ) -> crate::traits::BoxFuture<'_, Result<(), crate::traits::MediaEngineError>> {
        self.call_log.lock().unwrap().push("join_room");
        self.inner.join_room(params)
    }
    fn refresh_token(
        &self,
        token: String,
    ) -> crate::traits::BoxFuture<'_, Result<(), crate::traits::MediaEngineError>> {
        self.inner.refresh_token(token)
    }
    fn leave_room(
        &self,
    ) -> crate::traits::BoxFuture<'_, Result<(), crate::traits::MediaEngineError>> {
        if let Some(log) = self.order_log.as_ref() {
            log.lock().unwrap().push("media.leave_room");
        }
        self.inner.leave_room()
    }
    fn set_mic_muted(&self, muted: bool) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log.lock().unwrap().push("set_mic_muted");
        self.inner.set_mic_muted(muted)
    }
    fn set_deafened(&self, deafened: bool) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log.lock().unwrap().push("set_deafened");
        self.inner.set_deafened(deafened)
    }
    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log.lock().unwrap().push("set_voice_mode");
        self.inner.set_voice_mode(mode)
    }
    fn set_input_gain(&self, gain: f32) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log.lock().unwrap().push("set_input_gain");
        self.inner.set_input_gain(gain)
    }
    fn set_master_output_volume(&self, gain: f32) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log
            .lock()
            .unwrap()
            .push("set_master_output_volume");
        self.inner.set_master_output_volume(gain)
    }
    fn set_ai_noise_suppression(
        &self,
        enabled: bool,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log
            .lock()
            .unwrap()
            .push("set_ai_noise_suppression");
        self.inner.set_ai_noise_suppression(enabled)
    }
    fn set_peer_volume(
        &self,
        user_id: Uuid,
        gain: f32,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.set_peer_volume(user_id, gain)
    }
    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<crate::traits::DeviceId>,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.inner.set_camera_enabled(enabled, device_id)
    }
    fn update_screen_share(
        &self,
        _resolution: crate::traits::ScreenResolution,
        _fps: crate::traits::ScreenFrameRate,
        _content_type: crate::traits::ScreenContentType,
        _audio_mode: crate::traits::ScreenAudioMode,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.call_log.lock().unwrap().push("update_screen_share");
        Ok(())
    }
    fn set_screen_share_volume(
        &self,
        user_id: Uuid,
        gain: f32,
    ) -> Result<(), crate::traits::MediaEngineError> {
        self.screen_volumes.lock().unwrap().insert(user_id, gain);
        Ok(())
    }
    fn force_ptt_release(&self) -> Result<(), crate::traits::MediaEngineError> {
        self.force_ptt_release_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<MediaEvent> {
        self.inner.subscribe_events()
    }
    fn poll_video_frames(&self, sink: &mut dyn crate::traits::FrameSink) {
        self.inner.poll_video_frames(sink)
    }
}

#[tokio::test]
async fn call_fsm_remote_screens_survive_ws_call_updated_and_early_subscribe() {
    let me_id = Uuid::new_v4();
    let peer1 = Uuid::new_v4();
    let peer2 = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer1);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    // Early subscribe for peer2 before WS CallUpdated adds peer2 to participants.
    fsm.on_media_event(
        MediaEvent::RemoteScreenShareChanged {
            user_id: peer2,
            active: true,
            width: 1920,
            height: 1080,
            fps: 60,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.on_media_event(
        MediaEvent::RemoteScreenAudioChanged {
            user_id: peer2,
            active: true,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;

    // Set screen share volume with out-of-range gain to verify clamping to 2.0.
    let should_persist = fsm
        .dispatch_command(
            CoreCommand::SetScreenShareVolume {
                user_id: peer2,
                gain: 5.0,
            },
            None,
            &media,
            &sounds,
            &mut state,
        )
        .await;
    assert!(should_persist);
    assert_eq!(media.screen_volume(peer2), Some(2.0));
    assert_eq!(state.settings.screen_volumes.get(&peer2), Some(&2.0));

    // WS CallUpdated adds peer2; early remote_screens state must be merged into participant view.
    let now = Utc::now();
    let updated_call = CallSummaryDto {
        id: call_id,
        chat_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_by: me_id,
        started_at: now,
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
                user_id: peer1,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(now),
            },
            CallParticipantDto {
                user_id: peer2,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(now),
            },
        ],
    };
    fsm.on_ws_frame(
        &ServerWsFrame::CallUpdated {
            call: Box::new(updated_call.clone()),
            accepted_session_id: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;

    let p2 = state
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == peer2)
        .unwrap();
    assert!(p2.screen_sharing);
    assert_eq!(p2.screen_width, 1920);
    assert_eq!(p2.screen_height, 1080);
    assert_eq!(p2.screen_fps, 60);
    assert!(p2.screen_audio_active);
    assert_eq!(p2.screen_local_volume, 2.0);

    // A second WS CallUpdated (e.g. peer1 mutes) must not wipe peer2's screen share state.
    let mut second_update = updated_call;
    second_update.participants[1].muted = true;
    fsm.on_ws_frame(
        &ServerWsFrame::CallUpdated {
            call: Box::new(second_update),
            accepted_session_id: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;

    let p2_after = state
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == peer2)
        .unwrap();
    assert!(p2_after.screen_sharing);
    assert_eq!(p2_after.screen_width, 1920);
    assert_eq!(p2_after.screen_height, 1080);
    assert_eq!(p2_after.screen_fps, 60);
    assert!(p2_after.screen_audio_active);
    assert_eq!(p2_after.screen_local_volume, 2.0);

    // Stopping remote screen share clears it.
    fsm.on_media_event(
        MediaEvent::RemoteScreenShareChanged {
            user_id: peer2,
            active: false,
            width: 0,
            height: 0,
            fps: 0,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    let p2_stopped = state
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == peer2)
        .unwrap();
    assert!(!p2_stopped.screen_sharing);
    assert_eq!(p2_stopped.screen_width, 0);
    assert_eq!(p2_stopped.screen_height, 0);
    assert_eq!(p2_stopped.screen_fps, 0);
}

#[tokio::test]
async fn call_fsm_ptt_and_force_release_never_overwrite_vad_mode() {
    let me_id = Uuid::new_v4();
    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();

    let vad = VoiceMode::Vad {
        threshold_db: -38.0,
    };
    fsm.set_voice_mode(vad, &media, &mut state);
    assert_eq!(state.settings.voice_mode, vad);
    assert_eq!(media.inner.snapshot().voice_mode, vad);

    // In VAD mode, set_ptt_active and ForcePttRelease must be strict no-ops.
    fsm.set_ptt_active(true, &media, &mut state);
    assert_eq!(state.settings.voice_mode, vad);
    assert_eq!(media.inner.snapshot().voice_mode, vad);

    fsm.set_ptt_active(false, &media, &mut state);
    assert_eq!(state.settings.voice_mode, vad);
    assert_eq!(media.inner.snapshot().voice_mode, vad);

    fsm.dispatch_command(
        CoreCommand::ForcePttRelease,
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.settings.voice_mode, vad);
    assert_eq!(media.inner.snapshot().voice_mode, vad);
    assert_eq!(media.force_ptt_release_count(), 0);

    // In PTT mode, set_ptt_active activates PTT and ForcePttRelease immediately resets it.
    fsm.set_voice_mode(VoiceMode::PushToTalk { active: false }, &media, &mut state);
    fsm.set_ptt_active(true, &media, &mut state);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: true }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: true }
    );

    fsm.dispatch_command(
        CoreCommand::ForcePttRelease,
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(media.force_ptt_release_count(), 1);
}

#[tokio::test]
async fn call_fsm_global_mute_and_deafen_work_before_and_during_call_with_single_sound() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    // Outside call: mute and repeated mute play exactly one sound.
    fsm.dispatch_command(
        CoreCommand::SetMuted(true),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.dispatch_command(
        CoreCommand::SetMuted(true),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.is_muted());
    assert_eq!(sounds.events(), vec!["mute"]);

    // Outside call: deafen plays exactly one deafen sound (not an extra mute sound).
    sounds.clear();
    fsm.dispatch_command(
        CoreCommand::SetDeafened(true),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.dispatch_command(
        CoreCommand::SetDeafened(true),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.is_deafened());
    assert!(state.is_muted());
    assert_eq!(sounds.events(), vec!["deafen"]);

    // Enter call: persisted mute + deafen are applied with single join sound.
    sounds.clear();
    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    assert!(state.active_call.as_ref().unwrap().muted);
    assert!(state.active_call.as_ref().unwrap().deafened);
    assert_eq!(sounds.events(), vec!["join"]);

    // During call: undeafen plays single undeafen sound, unmute plays single unmute sound.
    sounds.clear();
    fsm.dispatch_command(
        CoreCommand::SetDeafened(false),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!state.is_deafened());
    assert!(state.is_muted());
    assert_eq!(sounds.events(), vec!["undeafen"]);

    sounds.clear();
    fsm.dispatch_command(
        CoreCommand::SetMuted(false),
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!state.is_muted());
    assert_eq!(sounds.events(), vec!["unmute"]);
}

#[tokio::test]
async fn call_fsm_ignores_late_screen_media_events_without_call_or_local_share() {
    let me_id = Uuid::new_v4();
    let peer1 = Uuid::new_v4();
    let peer2 = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    // Active call without local_screen_share: ScreenAudioUnavailable must be ignored.
    let resp = make_start_resp(call_id, chat_id, me_id, peer1);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    assert!(
        state
            .active_call
            .as_ref()
            .unwrap()
            .local_screen_share
            .is_none()
    );

    fsm.on_media_event(
        MediaEvent::ScreenAudioUnavailable {
            reason: "Late audio warning after local stop".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.status_banner, None);

    // End the call via WS CallEnded.
    fsm.on_ws_frame(
        &ServerWsFrame::CallEnded {
            call_id,
            chat_id,
            end_reason: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(state.active_call.is_none());

    // Post-call late screen MediaEvents must not set status_banner or pollute remote_screens.
    fsm.on_media_event(
        MediaEvent::ScreenAudioUnavailable {
            reason: "Post-call audio warning".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.on_media_event(
        MediaEvent::ScreenShareStopped {
            reason: Some("Post-call stop error".to_string()),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.status_banner, None);

    fsm.on_media_event(
        MediaEvent::RemoteScreenShareChanged {
            user_id: peer2,
            active: true,
            width: 1920,
            height: 1080,
            fps: 60,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.on_media_event(
        MediaEvent::RemoteScreenAudioChanged {
            user_id: peer2,
            active: true,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;

    // Next call with peer2 must start clean with no leaked remote screen state.
    let next_call_id = Uuid::new_v4();
    let next_resp = make_start_resp(next_call_id, chat_id, me_id, peer2);
    fsm.enter_call_room(next_resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    let p2 = state
        .active_call
        .as_ref()
        .unwrap()
        .participants
        .iter()
        .find(|p| p.user_id == peer2)
        .expect("peer2 in next call");
    assert!(!p2.screen_sharing);
    assert_eq!(p2.screen_width, 0);
    assert!(!p2.screen_audio_active);
}

#[tokio::test]
async fn leave_call_leaves_media_room_before_http_request() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let order_log = std::sync::Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_log = std::sync::Arc::clone(&order_log);
    let app = axum::Router::new().route(
        "/api/v1/calls/{call_id}/leave",
        axum::routing::post(move || {
            let server_log = std::sync::Arc::clone(&server_log);
            async move {
                server_log.lock().unwrap().push("http.leave_call");
                axum::http::StatusCode::NO_CONTENT
            }
        }),
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let http = HttpClient::new(&format!("http://{addr}")).unwrap();
    http.set_tokens(Some(crate::http_client::SessionTokens {
        access_token: "test-access".to_string(),
        refresh_token: "test-refresh".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 3600,
    }))
    .await;

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::with_order_log(std::sync::Arc::clone(&order_log));
    let sounds = SoundRecorder::default();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    server.abort();

    assert!(state.active_call.is_none());
    assert_eq!(media.inner.snapshot().leave_count, 1);
    assert_eq!(
        *order_log.lock().unwrap(),
        vec!["media.leave_room", "http.leave_call"]
    );
}

#[tokio::test]
async fn leave_call_resets_active_ptt_in_state_and_media() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    fsm.set_voice_mode(VoiceMode::PushToTalk { active: true }, &media, &mut state);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: true }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: true }
    );

    fsm.leave_call(&http, &media, &sounds, &mut state).await;

    assert!(state.active_call.is_none());
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
}

#[tokio::test]
async fn remote_call_ended_resets_active_ptt_in_state_and_media() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    fsm.set_voice_mode(VoiceMode::PushToTalk { active: false }, &media, &mut state);
    fsm.set_ptt_active(true, &media, &mut state);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: true }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: true }
    );

    fsm.on_ws_frame(
        &ServerWsFrame::CallEnded {
            call_id,
            chat_id,
            end_reason: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;

    assert!(state.active_call.is_none());
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );

    // Entering a subsequent call must keep PTT inactive (mic closed).
    let next_resp = make_start_resp(Uuid::new_v4(), chat_id, me_id, peer_id);
    fsm.enter_call_room(next_resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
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
            screen_codec: None,
            screen_hw_encoder: None,
            screen_bitrate_kbps: None,
            available_incoming_bitrate_kbps: None,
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
    let rev_initial = state.revision;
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
    assert_eq!(state.revision, rev_initial);
    assert_eq!(state.settings.vad_threshold, -42.0);
    assert_eq!(state.settings.mic_gain, 1.0);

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
    assert_eq!(state.revision, rev_initial);
    assert_eq!(state.settings.vad_threshold, -42.0);
    assert_eq!(state.settings.mic_gain, 1.0);

    // Valid remote control silently updates user settings and applies to media in VAD mode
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
    assert!(state.revision > rev_initial);
    assert_eq!(state.settings.vad_threshold, -30.0);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::Vad {
            threshold_db: -30.0
        }
    );
    assert!((state.settings.mic_gain - 1.5).abs() < 1e-6);
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::Vad {
            threshold_db: -30.0
        }
    );
    assert!((media.snapshot().input_gain - 1.5).abs() < 1e-6);

    // Out-of-range values are clamped to VAD_THRESHOLD_MIN_DB..=VAD_THRESHOLD_MAX_DB and MIC_GAIN_MIN..=MIC_GAIN_MAX
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-900),
            mic_gain_permille: Some(5000),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.settings.vad_threshold, VAD_THRESHOLD_MIN_DB);
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::Vad {
            threshold_db: VAD_THRESHOLD_MIN_DB
        }
    );
    assert!((state.settings.mic_gain - MIC_GAIN_MAX).abs() < 1e-6);
    assert!((media.snapshot().input_gain - MIC_GAIN_MAX).abs() < 1e-6);

    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: Some(-10),
            mic_gain_permille: Some(0),
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.settings.vad_threshold, VAD_THRESHOLD_MAX_DB);
    assert!((state.settings.mic_gain - MIC_GAIN_MIN).abs() < 1e-6);

    // In PushToTalk mode with muted/deafened, remote control updates settings.vad_threshold and mic_gain
    // without touching PushToTalk, muted, or deafened state on media.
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
    assert_eq!(state.settings.vad_threshold, -20.0);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert!(media.snapshot().muted);
    assert!(media.snapshot().deafened);
    assert!((state.settings.mic_gain - 1.6).abs() < 1e-6);
    assert!((media.snapshot().input_gain - 1.6).abs() < 1e-6);

    // Disconnecting or leaving keeps the silently updated user settings intact.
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
    assert!((state.settings.mic_gain - 1.6).abs() < 1e-6);
    assert_eq!(state.settings.vad_threshold, -20.0);

    fsm.leave_call(&http, &media, &sounds, &mut state).await;
    assert!((state.settings.mic_gain - 1.6).abs() < 1e-6);
    assert_eq!(state.settings.vad_threshold, -20.0);
}

#[tokio::test]
async fn remote_audio_control_preserves_ptt_and_ignores_empty_payload() {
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

    // Empty payload is a no-op and does not bump revision.
    let rev_before = state.revision;
    fsm.on_ws_frame(
        &ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: admin_id,
            target_user_id: me_id,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        },
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(state.revision, rev_before);

    // VAD-only update in PushToTalk updates saved vad_threshold without switching away from PushToTalk.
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
    assert_eq!(state.settings.vad_threshold, -25.0);
    assert_eq!(
        state.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
}

#[tokio::test]
async fn update_screen_share_is_noop_when_local_screen_share_not_active() {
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

    let rev_before = state.revision;
    fsm.update_screen_share(
        crate::traits::ScreenResolution::P1080,
        crate::traits::ScreenFrameRate::Fps60,
        crate::traits::ScreenContentType::Smoothness,
        crate::traits::ScreenAudioMode::None,
        &media,
        &mut state,
    );
    assert_eq!(state.revision, rev_before);
    assert!(state.status_banner.is_none());
    assert!(
        state
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none()
    );
}

#[tokio::test]
async fn enter_call_room_applies_ptt_voice_mode_before_join_room() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    state.settings.voice_mode = VoiceMode::PushToTalk { active: false };
    state.settings.mic_gain = 1.25;
    state.settings.master_output_volume = 0.85;

    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let calls = media.call_log();
    let join_idx = calls
        .iter()
        .position(|&c| c == "join_room")
        .expect("join_room must be called");
    for expected in [
        "set_deafened",
        "set_mic_muted",
        "set_voice_mode",
        "set_input_gain",
        "set_master_output_volume",
        "set_ai_noise_suppression",
    ] {
        let idx = calls
            .iter()
            .position(|&c| c == expected)
            .unwrap_or_else(|| panic!("{expected} must be called"));
        assert!(
            idx < join_idx,
            "{expected} (at {idx}) must be called before join_room (at {join_idx}): {calls:?}"
        );
    }
    assert_eq!(
        media.inner.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: false }
    );
}

#[tokio::test]
async fn update_screen_share_is_noop_while_local_screen_share_starting() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let initial_cfg = crate::traits::ScreenShareConfig {
        source_id: "screen:0".to_string(),
        source_kind: crate::traits::ScreenSourceKind::Monitor,
        resolution: crate::traits::ScreenResolution::P720,
        fps: crate::traits::ScreenFrameRate::Fps30,
        content_type: crate::traits::ScreenContentType::Smoothness,
        audio_mode: crate::traits::ScreenAudioMode::None,
    };
    fsm.start_screen_share(initial_cfg.clone(), &media, &mut state);
    assert!(
        state
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some_and(|local| local.starting)
    );

    let rev_before = state.revision;
    fsm.update_screen_share(
        crate::traits::ScreenResolution::P1080,
        crate::traits::ScreenFrameRate::Fps60,
        crate::traits::ScreenContentType::Clarity,
        crate::traits::ScreenAudioMode::System,
        &media,
        &mut state,
    );
    assert_eq!(state.revision, rev_before);
    assert!(state.status_banner.is_none());
    assert!(
        !media.call_log().contains(&"update_screen_share"),
        "update_screen_share must not be forwarded to media engine while starting"
    );
    let local = state
        .active_call
        .as_ref()
        .and_then(|c| c.local_screen_share.as_ref())
        .expect("local_screen_share should remain present");
    assert!(local.starting);
    assert_eq!(local.config, initial_cfg);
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

#[tokio::test]
async fn ai_noise_suppression_defaults_true_and_propagates_to_join_params() {
    use crate::ui_contract::ClientSettingsView;

    assert!(ClientSettingsView::default().ai_noise_suppression);

    // Legacy config JSON without `ai_noise_suppression` must deserialize as `true`.
    let mut legacy_json =
        serde_json::to_value(ClientSettingsView::default()).expect("serialize default settings");
    legacy_json
        .as_object_mut()
        .expect("settings json object")
        .remove("ai_noise_suppression");
    let decoded: ClientSettingsView =
        serde_json::from_value(legacy_json).expect("legacy settings deserialize");
    assert!(decoded.ai_noise_suppression);

    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut state = make_state_with_me(me_id);
    state.settings.ai_noise_suppression = false;

    let mut fsm = CallFsm::new();
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let snap = media.inner.snapshot();
    assert!(!snap.ai_noise_suppression);
    assert_eq!(
        snap.active_room.as_ref().map(|p| p.ai_noise_suppression),
        Some(false)
    );
}

#[tokio::test]
async fn local_leave_clears_dm_and_solo_group_banner_but_keeps_active_group_banner() {
    use crate::ui_contract::ChatSummaryView;
    use rudis_proto::{ChatKind, ChatMemberRole};

    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();

    let insert_chat = |state: &mut AppState, chat_id: Uuid, kind: ChatKind| {
        state.chats.insert(
            chat_id,
            ChatSummaryView {
                id: chat_id,
                kind,
                title: "Test Chat".to_string(),
                raw_title: None,
                peer_user_id: (kind == ChatKind::Dm).then_some(peer_id),
                peer_online: true,
                member_count: 2,
                my_role: Some(ChatMemberRole::Member),
                last_msg_seq: 0,
                last_read_seq: 0,
                unread_count: 0,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                active_call_id: None,
            },
        );
    };

    // 1. DM call: local leave clears active_calls_by_chat and chat.active_call_id immediately,
    // even when HTTP leave_call fails and no WS CallEnded frame arrives.
    {
        let mut state = make_state_with_me(me_id);
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        insert_chat(&mut state, chat_id, ChatKind::Dm);

        let mut fsm = CallFsm::new();
        let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
        fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
            .await
            .unwrap();
        assert!(state.active_calls_by_chat.contains_key(&chat_id));
        assert_eq!(state.chats[&chat_id].active_call_id, Some(call_id));

        fsm.leave_call(&http, &media, &sounds, &mut state).await;
        assert!(state.active_call.is_none());
        assert!(!state.active_calls_by_chat.contains_key(&chat_id));
        assert_eq!(state.chats[&chat_id].active_call_id, None);
    }

    // 2. Group call where only local user remains live (peer already Left): local leave clears banner.
    {
        let mut state = make_state_with_me(me_id);
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        insert_chat(&mut state, chat_id, ChatKind::Group);

        let mut fsm = CallFsm::new();
        let mut resp = make_start_resp(call_id, chat_id, me_id, peer_id);
        resp.call.kind = CallKind::Group;
        resp.call.participants[1].state = CallParticipantState::Left;
        fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
            .await
            .unwrap();
        assert!(state.active_calls_by_chat.contains_key(&chat_id));
        assert_eq!(state.chats[&chat_id].active_call_id, Some(call_id));

        fsm.leave_call(&http, &media, &sounds, &mut state).await;
        assert!(state.active_call.is_none());
        assert!(!state.active_calls_by_chat.contains_key(&chat_id));
        assert_eq!(state.chats[&chat_id].active_call_id, None);
    }

    // 3. Group call with another live participant: local leave keeps Join banner for rejoining.
    {
        let mut state = make_state_with_me(me_id);
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        insert_chat(&mut state, chat_id, ChatKind::Group);

        let mut fsm = CallFsm::new();
        let mut resp = make_start_resp(call_id, chat_id, me_id, peer_id);
        resp.call.kind = CallKind::Group;
        fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
            .await
            .unwrap();

        fsm.leave_call(&http, &media, &sounds, &mut state).await;
        assert!(state.active_call.is_none());
        let summary = state
            .active_calls_by_chat
            .get(&chat_id)
            .expect("group call banner must remain while other participants are live");
        assert_eq!(summary.id, call_id);
        assert!(summary.participants.iter().all(|p| p.user_id != me_id));
        assert_eq!(state.chats[&chat_id].active_call_id, Some(call_id));
    }

    // 4. clear_active_call_local on DM call also clears banner immediately.
    {
        let mut state = make_state_with_me(me_id);
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        insert_chat(&mut state, chat_id, ChatKind::Dm);

        let mut fsm = CallFsm::new();
        let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
        fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
            .await
            .unwrap();

        fsm.clear_active_call_local(&media, &sounds, &mut state);
        assert!(state.active_call.is_none());
        assert!(!state.active_calls_by_chat.contains_key(&chat_id));
        assert_eq!(state.chats[&chat_id].active_call_id, None);
    }
}

#[tokio::test]
async fn unexpected_screen_share_started_without_local_state_stops_media_fail_closed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingScreenMedia {
        inner: MockMediaEngine,
        stop_calls: AtomicUsize,
    }

    impl RecordingScreenMedia {
        fn new() -> Self {
            Self {
                inner: MockMediaEngine::new(),
                stop_calls: AtomicUsize::new(0),
            }
        }

        fn stop_calls(&self) -> usize {
            self.stop_calls.load(Ordering::SeqCst)
        }
    }

    impl MediaEngine for RecordingScreenMedia {
        fn list_audio_inputs(
            &self,
        ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
            self.inner.list_audio_inputs()
        }
        fn list_audio_outputs(
            &self,
        ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
            self.inner.list_audio_outputs()
        }
        fn list_cameras(
            &self,
        ) -> Result<Vec<crate::traits::MediaDevice>, crate::traits::MediaEngineError> {
            self.inner.list_cameras()
        }
        fn set_audio_input(
            &self,
            device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_audio_input(device_id)
        }
        fn set_audio_output(
            &self,
            device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_audio_output(device_id)
        }
        fn start_mic_test(
            &self,
            device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.start_mic_test(device_id)
        }
        fn start_mic_test_loopback(
            &self,
            input_device_id: Option<crate::traits::DeviceId>,
            output_device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner
                .start_mic_test_loopback(input_device_id, output_device_id)
        }
        fn stop_mic_test(&self) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.stop_mic_test()
        }
        fn start_camera_preview(
            &self,
            device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.start_camera_preview(device_id)
        }
        fn stop_camera_preview(&self) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.stop_camera_preview()
        }
        fn join_room<'a>(
            &'a self,
            params: crate::traits::JoinParams,
        ) -> crate::traits::BoxFuture<'a, Result<(), crate::traits::MediaEngineError>> {
            self.inner.join_room(params)
        }
        fn refresh_token<'a>(
            &'a self,
            token: String,
        ) -> crate::traits::BoxFuture<'a, Result<(), crate::traits::MediaEngineError>> {
            self.inner.refresh_token(token)
        }
        fn leave_room<'a>(
            &'a self,
        ) -> crate::traits::BoxFuture<'a, Result<(), crate::traits::MediaEngineError>> {
            self.inner.leave_room()
        }
        fn set_mic_muted(&self, muted: bool) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_mic_muted(muted)
        }
        fn set_deafened(&self, deafened: bool) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_deafened(deafened)
        }
        fn set_voice_mode(
            &self,
            mode: crate::traits::VoiceMode,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_voice_mode(mode)
        }
        fn set_input_gain(&self, gain: f32) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_input_gain(gain)
        }
        fn set_master_output_volume(
            &self,
            gain: f32,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_master_output_volume(gain)
        }
        fn set_ai_noise_suppression(
            &self,
            enabled: bool,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_ai_noise_suppression(enabled)
        }
        fn set_peer_volume(
            &self,
            user_id: Uuid,
            gain: f32,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_peer_volume(user_id, gain)
        }
        fn set_camera_enabled(
            &self,
            enabled: bool,
            device_id: Option<crate::traits::DeviceId>,
        ) -> Result<(), crate::traits::MediaEngineError> {
            self.inner.set_camera_enabled(enabled, device_id)
        }
        fn stop_screen_share(&self) -> Result<(), crate::traits::MediaEngineError> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<MediaEvent> {
            self.inner.subscribe_events()
        }
        fn poll_video_frames(&self, sink: &mut dyn crate::traits::FrameSink) {
            self.inner.poll_video_frames(sink)
        }
    }

    let http = HttpClient::new("http://127.0.0.1:1").unwrap();
    let media = RecordingScreenMedia::new();
    let sounds = SoundRecorder::default();
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let mut state = make_state_with_me(me_id);

    let mut fsm = CallFsm::new();
    // 1. Even with no active call, unexpected ScreenShareStarted must fail-closed.
    fsm.on_media_event(
        MediaEvent::ScreenShareStarted {
            width: 1920,
            height: 1080,
            fps: 60,
            audio_active: false,
        },
        Some(&http),
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(media.stop_calls(), 1);

    // 2. Inside an active call with local_screen_share == None, unexpected ScreenShareStarted
    //    and ScreenShareUpdated must both fail-closed and invoke media.stop_screen_share().
    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();
    assert!(
        state
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none()
    );

    fsm.on_media_event(
        MediaEvent::ScreenShareStarted {
            width: 1920,
            height: 1080,
            fps: 60,
            audio_active: true,
        },
        Some(&http),
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(media.stop_calls(), 2);
    assert!(
        state
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none()
    );

    fsm.on_media_event(
        MediaEvent::ScreenShareUpdated {
            width: 1280,
            height: 720,
            fps: 30,
            audio_active: false,
        },
        Some(&http),
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert_eq!(media.stop_calls(), 3);
}

#[tokio::test]
async fn c1_enter_call_room_preserves_deferred_camera_and_sets_camera_off_during_probe() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = MockMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    // During Probe with with_video=true, join_room must run audio-only, active_call.camera_on
    // must be false, and deferred_camera_after_probe must remain true until consumed.
    fsm.set_network_join_context(
        rudis_proto::EffectiveNetworkMode::Survival,
        rudis_proto::NetworkTransportClass::Cellular,
        true,
    );
    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, true, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    let active = state.active_call.as_ref().unwrap();
    assert!(
        !active.camera_on,
        "camera_on must be false while camera startup is deferred during Probe"
    );
    assert!(
        fsm.take_deferred_camera_after_probe(),
        "deferred_camera_after_probe must survive enter_call_room so probe resolution can start camera"
    );
    assert!(!fsm.take_deferred_camera_after_probe());

    // Failed join_room during Probe must clear deferred_camera_after_probe.
    media.set_fail_join(Some("join failed".to_string()));
    let resp2 = make_start_resp(Uuid::new_v4(), chat_id, me_id, peer_id);
    let err = fsm
        .enter_call_room(resp2, true, &http, &media, &sounds, &mut state)
        .await;
    assert!(err.is_err());
    assert!(
        !fsm.take_deferred_camera_after_probe(),
        "failed join_room must not leave deferred_camera_after_probe armed"
    );
}

#[tokio::test]
async fn i2_published_remote_screen_and_audio_survive_unsubscribe_in_survival() {
    let me_id = Uuid::new_v4();
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let mut fsm = CallFsm::new();
    let mut state = make_state_with_me(me_id);
    let media = RecordingMediaEngine::new();
    let sounds = SoundRecorder::default();
    let http = HttpClient::new("http://127.0.0.1:1").unwrap();

    let resp = make_start_resp(call_id, chat_id, me_id, peer_id);
    fsm.enter_call_room(resp, false, &http, &media, &sounds, &mut state)
        .await
        .unwrap();

    // Remote peer publishes both ScreenShare and ScreenShareAudio tracks.
    fsm.on_media_event(
        MediaEvent::RemoteTrackPublished {
            user_id: peer_id,
            source: crate::traits::RemoteTrackKind::ScreenShare,
            track_sid: "scr-1".to_string(),
            width: 1920,
            height: 1080,
            fps: 30,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.on_media_event(
        MediaEvent::RemoteTrackPublished {
            user_id: peer_id,
            source: crate::traits::RemoteTrackKind::ScreenShareAudio,
            track_sid: "saud-1".to_string(),
            width: 0,
            height: 0,
            fps: 0,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;

    let peer_view = |s: &AppState| {
        s.active_call
            .as_ref()
            .unwrap()
            .participants
            .iter()
            .find(|p| p.user_id == peer_id)
            .cloned()
            .unwrap()
    };
    assert!(peer_view(&state).screen_sharing);
    assert!(peer_view(&state).screen_audio_active);

    // Survival unsubscribes raw ScreenShare and ScreenShareAudio -> active: false events arrive.
    // Because tracks are still published, UI screen-sharing state must stay active for tile stream.
    fsm.on_media_event(
        MediaEvent::RemoteScreenShareChanged {
            user_id: peer_id,
            active: false,
            width: 0,
            height: 0,
            fps: 0,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    fsm.on_media_event(
        MediaEvent::RemoteScreenAudioChanged {
            user_id: peer_id,
            active: false,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(
        peer_view(&state).screen_sharing,
        "published ScreenShare must stay visible in UI when unsubscribed in Survival"
    );
    assert!(
        peer_view(&state).screen_audio_active,
        "published ScreenShareAudio must stay marked available when unsubscribed in Survival"
    );

    // Explicit RemoteTrackUnpublished clears screen audio and then screen share.
    fsm.on_media_event(
        MediaEvent::RemoteTrackUnpublished {
            user_id: peer_id,
            source: crate::traits::RemoteTrackKind::ScreenShareAudio,
            track_sid: "saud-1".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(peer_view(&state).screen_sharing);
    assert!(!peer_view(&state).screen_audio_active);

    fsm.on_media_event(
        MediaEvent::RemoteTrackUnpublished {
            user_id: peer_id,
            source: crate::traits::RemoteTrackKind::ScreenShare,
            track_sid: "scr-1".to_string(),
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!peer_view(&state).screen_sharing);
    assert!(!peer_view(&state).screen_audio_active);

    // ParticipantDisconnected also clears published screen/audio tracking.
    fsm.on_media_event(
        MediaEvent::RemoteTrackPublished {
            user_id: peer_id,
            source: crate::traits::RemoteTrackKind::ScreenShare,
            track_sid: "scr-2".to_string(),
            width: 1280,
            height: 720,
            fps: 15,
        },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(peer_view(&state).screen_sharing);
    fsm.on_media_event(
        MediaEvent::ParticipantDisconnected { user_id: peer_id },
        None,
        &media,
        &sounds,
        &mut state,
    )
    .await;
    assert!(!peer_view(&state).screen_sharing);
}
