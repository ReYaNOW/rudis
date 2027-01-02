use std::time::{Duration, Instant};

use rudis_core::network_mode::{
    DEGRADATION_HOLD_DURATION, NetworkModeController, PROBE_EXPECTED_BYTES, ProbeReason,
    RECOVERY_STABLE_DURATION, REPROBE_BACKOFF_SECS,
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

#[test]
fn c2_repeated_cellular_network_changed_during_probe_does_not_cancel_in_flight_probe() {
    let t0 = Instant::now();
    let mut ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let tr_start = ctrl.on_call_starting(t0);
    assert!(tr_start.probe_pending);
    assert_eq!(tr_start.start_probe, Some(ProbeReason::CellularCallStart));

    // Repeated Cellular NetworkChanged while Probe is already in flight must NOT cancel
    // the active probe without starting a new one (otherwise the call hangs in Probe forever).
    let tr_dup = ctrl.on_network_changed(
        NetworkTransportClass::Cellular,
        true,
        t0 + Duration::from_millis(200),
    );
    assert!(tr_dup.probe_pending);
    assert!(
        !tr_dup.cancel_probe || tr_dup.start_probe.is_some(),
        "repeated Cellular NetworkChanged during Probe must keep or restart the probe, never orphan it"
    );

    // The in-flight probe still resolves cleanly within 1.2s.
    let tr_done = ctrl.on_probe_result(
        ProbeReason::CellularCallStart,
        Ok(make_probe_ok(36_864, 400)),
        t0 + Duration::from_millis(400),
    );
    assert_eq!(tr_done.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!tr_done.probe_pending);
}

#[test]
fn i3_short_probe_response_below_36kib_fails_closed_for_call_start_and_reprobe() {
    let t0 = Instant::now();
    let mut ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let tr_start = ctrl.on_call_starting(t0);
    assert!(tr_start.probe_pending);

    // Truncated 200 OK (512 bytes in 5 ms => 819.2 kbps >= 240 kbps) must fail closed to Survival.
    assert_eq!(PROBE_EXPECTED_BYTES, 36_864);
    let t_short = t0 + Duration::from_millis(5);
    let tr_short = ctrl.on_probe_result(
        ProbeReason::CellularCallStart,
        Ok(make_probe_ok(512, 5)),
        t_short,
    );
    assert_eq!(
        tr_short.effective_mode,
        EffectiveNetworkMode::Survival,
        "truncated CellularCallStart probe (< 36_864 bytes) must fail closed to Survival"
    );
    assert!(!tr_short.probe_pending);

    // After 12s stable RTC without speech, RecoveryReprobe launches.
    let t_stable0 = t_short + Duration::from_secs(1);
    let _ = ctrl.on_rtc_quality(40, 0.1, Some(800), true, false, t_stable0);
    let t_reprobe = t_stable0 + RECOVERY_STABLE_DURATION;
    let tr_launch = ctrl.on_rtc_quality(40, 0.1, Some(800), true, false, t_reprobe);
    assert_eq!(tr_launch.start_probe, Some(ProbeReason::RecoveryReprobe));

    // Truncated 200 OK (512 bytes in 5 ms => 819.2 kbps >= 300 kbps) must also fail closed on reprobe.
    let t_reprobe_short = t_reprobe + Duration::from_millis(5);
    let tr_reprobe_res = ctrl.on_probe_result(
        ProbeReason::RecoveryReprobe,
        Ok(make_probe_ok(512, 5)),
        t_reprobe_short,
    );
    assert_eq!(
        tr_reprobe_res.effective_mode,
        EffectiveNetworkMode::Survival,
        "truncated RecoveryReprobe (< 36_864 bytes) must stay in Survival"
    );
    assert!(!tr_reprobe_res.profile_changed);

    // Backoff must be armed after the failed truncated reprobe.
    let tr_backoff = ctrl.on_rtc_quality(
        40,
        0.1,
        Some(800),
        true,
        false,
        t_reprobe_short + Duration::from_secs(REPROBE_BACKOFF_SECS[0] - 1),
    );
    assert_eq!(tr_backoff.start_probe, None);
}

#[test]
fn i4_continuous_active_speaker_receives_camera_via_rtc_quality_after_3s_hysteresis() {
    let t0 = Instant::now();
    let media = MockMediaEngine::new();
    let mut arbiter = SurvivalVideoArbiter::new();

    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();

    let _ = arbiter.set_mode(EffectiveNetworkMode::Survival, false, t0);
    let a1 = arbiter.on_remote_track_published(u1, RemoteTrackKind::Camera, "c1".to_string(), t0);
    arbiter.apply_actions(&a1, &media, None);
    let a2 = arbiter.on_remote_track_published(
        u2,
        RemoteTrackKind::Camera,
        "c2".to_string(),
        t0 + Duration::from_millis(10),
    );
    arbiter.apply_actions(&a2, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u1));

    // u2 starts speaking continuously within the 3s hysteresis window -> stays on u1.
    let a_spk = arbiter.on_speaking_changed(u2, true, t0 + Duration::from_secs(1));
    arbiter.apply_actions(&a_spk, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u1));

    // Periodic RTC quality tick before 3s elapses -> still on u1.
    let a_early = arbiter.on_rtc_quality(Some(120), 0.5, t0 + Duration::from_secs(2));
    arbiter.apply_actions(&a_early, &media, None);
    assert_eq!(arbiter.status(), SurvivalVideoStatus::SingleWebcam(u1));

    // Periodic RTC quality tick after 3s hysteresis without any new SpeakingChanged event ->
    // must switch active webcam to continuous speaker u2.
    media.clear_recorded_calls();
    let a_after = arbiter.on_rtc_quality(
        Some(120),
        0.5,
        t0 + SPEAKER_HYSTERESIS + Duration::from_millis(100),
    );
    arbiter.apply_actions(&a_after, &media, None);
    assert_eq!(
        arbiter.status(),
        SurvivalVideoStatus::SingleWebcam(u2),
        "continuous speaker must receive camera once 3s hysteresis expires on periodic RTC quality tick"
    );
    let snap = media.snapshot();
    assert!(snap.track_subscription_calls.iter().any(|c| {
        c.track_sid == "c2"
            && c.subscribed
            && c.quality == Some(RemoteVideoQuality::Low)
            && c.disable_fec
    }));
    assert!(
        snap.track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "c1" && !c.subscribed)
    );
}

