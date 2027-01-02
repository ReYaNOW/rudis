use std::time::{Duration, Instant};

use rudis_core::network_mode::{
    DEGRADATION_HOLD_DURATION, NetworkModeController, ProbeReason, RECOVERY_STABLE_DURATION,
    REPROBE_BACKOFF_SECS,
};
use rudis_core::survival_arbiter::{
    ArbiterAction, RESUME_STABLE_DURATION, SPEAKER_HYSTERESIS, SUSPEND_LOSS_HOLD,
    SurvivalVideoArbiter,
};
use rudis_core::{
    AppStateSnapshot, ClientSettingsView, CoreCommand, InMemoryStorage, JoinParams, MediaEvent,
    MockMediaEngine, ProbeMeasurement, RemoteTrackKind, RemoteVideoQuality, StateStorage,
    SurvivalVideoStatus, TileScreenSubscription,
};
use rudis_proto::lowbw::{LOWBW_DATA_TOPIC, LowBwControlMessage};
use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, NetworkTransportClass};
use uuid::Uuid;

fn make_probe_ok(bytes: usize, elapsed_ms: u64) -> ProbeMeasurement {
    let elapsed = Duration::from_millis(elapsed_ms);
    let throughput_kbps = (bytes as f64 * 8.0) / (elapsed.as_secs_f64() * 1000.0);
    ProbeMeasurement {
        bytes_received: bytes,
        elapsed,
        throughput_kbps,
    }
}

#[test]
fn wifi_starts_in_normal_with_zero_probes_and_arbiter_inactive() {
    let now = Instant::now();
    let mut ctrl = NetworkModeController::new(
        NetworkModePreference::Auto,
        NetworkTransportClass::WifiOrEthernet,
    );
    let tr = ctrl.on_call_starting(now);
    assert_eq!(tr.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!tr.probe_pending);
    assert_eq!(tr.start_probe, None);

    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();
    let peer = Uuid::new_v4();

    let actions =
        arbiter.on_remote_track_published(peer, RemoteTrackKind::Camera, "cam-1".to_string(), now);
    assert!(
        actions.is_empty(),
        "Normal mode must emit 0 arbiter actions"
    );
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);

    let actions = arbiter.on_remote_track_published(
        peer,
        RemoteTrackKind::ScreenShare,
        "scr-1".to_string(),
        now,
    );
    assert!(
        actions.is_empty(),
        "Normal mode must emit 0 arbiter actions"
    );
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);

    let snap = media.snapshot();
    assert!(snap.track_subscription_calls.is_empty());
    assert!(snap.tile_screen_subscriptions.is_empty());
    assert!(snap.room_data_calls.is_empty());
}

#[test]
fn cellular_starts_in_probe_subscribes_audio_only_and_fails_closed_to_survival() {
    let now = Instant::now();
    let mut ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let tr = ctrl.on_call_starting(now);
    assert_eq!(tr.effective_mode, EffectiveNetworkMode::Survival);
    assert!(tr.probe_pending);
    assert_eq!(tr.start_probe, Some(ProbeReason::CellularCallStart));

    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();
    let peer = Uuid::new_v4();

    // Enter Probe phase.
    let actions = arbiter.set_mode(tr.effective_mode, tr.probe_pending, now);
    arbiter.apply_actions(&actions, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);
    assert!(
        media.snapshot().room_data_calls.is_empty(),
        "Probe must not send PeerModeAnnounce yet"
    );

    // Remote publishes mic, camera, and screen share during Probe: ONLY mic gets subscribed.
    let a1 = arbiter.on_remote_track_published(
        peer,
        RemoteTrackKind::Microphone,
        "mic-1".to_string(),
        now,
    );
    arbiter.apply_actions(&a1, &media, None);
    let a2 =
        arbiter.on_remote_track_published(peer, RemoteTrackKind::Camera, "cam-1".to_string(), now);
    arbiter.apply_actions(&a2, &media, None);
    let a3 = arbiter.on_remote_track_published(
        peer,
        RemoteTrackKind::ScreenShareAudio,
        "saud-1".to_string(),
        now,
    );
    arbiter.apply_actions(&a3, &media, None);

    let snap = media.snapshot();
    assert_eq!(snap.track_subscription_calls.len(), 1);
    assert_eq!(snap.track_subscription_calls[0].track_sid, "mic-1");
    assert!(snap.track_subscription_calls[0].subscribed);
    assert!(snap.tile_screen_subscriptions.is_empty());

    // Probe fails (timeout / error) -> fail-closed to Survival.
    let t_fail = now + Duration::from_millis(1250);
    let tr_fail = ctrl.on_probe_result(ProbeReason::CellularCallStart, Err(()), t_fail);
    assert_eq!(tr_fail.effective_mode, EffectiveNetworkMode::Survival);
    assert!(!tr_fail.probe_pending);
    assert!(tr_fail.profile_changed);

    let actions = arbiter.set_mode(tr_fail.effective_mode, tr_fail.probe_pending, t_fail);
    arbiter.apply_actions(&actions, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(peer));

    let snap = media.snapshot();
    assert!(
        snap.room_data_calls.iter().any(|c| {
            c.topic == LOWBW_DATA_TOPIC
                && serde_json::from_slice::<LowBwControlMessage>(&c.payload).ok()
                    == Some(LowBwControlMessage::PeerModeAnnounce {
                        mode: EffectiveNetworkMode::Survival,
                        max_video_kbps: 64,
                    })
        }),
        "Survival transition must announce PeerModeAnnounce"
    );
    assert!(
        snap.track_subscription_calls.iter().any(|c| {
            c.track_sid == "cam-1"
                && c.subscribed
                && c.quality == Some(RemoteVideoQuality::Low)
                && c.disable_fec
        }),
        "Survival must subscribe single webcam at Low quality with FEC disabled"
    );
}

#[test]
fn cellular_fast_probe_within_1200ms_transitions_to_normal_and_starts_deferred_camera() {
    let now = Instant::now();
    let mut ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let tr = ctrl.on_call_starting(now);
    assert!(tr.probe_pending);

    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();
    let peer = Uuid::new_v4();

    let _ = arbiter.set_mode(tr.effective_mode, tr.probe_pending, now);
    let a1 = arbiter.on_remote_track_published(
        peer,
        RemoteTrackKind::Microphone,
        "mic-1".to_string(),
        now,
    );
    arbiter.apply_actions(&a1, &media, None);
    let a2 =
        arbiter.on_remote_track_published(peer, RemoteTrackKind::Camera, "cam-1".to_string(), now);
    arbiter.apply_actions(&a2, &media, None);
    let a3 = arbiter.on_remote_track_published(
        peer,
        RemoteTrackKind::ScreenShareAudio,
        "saud-1".to_string(),
        now,
    );
    arbiter.apply_actions(&a3, &media, None);

    // Fast probe: 36 KiB in 400 ms (~737 kbps >= 240 kbps) with good RTC.
    let t_ok = now + Duration::from_millis(400);
    let tr_ok = ctrl.on_probe_result(
        ProbeReason::CellularCallStart,
        Ok(make_probe_ok(36_864, 400)),
        t_ok,
    );
    assert_eq!(tr_ok.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!tr_ok.probe_pending);
    assert!(tr_ok.profile_changed);

    // Transition arbiter Probe -> Normal: subscribes camera at High and screen audio.
    let actions = arbiter.set_mode(tr_ok.effective_mode, tr_ok.probe_pending, t_ok);
    arbiter.apply_actions(&actions, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);

    let snap = media.snapshot();
    assert!(snap.track_subscription_calls.iter().any(|c| {
        c.track_sid == "cam-1"
            && c.subscribed
            && c.quality == Some(RemoteVideoQuality::High)
            && !c.disable_fec
    }));
    assert!(
        snap.track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "saud-1" && c.subscribed)
    );

    // Fresh probe (< 30s) skips Probe on immediate rejoin.
    let tr_rejoin = ctrl.on_call_starting(t_ok + Duration::from_secs(5));
    assert_eq!(tr_rejoin.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!tr_rejoin.probe_pending);
    assert_eq!(tr_rejoin.start_probe, None);
}