#[tokio::test]
async fn i1_call_end_cleanup_on_failed_start_accept_join_and_logout() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_core::{
        AuthPhase, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
        NoopNotificationSink,
    };
    use rudis_proto::{AuthResponse, AuthTokensDto, UserDto, UserKind};
    use std::sync::Arc;

    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let user_for_login = user.clone();
    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_for_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/network/probe",
            get(|| async {
                // Hold probe open so it is still in-flight when StartCall/AcceptCall/JoinCall fails.
                tokio::time::sleep(Duration::from_secs(2)).await;
                (StatusCode::OK, vec![0u8; PROBE_EXPECTED_BYTES])
            }),
        )
        .fallback(|| async { StatusCode::INTERNAL_SERVER_ERROR });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    async fn wait_for(
        runtime: &CoreRuntime,
        timeout: Duration,
        mut pred: impl FnMut(&AppStateSnapshot) -> bool,
    ) -> AppStateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut rx = runtime.subscribe_snapshots();
        loop {
            let snap = runtime.snapshot();
            if pred(&snap) {
                return snap;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for snapshot condition; last={snap:?}");
            };
            let _ = tokio::time::timeout(rem, rx.changed()).await;
        }
    }

    // Login so http client is present and on_call_starting_network_mode spawns a real probe.
    runtime.send_command(CoreCommand::Login {
        server_url: server_url.clone(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    // Switch transport to Cellular so StartCall/AcceptCall/JoinCall enter Probe (Survival).
    runtime.send_command(CoreCommand::NetworkChanged {
        transport: NetworkTransportClass::Cellular,
        force_reconnect: false,
    });
    wait_for(&runtime, Duration::from_secs(2), |s| {
        s.effective_network_mode == EffectiveNetworkMode::Normal
    })
    .await;

    // 1. Failed StartCall / AcceptCall / JoinCall (HTTP 500 while probe is in-flight) must
    //    call on_call_ended_network_mode, cancel the probe, and exit Probe back to Normal.
    for cmd in [
        CoreCommand::StartCall {
            chat_id: Uuid::new_v4(),
            with_video: true,
        },
        CoreCommand::AcceptCall {
            call_id: Uuid::new_v4(),
            with_video: true,
        },
        CoreCommand::JoinCall {
            call_id: Uuid::new_v4(),
            with_video: false,
        },
    ] {
        let rev_before = runtime.snapshot().revision;
        runtime.send_command(cmd);
        let snap = wait_for(&runtime, Duration::from_secs(3), |s| {
            s.revision > rev_before && s.status_banner.is_some()
        })
        .await;
        assert_eq!(
            snap.effective_network_mode,
            EffectiveNetworkMode::Normal,
            "failed call start command must cancel in-flight Probe and return to Normal"
        );
    }

    // 2. Logout must call on_call_ended_network_mode and reset screen_audio_override.
    runtime.send_command(CoreCommand::SetNetworkModePreference(
        NetworkModePreference::LowBandwidth,
    ));
    runtime.send_command(CoreCommand::SetScreenShareAudioOverride(true));
    let before_logout = wait_for(&runtime, Duration::from_secs(2), |s| {
        s.screen_audio_override && s.effective_network_mode == EffectiveNetworkMode::Survival
    })
    .await;

    runtime.send_command(CoreCommand::Logout);
    let after_logout = wait_for(&runtime, Duration::from_secs(3), |s| {
        s.revision > before_logout.revision && s.auth_phase == AuthPhase::LoggedOut
    })
    .await;
    assert!(
        !after_logout.screen_audio_override,
        "handle_logout must call on_call_ended_network_mode and reset screen_audio_override"
    );

    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn k_i3_reconcile_outbox_after_resync_drains_next_queued_message() {
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_core::{
        AuthPhase, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
        NoopNotificationSink,
    };
    use rudis_proto::{
        AuthResponse, AuthTokensDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, MessageDto,
        MessagesPageResponse, SendMessageRequest, UserDto, UserKind,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    let now = Utc::now();
    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: now,
        disabled_at: None,
    };
    let chat_id = Uuid::new_v4();
    let chat = ChatDto {
        id: chat_id,
        kind: ChatKind::Group,
        title: Some("Resync Outbox".to_string()),
        members: vec![ChatMemberDto {
            user_id: user.id,
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            avatar_hash: None,
            online: true,
            last_seen_at: None,
            joined_at: now,
        }],
        last_msg_seq: 0,
        last_event_seq: 0,
        last_read_seq: 0,
        unread_count: 0,
        muted_until: None,
        last_message: None,
        active_call: None,
        created_at: now,
    };

    let m1_arrived = Arc::new(Notify::new());
    let m1_release = Arc::new(Notify::new());
    let m1_client_id: Arc<Mutex<Option<Uuid>>> = Arc::new(Mutex::new(None));
    let m2_sent = Arc::new(Notify::new());
    let sent_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let user_login = user.clone();
    let chat_list = chat.clone();
    let sender_id_for_get = user.id;
    let m1_client_id_for_get = Arc::clone(&m1_client_id);
    let sender_id_for_post = user.id;
    let m1_arrived_post = Arc::clone(&m1_arrived);
    let m1_release_post = Arc::clone(&m1_release);
    let m1_client_id_for_post = Arc::clone(&m1_client_id);
    let m2_sent_post = Arc::clone(&m2_sent);
    let sent_bodies_post = Arc::clone(&sent_bodies);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(move || {
                let c = chat_list.clone();
                async move { Json(vec![c]) }
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(move |Path(cid): Path<Uuid>| {
                let m1_cid = Arc::clone(&m1_client_id_for_get);
                async move {
                    let messages = m1_cid
                        .lock()
                        .unwrap()
                        .map(|client_msg_id| MessageDto {
                            id: Uuid::new_v4(),
                            chat_id: cid,
                            seq: 1,
                            sender_id: sender_id_for_get,
                            client_msg_id,
                            body: "msg-1".to_string(),
                            reply_to_id: None,
                            attachments: Vec::new(),
                            reactions: Vec::new(),
                            created_at: Utc::now(),
                            edited_at: None,
                            deleted_at: None,
                        })
                        .into_iter()
                        .collect();
                    Json(MessagesPageResponse {
                        messages,
                        has_more_before: false,
                        has_more_after: false,
                    })
                }
            })
            .post(
                move |Path(cid): Path<Uuid>, Json(req): Json<SendMessageRequest>| {
                    let m1_arrived = Arc::clone(&m1_arrived_post);
                    let m1_release = Arc::clone(&m1_release_post);
                    let m1_cid = Arc::clone(&m1_client_id_for_post);
                    let m2_sent = Arc::clone(&m2_sent_post);
                    let bodies = Arc::clone(&sent_bodies_post);
                    async move {
                        if req.body == "msg-1" {
                            *m1_cid.lock().unwrap() = Some(req.client_msg_id);
                            m1_arrived.notify_one();
                            m1_release.notified().await;
                        } else {
                            bodies.lock().unwrap().push(req.body.clone());
                            m2_sent.notify_one();
                        }
                        (
                            StatusCode::CREATED,
                            Json(MessageDto {
                                id: Uuid::new_v4(),
                                chat_id: cid,
                                seq: if req.body == "msg-1" { 1 } else { 2 },
                                sender_id: sender_id_for_post,
                                client_msg_id: req.client_msg_id,
                                body: req.body,
                                reply_to_id: req.reply_to_id,
                                attachments: Vec::new(),
                                reactions: Vec::new(),
                                created_at: Utc::now(),
                                edited_at: None,
                                deleted_at: None,
                            }),
                        )
                    }
                },
            ),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    async fn wait_for(
        runtime: &CoreRuntime,
        timeout: Duration,
        mut pred: impl FnMut(&AppStateSnapshot) -> bool,
    ) -> AppStateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut rx = runtime.subscribe_snapshots();
        loop {
            let snap = runtime.snapshot();
            if pred(&snap) {
                return snap;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for snapshot condition; last={snap:?}");
            };
            let _ = tokio::time::timeout(rem, rx.changed()).await;
        }
    }

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated && !s.chats.is_empty()
    })
    .await;

    // Enqueue msg-1 (blocks in-flight) and msg-2 (queued behind msg-1).
    runtime.send_command(CoreCommand::SendMessage {
        chat_id,
        body: "msg-1".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    tokio::time::timeout(Duration::from_secs(3), m1_arrived.notified())
        .await
        .expect("msg-1 should reach server");

    runtime.send_command(CoreCommand::SendMessage {
        chat_id,
        body: "msg-2".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    wait_for(&runtime, Duration::from_secs(2), |s| s.outbox.len() == 2).await;

    // Trigger REST resync via SelectChat; server returns msg-1 as already delivered.
    // reconcile_outbox_after_resync must immediately drain msg-2 even while msg-1 HTTP is held.
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(chat_id),
    });

    tokio::time::timeout(Duration::from_secs(3), m2_sent.notified())
        .await
        .expect("reconcile_outbox_after_resync must spawn drain for queued msg-2");
    wait_for(&runtime, Duration::from_secs(3), |s| s.outbox.is_empty()).await;
    assert_eq!(*sent_bodies.lock().unwrap(), vec!["msg-2".to_string()]);

    m1_release.notify_one();
    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn k_i6_deferred_camera_after_probe_sends_update_call_state() {
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_core::{
        AuthPhase, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
        NoopNotificationSink,
    };
    use rudis_proto::{
        AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto, CallParticipantState,
        CallStatus, StartCallRequest, StartCallResponse, UpdateCallStateRequest, UserDto, UserKind,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let peer_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let probe_arrived = Arc::new(Notify::new());
    let probe_release = Arc::new(Notify::new());
    let state_updates: Arc<Mutex<Vec<(Uuid, UpdateCallStateRequest)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let state_updated = Arc::new(Notify::new());

    let user_login = user.clone();
    let me_id = user.id;
    let probe_arrived_srv = Arc::clone(&probe_arrived);
    let probe_release_srv = Arc::clone(&probe_release);
    let state_updates_srv = Arc::clone(&state_updates);
    let state_updated_srv = Arc::clone(&state_updated);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/network/probe",
            get(move || {
                let arrived = Arc::clone(&probe_arrived_srv);
                let release = Arc::clone(&probe_release_srv);
                async move {
                    arrived.notify_one();
                    release.notified().await;
                    (StatusCode::OK, vec![0u8; PROBE_EXPECTED_BYTES])
                }
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                move |Path(chat_id): Path<Uuid>, Json(req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: call_id,
                        chat_id,
                        kind: CallKind::Dm,
                        status: CallStatus::Ringing,
                        livekit_room: format!("room-{call_id}"),
                        started_by: me_id,
                        started_at: Utc::now(),
                        activated_at: None,
                        ended_at: None,
                        end_reason: None,
                        participants: vec![
                            CallParticipantDto {
                                user_id: me_id,
                                state: CallParticipantState::Joined,
                                muted: false,
                                deafened: false,
                                camera_on: req.with_video,
                                joined_at: Some(Utc::now()),
                            },
                            CallParticipantDto {
                                user_id: peer_id,
                                state: CallParticipantState::Ringing,
                                muted: false,
                                deafened: false,
                                camera_on: false,
                                joined_at: None,
                            },
                        ],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "wss://livekit.loopback.test".to_string(),
                        token: format!("lk-token-{call_id}"),
                        expires_in_secs: 300,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/state",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<UpdateCallStateRequest>| {
                    let updates = Arc::clone(&state_updates_srv);
                    let notify = Arc::clone(&state_updated_srv);
                    async move {
                        updates.lock().unwrap().push((cid, req));
                        notify.notify_one();
                        StatusCode::NO_CONTENT
                    }
                },
            ),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    async fn wait_for(
        runtime: &CoreRuntime,
        timeout: Duration,
        mut pred: impl FnMut(&AppStateSnapshot) -> bool,
    ) -> AppStateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut rx = runtime.subscribe_snapshots();
        loop {
            let snap = runtime.snapshot();
            if pred(&snap) {
                return snap;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for snapshot condition; last={snap:?}");
            };
            let _ = tokio::time::timeout(rem, rx.changed()).await;
        }
    }

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    // Cellular transport forces Probe on call start.
    runtime.send_command(CoreCommand::NetworkChanged {
        transport: NetworkTransportClass::Cellular,
        force_reconnect: false,
    });

    runtime.send_command(CoreCommand::StartCall {
        chat_id: Uuid::new_v4(),
        with_video: false,
    });
    tokio::time::timeout(Duration::from_secs(3), probe_arrived.notified())
        .await
        .expect("probe should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;

    // Enable camera while Probe is still pending: deferred locally, no server state update yet.
    runtime.send_command(CoreCommand::SetCameraEnabled(true));
    wait_for(&runtime, Duration::from_secs(2), |s| {
        s.active_call.as_ref().is_some_and(|c| c.camera_on)
    })
    .await;
    assert!(
        !media.snapshot().camera_enabled,
        "camera must remain deferred in MediaEngine while Probe is pending"
    );
    assert!(
        state_updates.lock().unwrap().is_empty(),
        "update_call_state must not be sent while camera is deferred during Probe"
    );

    // Release Probe -> deferred camera starts and notifies server via update_call_state.
    probe_release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), state_updated.notified())
        .await
        .expect("deferred camera resolution must send update_call_state(camera_on: Some(true))");

    assert!(media.snapshot().camera_enabled);
    let recorded = state_updates.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, call_id);
    assert_eq!(recorded[0].1.camera_on, Some(true));
    assert_eq!(recorded[0].1.muted, None);
    assert_eq!(recorded[0].1.deafened, None);

    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn duplicate_call_start_join_accept_in_active_call_preserves_arbiter_and_probe() {
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_core::{
        AuthPhase, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
        NoopNotificationSink,
    };
    use rudis_proto::{
        AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto, CallParticipantState,
        CallStatus, StartCallRequest, StartCallResponse, UserDto, UserKind,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let peer_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let probe_hits = Arc::new(AtomicUsize::new(0));
    let probe_arrived = Arc::new(Notify::new());
    let probe_release = Arc::new(Notify::new());

    let user_login = user.clone();
    let me_id = user.id;
    let probe_hits_srv = Arc::clone(&probe_hits);
    let probe_arrived_srv = Arc::clone(&probe_arrived);
    let probe_release_srv = Arc::clone(&probe_release);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/network/probe",
            get(move || {
                let hits = Arc::clone(&probe_hits_srv);
                let arrived = Arc::clone(&probe_arrived_srv);
                let release = Arc::clone(&probe_release_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    arrived.notify_one();
                    release.notified().await;
                    // Fail closed to Survival so arbiter must act on preserved remote_tracks.
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: call_id,
                        chat_id: cid,
                        kind: CallKind::Dm,
                        status: CallStatus::Ringing,
                        livekit_room: format!("room-{call_id}"),
                        started_by: me_id,
                        started_at: Utc::now(),
                        activated_at: None,
                        ended_at: None,
                        end_reason: None,
                        participants: vec![
                            CallParticipantDto {
                                user_id: me_id,
                                state: CallParticipantState::Joined,
                                muted: false,
                                deafened: false,
                                camera_on: req.with_video,
                                joined_at: Some(Utc::now()),
                            },
                            CallParticipantDto {
                                user_id: peer_id,
                                state: CallParticipantState::Ringing,
                                muted: false,
                                deafened: false,
                                camera_on: false,
                                joined_at: None,
                            },
                        ],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "wss://livekit.loopback.test".to_string(),
                        token: format!("lk-token-{call_id}"),
                        expires_in_secs: 300,
                    })
                },
            ),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    async fn wait_for(
        runtime: &CoreRuntime,
        timeout: Duration,
        mut pred: impl FnMut(&AppStateSnapshot) -> bool,
    ) -> AppStateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut rx = runtime.subscribe_snapshots();
        loop {
            let snap = runtime.snapshot();
            if pred(&snap) {
                return snap;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for snapshot condition; last={snap:?}");
            };
            let _ = tokio::time::timeout(rem, rx.changed()).await;
        }
    }

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    runtime.send_command(CoreCommand::NetworkChanged {
        transport: NetworkTransportClass::Cellular,
        force_reconnect: false,
    });
    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    tokio::time::timeout(Duration::from_secs(3), probe_arrived.notified())
        .await
        .expect("initial probe should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;
    assert_eq!(probe_hits.load(Ordering::SeqCst), 1);

    // Peer publishes mic + camera during Probe; arbiter must retain them across duplicate commands.
    media.emit_event(MediaEvent::RemoteTrackPublished {
        user_id: peer_id,
        source: RemoteTrackKind::Microphone,
        track_sid: "mic-1".to_string(),
        width: 0,
        height: 0,
        fps: 0,
    });
    media.emit_event(MediaEvent::RemoteTrackPublished {
        user_id: peer_id,
        source: RemoteTrackKind::Camera,
        track_sid: "cam-1".to_string(),
        width: 640,
        height: 480,
        fps: 30,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Duplicate StartCall / JoinCall / AcceptCall for the same active call must be a no-op
    // and must NOT reset SurvivalVideoArbiter or restart Probe.
    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    runtime.send_command(CoreCommand::JoinCall {
        call_id,
        with_video: false,
    });
    runtime.send_command(CoreCommand::AcceptCall {
        call_id,
        with_video: false,
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        probe_hits.load(Ordering::SeqCst),
        1,
        "duplicate call start/join/accept must not restart Probe"
    );

    // Release Probe -> fails closed to Survival; preserved remote camera must be subscribed.
    probe_release.notify_one();
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.survival_video_status == SurvivalVideoStatus::SingleWebcam(peer_id)
    })
    .await;
    assert!(
        media
            .snapshot()
            .track_subscription_calls
            .iter()
            .any(|c| c.track_sid == "cam-1"
                && c.subscribed
                && c.quality == Some(RemoteVideoQuality::Low)),
        "preserved remote camera track must be subscribed when Probe resolves to Survival"
    );

    // Duplicate commands after Probe must also preserve arbiter state without restarting Probe.
    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    runtime.send_command(CoreCommand::JoinCall {
        call_id,
        with_video: false,
    });
    runtime.send_command(CoreCommand::AcceptCall {
        call_id,
        with_video: false,
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        runtime.snapshot().survival_video_status,
        SurvivalVideoStatus::SingleWebcam(peer_id),
        "duplicate call commands in active call must not reset SurvivalVideoArbiter"
    );
    assert_eq!(probe_hits.load(Ordering::SeqCst), 1);

    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn deferred_camera_after_probe_rolls_back_camera_on_when_enable_fails() {
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use chrono::Utc;
    use rudis_core::{
        AuthPhase, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
        NoopNotificationSink,
    };
    use rudis_proto::{
        AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto, CallParticipantState,
        CallStatus, StartCallRequest, StartCallResponse, UpdateCallStateRequest, UserDto, UserKind,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let peer_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    let probe_arrived = Arc::new(Notify::new());
    let probe_release = Arc::new(Notify::new());
    let state_updates: Arc<Mutex<Vec<(Uuid, UpdateCallStateRequest)>>> =
        Arc::new(Mutex::new(Vec::new()));

    let user_login = user.clone();
    let me_id = user.id;
    let probe_arrived_srv = Arc::clone(&probe_arrived);
    let probe_release_srv = Arc::clone(&probe_release);
    let state_updates_srv = Arc::clone(&state_updates);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/network/probe",
            get(move || {
                let arrived = Arc::clone(&probe_arrived_srv);
                let release = Arc::clone(&probe_release_srv);
                async move {
                    arrived.notify_one();
                    release.notified().await;
                    (StatusCode::OK, vec![0u8; PROBE_EXPECTED_BYTES])
                }
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                move |Path(chat_id): Path<Uuid>, Json(req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: call_id,
                        chat_id,
                        kind: CallKind::Dm,
                        status: CallStatus::Ringing,
                        livekit_room: format!("room-{call_id}"),
                        started_by: me_id,
                        started_at: Utc::now(),
                        activated_at: None,
                        ended_at: None,
                        end_reason: None,
                        participants: vec![
                            CallParticipantDto {
                                user_id: me_id,
                                state: CallParticipantState::Joined,
                                muted: false,
                                deafened: false,
                                camera_on: req.with_video,
                                joined_at: Some(Utc::now()),
                            },
                            CallParticipantDto {
                                user_id: peer_id,
                                state: CallParticipantState::Ringing,
                                muted: false,
                                deafened: false,
                                camera_on: false,
                                joined_at: None,
                            },
                        ],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "wss://livekit.loopback.test".to_string(),
                        token: format!("lk-token-{call_id}"),
                        expires_in_secs: 300,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/state",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<UpdateCallStateRequest>| {
                    let updates = Arc::clone(&state_updates_srv);
                    async move {
                        updates.lock().unwrap().push((cid, req));
                        StatusCode::NO_CONTENT
                    }
                },
            ),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    media.set_fail_camera(Some("camera busy".to_string()));
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    async fn wait_for(
        runtime: &CoreRuntime,
        timeout: Duration,
        mut pred: impl FnMut(&AppStateSnapshot) -> bool,
    ) -> AppStateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut rx = runtime.subscribe_snapshots();
        loop {
            let snap = runtime.snapshot();
            if pred(&snap) {
                return snap;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for snapshot condition; last={snap:?}");
            };
            let _ = tokio::time::timeout(rem, rx.changed()).await;
        }
    }

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    runtime.send_command(CoreCommand::NetworkChanged {
        transport: NetworkTransportClass::Cellular,
        force_reconnect: false,
    });
    runtime.send_command(CoreCommand::StartCall {
        chat_id: Uuid::new_v4(),
        with_video: false,
    });
    tokio::time::timeout(Duration::from_secs(3), probe_arrived.notified())
        .await
        .expect("probe should start");
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;

    // Optimistic camera_on=true while Probe is pending.
    runtime.send_command(CoreCommand::SetCameraEnabled(true));
    wait_for(&runtime, Duration::from_secs(2), |s| {
        s.active_call.as_ref().is_some_and(|c| c.camera_on)
    })
    .await;

    // Probe completes -> deferred set_camera_enabled(true) fails -> camera_on rolls back to false.
    probe_release.notify_one();
    let rolled_back = wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.as_ref().is_some_and(|c| !c.camera_on)
    })
    .await;
    assert!(!media.snapshot().camera_enabled);
    assert!(
        rolled_back
            .status_banner
            .as_deref()
            .is_some_and(|b| b.contains("camera busy")),
        "status banner should surface camera failure: {:?}",
        rolled_back.status_banner
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        state_updates.lock().unwrap().is_empty(),
        "failed deferred camera must not send update_call_state(camera_on: Some(true))"
    );

    drop(runtime);
    server_task.abort();
}