#[test]
fn dynamic_degradation_4_to_5s_switches_normal_to_survival_and_reprobe_returns_after_12s() {
    let t0 = Instant::now();
    let mut ctrl = NetworkModeController::new(
        NetworkModePreference::Auto,
        NetworkTransportClass::WifiOrEthernet,
    );
    let _ = ctrl.on_call_starting(t0);

    // Sustained low bitrate (< 200 kbps with active video) for < 4s stays Normal.
    let tr1 = ctrl.on_rtc_quality(80, 0.5, Some(150), true, false, t0);
    assert_eq!(tr1.effective_mode, EffectiveNetworkMode::Normal);
    let tr2 = ctrl.on_rtc_quality(
        80,
        0.5,
        Some(150),
        true,
        false,
        t0 + DEGRADATION_HOLD_DURATION - Duration::from_millis(500),
    );
    assert_eq!(tr2.effective_mode, EffectiveNetworkMode::Normal);

    // At >= 4s sustained degradation -> Survival.
    let t_deg = t0 + DEGRADATION_HOLD_DURATION + Duration::from_millis(100);
    let tr3 = ctrl.on_rtc_quality(80, 0.5, Some(150), true, false, t_deg);
    assert_eq!(tr3.effective_mode, EffectiveNetworkMode::Survival);
    assert!(tr3.profile_changed);

    // Stable for 12s, but speech is active -> must NOT launch re-probe yet.
    let t_stable_start = t_deg + Duration::from_secs(1);
    let _ = ctrl.on_rtc_quality(50, 0.2, Some(800), true, true, t_stable_start);
    let t_after_12s = t_stable_start + RECOVERY_STABLE_DURATION;
    let tr_speech = ctrl.on_rtc_quality(50, 0.2, Some(800), true, true, t_after_12s);
    assert_eq!(tr_speech.start_probe, None);

    // Speech pauses -> triggers RecoveryReprobe.
    let tr_reprobe = ctrl.on_rtc_quality(
        50,
        0.2,
        Some(800),
        true,
        false,
        t_after_12s + Duration::from_millis(100),
    );
    assert_eq!(tr_reprobe.start_probe, Some(ProbeReason::RecoveryReprobe));

    // First re-probe fails -> stays Survival with 45s backoff.
    let t_fail1 = t_after_12s + Duration::from_millis(1100);
    let tr_fail1 = ctrl.on_probe_result(
        ProbeReason::RecoveryReprobe,
        Ok(make_probe_ok(36_864, 1100)),
        t_fail1,
    );
    assert_eq!(tr_fail1.effective_mode, EffectiveNetworkMode::Survival);
    assert!(!tr_fail1.profile_changed);

    // Before 45s backoff elapses, no new re-probe.
    let tr_early = ctrl.on_rtc_quality(
        40,
        0.1,
        Some(900),
        true,
        false,
        t_fail1 + Duration::from_secs(REPROBE_BACKOFF_SECS[0] - 1),
    );
    assert_eq!(tr_early.start_probe, None);

    // After 45s backoff elapses -> second re-probe launches and succeeds (<= 960 ms, >= 300 kbps).
    let t_retry = t_fail1 + Duration::from_secs(REPROBE_BACKOFF_SECS[0]);
    let tr_retry = ctrl.on_rtc_quality(40, 0.1, Some(900), true, false, t_retry);
    assert_eq!(tr_retry.start_probe, Some(ProbeReason::RecoveryReprobe));

    let tr_recovered = ctrl.on_probe_result(
        ProbeReason::RecoveryReprobe,
        Ok(make_probe_ok(36_864, 500)),
        t_retry + Duration::from_millis(500),
    );
    assert_eq!(tr_recovered.effective_mode, EffectiveNetworkMode::Normal);
    assert!(tr_recovered.profile_changed);
}

#[test]
fn arbiter_enforces_single_video_stream_screen_pauses_webcams_and_unsubscribes_screen_audio() {
    let now = Instant::now();
    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();

    let alice = Uuid::new_v4();
    let bob = Uuid::new_v4();

    // Enter Survival mode.
    let a = arbiter.set_mode(EffectiveNetworkMode::Survival, false, now);
    arbiter.apply_actions(&a, &media, None);

    // Alice and Bob publish cameras -> only Alice subscribed at Low.
    let a =
        arbiter.on_remote_track_published(alice, RemoteTrackKind::Camera, "cam-a".to_string(), now);
    arbiter.apply_actions(&a, &media, None);
    let a = arbiter.on_remote_track_published(
        bob,
        RemoteTrackKind::Camera,
        "cam-b".to_string(),
        now + Duration::from_millis(10),
    );
    arbiter.apply_actions(&a, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(alice));

    // Bob starts ScreenShare + ScreenShareAudio -> all webcams unsubscribed, screen track unsubscribed,
    // screen audio unsubscribed by default, tile subscription active.
    media.clear_recorded_calls();
    let a = arbiter.on_remote_track_published(
        bob,
        RemoteTrackKind::ScreenShare,
        "scr-b".to_string(),
        now + Duration::from_millis(20),
    );
    arbiter.apply_actions(&a, &media, None);
    let a = arbiter.on_remote_track_published(
        bob,
        RemoteTrackKind::ScreenShareAudio,
        "saud-b".to_string(),
        now + Duration::from_millis(25),
    );
    arbiter.apply_actions(&a, &media, None);

    assert_eq!(arbiter.status(), SurvivalVideoStatus::TileScreen);
    let snap = media.snapshot();
    assert!(
        snap.track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "cam-a" && !c.subscribed),
        "Active webcam must be unsubscribed when screen share starts"
    );
    assert!(
        snap.track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "saud-b" && !c.subscribed),
        "ScreenShareAudio must be unsubscribed by default in Survival"
    );
    assert!(matches!(
        snap.tile_screen_subscriptions.last(),
        Some(Some(TileScreenSubscription { sharer_id, .. })) if *sharer_id == bob
    ));
    assert!(snap.room_data_calls.iter().any(|c| {
        c.topic == LOWBW_DATA_TOPIC
            && c.destination_identities == vec![bob]
            && matches!(
                serde_json::from_slice::<LowBwControlMessage>(&c.payload).ok(),
                Some(LowBwControlMessage::WantScreenTiles { target_user_id, .. })
                    if target_user_id == bob
            )
    }));

    // Manual ScreenShareAudio override enables ScreenShareAudio subscription.
    media.clear_recorded_calls();
    let a = arbiter.set_screen_audio_override(true, now + Duration::from_millis(30));
    arbiter.apply_actions(&a, &media, None);
    assert!(
        media
            .snapshot()
            .track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "saud-b" && c.subscribed)
    );
}

#[test]
fn arbiter_picks_pinned_then_active_speaker_3s_hysteresis_then_first_camera_low_quality() {
    let t0 = Instant::now();
    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();

    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();
    let u3 = Uuid::new_v4();

    let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, t0);
    for (i, (u, sid)) in [(u1, "c1"), (u2, "c2"), (u3, "c3")].into_iter().enumerate() {
        let a = arbiter.on_remote_track_published(
            u,
            RemoteTrackKind::Camera,
            sid.to_string(),
            t0 + Duration::from_millis(i as u64 * 10),
        );
        arbiter.apply_actions(&a, &media, None);
    }
    // First camera wins by default.
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u1));

    // Active speaker u2 speaks within 3s hysteresis -> stays on u1.
    let a = arbiter.on_speaking_changed(u2, true, t0 + Duration::from_secs(1));
    arbiter.apply_actions(&a, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u1));

    // After 3s hysteresis -> switches to active speaker u2 at Low quality + disable_fec.
    media.clear_recorded_calls();
    let t_after_hyst = t0 + SPEAKER_HYSTERESIS + Duration::from_millis(50);
    let a = arbiter.on_speaking_changed(u2, true, t_after_hyst);
    arbiter.apply_actions(&a, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u2));
    assert!(media.snapshot().track_subscription_calls.iter().any(|c| {
        c.track_sid == "c2"
            && c.subscribed
            && c.quality == Some(RemoteVideoQuality::Low)
            && c.disable_fec
    }));

    // Pinning u3 overrides active speaker immediately.
    let a = arbiter.set_pinned_user(Some(u3), t_after_hyst + Duration::from_millis(10));
    arbiter.apply_actions(&a, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u3));
}

#[test]
fn arbiter_suspends_video_and_local_camera_below_45kbps_and_resumes_after_8s() {
    let t0 = Instant::now();
    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();
    let peer = Uuid::new_v4();

    let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, t0);
    arbiter.set_local_camera_wanted(true);
    let a =
        arbiter.on_remote_track_published(peer, RemoteTrackKind::Camera, "cam-p".to_string(), t0);
    arbiter.apply_actions(&a, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(peer));

    // Bitrate drops below 45 kbps -> SuspendedForVoice + PauseLocalCamera + unsub remote camera.
    let t_drop = t0 + Duration::from_secs(1);
    let actions = arbiter.on_rtc_quality(Some(35), 2.0, t_drop);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SuspendedForVoice);
    assert!(actions.contains(&ArbiterAction::PauseLocalCamera));
    assert!(actions.iter().any(|act| matches!(
        act,
        ArbiterAction::SetRemoteTrackSubscription { track_sid, subscribed: false, .. }
            if track_sid == "cam-p"
    )));

    // Channel recovers, but < 8s -> remains SuspendedForVoice.
    let t_rec_start = t_drop + Duration::from_secs(1);
    let a = arbiter.on_rtc_quality(Some(100), 1.0, t_rec_start);
    assert!(a.is_empty());
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SuspendedForVoice);

    let a = arbiter.on_rtc_quality(
        Some(100),
        1.0,
        t_rec_start + RESUME_STABLE_DURATION - Duration::from_millis(500),
    );
    assert!(a.is_empty());
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SuspendedForVoice);

    // At >= 8s stable -> resumes remote video + ResumeLocalCamera.
    let actions = arbiter.on_rtc_quality(
        Some(100),
        1.0,
        t_rec_start + RESUME_STABLE_DURATION + Duration::from_millis(50),
    );
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(peer));
    assert!(actions.contains(&ArbiterAction::ResumeLocalCamera));

    // Also test loss >= 10% for 3s triggers SuspendedForVoice.
    let t_loss0 = t_rec_start + Duration::from_secs(12);
    let _ = arbiter.on_rtc_quality(Some(100), 12.0, t_loss0);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(peer));
    let _ = arbiter.on_rtc_quality(Some(100), 12.0, t_loss0 + SUSPEND_LOSS_HOLD);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SuspendedForVoice);
}

#[test]
fn arbiter_return_to_normal_stops_tiles_and_restores_high_and_screen_audio() {
    let t0 = Instant::now();
    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();
    let sharer = Uuid::new_v4();
    let cam_peer = Uuid::new_v4();

    let a = arbiter.set_mode(EffectiveNetworkMode::Survival, false, t0);
    arbiter.apply_actions(&a, &media, None);
    for (u, k, sid) in [
        (cam_peer, RemoteTrackKind::Camera, "cam-1"),
        (sharer, RemoteTrackKind::ScreenShare, "scr-1"),
        (sharer, RemoteTrackKind::ScreenShareAudio, "saud-1"),
    ] {
        let a = arbiter.on_remote_track_published(u, k, sid.to_string(), t0);
        arbiter.apply_actions(&a, &media, None);
    }
    assert_eq!(arbiter.status(), SurvivalVideoStatus::TileScreen);

    media.clear_recorded_calls();
    let actions = arbiter.set_mode(
        EffectiveNetworkMode::Normal,
        false,
        t0 + Duration::from_secs(5),
    );
    arbiter.apply_actions(&actions, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);

    let snap = media.snapshot();
    assert_eq!(snap.tile_screen_subscriptions, vec![None]);
    assert!(snap.room_data_calls.iter().any(|c| {
        c.topic == LOWBW_DATA_TOPIC
            && c.destination_identities == vec![sharer]
            && serde_json::from_slice::<LowBwControlMessage>(&c.payload).ok()
                == Some(LowBwControlMessage::StopScreenTiles {
                    target_user_id: sharer,
                })
    }));
    assert!(snap.room_data_calls.iter().any(|c| {
        c.topic == LOWBW_DATA_TOPIC
            && matches!(
                serde_json::from_slice::<LowBwControlMessage>(&c.payload).ok(),
                Some(LowBwControlMessage::PeerModeAnnounce {
                    mode: EffectiveNetworkMode::Normal,
                    ..
                })
            )
    }));
    for sid in ["cam-1", "scr-1"] {
        assert!(snap.track_subscription_calls.iter().any(|c| {
            c.track_sid == sid
                && c.subscribed
                && c.quality == Some(RemoteVideoQuality::High)
                && !c.disable_fec
        }));
    }
    assert!(
        snap.track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "saud-1" && c.subscribed)
    );
}

#[test]
fn negative_inputs_and_ping_timeout_and_settings_persistence() {
    let now = Instant::now();
    let mut arbiter = SurvivalVideoArbiter::new();
    let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, now);

    // 1. Invalid JSON and unknown topic in RoomDataReceived are ignored safely.
    arbiter.on_room_data_received(Uuid::new_v4(), LOWBW_DATA_TOPIC, b"{not json");
    arbiter.on_room_data_received(Uuid::new_v4(), "unknown.topic", b"{}");
    arbiter.on_room_data_received(
        Uuid::nil(),
        LOWBW_DATA_TOPIC,
        b"{\"type\":\"peer_mode_announce\",\"mode\":\"survival\",\"max_video_kbps\":64}",
    );
    assert!(arbiter.peer_modes().is_empty());

    // 2. Empty track_sid is rejected.
    let actions = arbiter.on_remote_track_published(
        Uuid::new_v4(),
        RemoteTrackKind::Camera,
        "".to_string(),
        now,
    );
    assert!(actions.is_empty());
    assert_eq!(arbiter.status(), SurvivalVideoStatus::Inactive);

    // 3. Duplicate ParticipantDisconnected is idempotent.
    let ghost = Uuid::new_v4();
    let a1 = arbiter.on_participant_disconnected(ghost, now);
    let a2 = arbiter.on_participant_disconnected(ghost, now);
    assert!(a1.is_empty());
    assert!(a2.is_empty());

    // 4. NetworkChanged: Offline -> Cellular (starts Probe in call) and Cellular -> WifiOrEthernet (instant Normal).
    let mut ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Offline);
    let tr_cell = ctrl.on_network_changed(NetworkTransportClass::Cellular, true, now);
    assert!(tr_cell.probe_pending);
    assert_eq!(tr_cell.start_probe, Some(ProbeReason::CellularCallStart));

    let tr_wifi = ctrl.on_network_changed(NetworkTransportClass::WifiOrEthernet, true, now);
    assert_eq!(tr_wifi.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!tr_wifi.probe_pending);
    assert!(tr_wifi.cancel_probe);

    // 5. >= 2 consecutive WS PingTimeouts switch Normal -> Survival.
    let tr_p1 = ctrl.on_ws_ping_timeout(now);
    assert_eq!(tr_p1.effective_mode, EffectiveNetworkMode::Normal);
    let tr_p2 = ctrl.on_ws_ping_timeout(now + Duration::from_secs(1));
    assert_eq!(tr_p2.effective_mode, EffectiveNetworkMode::Survival);
    assert!(tr_p2.profile_changed);

    // 6. Settings persistence round-trip via StateStorage + AppStateSnapshot defaults.
    let storage = InMemoryStorage::new();
    let mut settings = ClientSettingsView::default();
    assert_eq!(settings.network_mode_pref, NetworkModePreference::Auto);
    assert!(!settings.hw_h264_disabled);
    settings.network_mode_pref = NetworkModePreference::LowBandwidth;
    settings.hw_h264_disabled = true;
    let bytes = serde_json::to_vec(&settings).unwrap();
    storage.write_file("settings.json", &bytes).unwrap();
    let loaded: ClientSettingsView =
        serde_json::from_slice(&storage.read_file("settings.json").unwrap().unwrap()).unwrap();
    assert_eq!(
        loaded.network_mode_pref,
        NetworkModePreference::LowBandwidth
    );
    assert!(loaded.hw_h264_disabled);

    let snap = AppStateSnapshot::default();
    assert_eq!(snap.network_mode_pref, NetworkModePreference::Auto);
    assert_eq!(snap.effective_network_mode, EffectiveNetworkMode::Normal);
    assert_eq!(snap.survival_video_status, SurvivalVideoStatus::Inactive);
    assert!(!snap.screen_audio_override);
    assert!(!snap.hw_h264_disabled);

    // 7. Compile-time check for new CoreCommand variants and JoinParams fields.
    let _ = CoreCommand::SetNetworkModePreference(NetworkModePreference::LowBandwidth);
    let _ = CoreCommand::SetScreenShareAudioOverride(true);
    let _ = CoreCommand::SetHwH264Disabled(true);
    let _ = CoreCommand::NetworkChanged {
        force_reconnect: true,
        transport: NetworkTransportClass::Cellular,
    };
    let jp = JoinParams {
        url: "wss://lk.test".to_string(),
        token: "tok".to_string(),
        local_user_id: Uuid::new_v4(),
        with_video: false,
        audio_in: None,
        audio_out: None,
        camera: None,
        ai_noise_suppression: true,
        effective_mode: EffectiveNetworkMode::Survival,
        probe_pending: true,
    };
    assert_eq!(jp.effective_mode, EffectiveNetworkMode::Survival);
    assert!(jp.probe_pending);

    let _ = MediaEvent::ConnectionQualityChanged {
        rtt_ms: 50,
        jitter_ms: 5,
        loss_pct: 0.0,
        transport: "udp".to_string(),
        screen_codec: None,
        screen_hw_encoder: None,
        screen_bitrate_kbps: None,
        available_incoming_bitrate_kbps: Some(500),
    };
}
