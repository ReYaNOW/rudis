use std::sync::{Arc, Mutex};
use std::time::Duration;

use rudis_core::traits::{
    BoxFuture, DeviceId, FrameSink, JoinParams, MediaDevice, MediaEvent, VoiceMode,
};
use rudis_core::{
    CoreCommand, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
    InMemoryStorage, MediaEngine, MediaEngineError, MockMediaEngine, NoopNotificationSink,
};
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Default)]
struct AudioSwitchCalls {
    input_calls: Vec<Option<DeviceId>>,
    output_calls: Vec<Option<DeviceId>>,
    fail_input: Option<MediaEngineError>,
    fail_output: Option<MediaEngineError>,
}

struct RecordingMediaEngine {
    inner: MockMediaEngine,
    calls: Arc<Mutex<AudioSwitchCalls>>,
}

impl RecordingMediaEngine {
    fn new(calls: Arc<Mutex<AudioSwitchCalls>>) -> Self {
        Self {
            inner: MockMediaEngine::new(),
            calls,
        }
    }

    fn emit_event(&self, event: MediaEvent) {
        self.inner.emit_event(event);
    }
}

impl MediaEngine for RecordingMediaEngine {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        self.inner.list_audio_inputs()
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        self.inner.list_audio_outputs()
    }

    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        self.inner.list_cameras()
    }

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut guard = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        guard.input_calls.push(device_id.clone());
        if let Some(err) = guard.fail_input.clone() {
            return Err(err);
        }
        drop(guard);
        self.inner.set_audio_input(device_id)
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut guard = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        guard.output_calls.push(device_id.clone());
        if let Some(err) = guard.fail_output.clone() {
            return Err(err);
        }
        drop(guard);
        self.inner.set_audio_output(device_id)
    }

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        self.inner.start_mic_test(device_id)
    }

    fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
        self.inner.stop_mic_test()
    }

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        self.inner.start_camera_preview(device_id)
    }

    fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
        self.inner.stop_camera_preview()
    }

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        self.inner.join_room(params)
    }

    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        self.inner.refresh_token(token)
    }

    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        self.inner.leave_room()
    }

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
        self.inner.set_mic_muted(muted)
    }

    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
        self.inner.set_deafened(deafened)
    }

    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
        self.inner.set_voice_mode(mode)
    }

    fn set_ai_noise_suppression(&self, enabled: bool) -> Result<(), MediaEngineError> {
        self.inner.set_ai_noise_suppression(enabled)
    }

    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        self.inner.set_peer_volume(user_id, gain)
    }

    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        self.inner.set_camera_enabled(enabled, device_id)
    }

    fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        self.inner.poll_video_frames(sink);
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
        self.inner.subscribe_events()
    }
}

#[tokio::test]
async fn select_devices_switches_input_and_output_independently_and_keeps_system_none() {
    let calls = Arc::new(Mutex::new(AudioSwitchCalls::default()));
    let media = Arc::new(RecordingMediaEngine::new(Arc::clone(&calls)));
    let storage = Arc::new(InMemoryStorage::new());
    let secrets = Arc::new(InMemorySecretStore::new());
    let notifications = Arc::new(NoopNotificationSink);
    let waker = Arc::new(CountingUiWaker::new());

    let handle = CoreRuntime::with_config(
        storage,
        secrets,
        media,
        notifications,
        waker,
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    // 1. Change only audio_in -> only set_audio_input is called.
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:usb_mic".to_string()),
        audio_out: None,
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let c = calls.lock().unwrap();
        assert_eq!(
            c.input_calls,
            vec![Some("pulse:source:usb_mic".to_string())]
        );
        assert!(
            c.output_calls.is_empty(),
            "changing only audio_in must not call set_audio_output"
        );
    }

    // 2. Change only audio_out -> only set_audio_output is called.
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:usb_mic".to_string()),
        audio_out: Some("pulse:sink:hdmi_monitor".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let c = calls.lock().unwrap();
        assert_eq!(c.input_calls.len(), 1);
        assert_eq!(
            c.output_calls,
            vec![Some("pulse:sink:hdmi_monitor".to_string())]
        );
    }

    // 3. Switch audio_in back to "Система" (None) -> persists None and only calls set_audio_input(None).
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: None,
        audio_out: Some("pulse:sink:hdmi_monitor".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let c = calls.lock().unwrap();
        assert_eq!(
            c.input_calls,
            vec![Some("pulse:source:usb_mic".to_string()), None]
        );
        assert_eq!(c.output_calls.len(), 1);
    }
    let snap = handle.snapshot();
    assert_eq!(snap.settings.selected_audio_input, None);
    assert_eq!(
        snap.settings.selected_audio_output.as_deref(),
        Some("pulse:sink:hdmi_monitor")
    );
}

#[tokio::test]
async fn failed_audio_switch_preserves_settings_and_sets_status_banner() {
    let calls = Arc::new(Mutex::new(AudioSwitchCalls::default()));
    let media = Arc::new(RecordingMediaEngine::new(Arc::clone(&calls)));
    let handle = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::clone(&media) as Arc<dyn MediaEngine>,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    // Seed working devices first and confirm they are active.
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:working_mic".to_string()),
        audio_out: Some("pulse:sink:working_spk".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    media.emit_event(MediaEvent::AudioInputSwitched(Some(
        "pulse:source:working_mic".to_string(),
    )));
    media.emit_event(MediaEvent::AudioOutputSwitched(Some(
        "pulse:sink:working_spk".to_string(),
    )));
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 1. Synchronous error in SelectDevices preserves previous devices and sets status_banner.
    {
        let mut c = calls.lock().unwrap();
        c.fail_input = Some(MediaEngineError::DeviceNotFound("dead_mic".to_string()));
        c.fail_output = Some(MediaEngineError::DeviceNotFound("dead_spk".to_string()));
    }
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:dead_mic".to_string()),
        audio_out: Some("pulse:sink:dead_spk".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap = handle.snapshot();
    assert_eq!(
        snap.settings.selected_audio_input.as_deref(),
        Some("pulse:source:working_mic")
    );
    assert_eq!(
        snap.settings.selected_audio_output.as_deref(),
        Some("pulse:sink:working_spk")
    );
    assert!(
        snap.status_banner
            .as_deref()
            .is_some_and(|b| b.contains("Failed to switch audio")),
        "expected status_banner on failed SelectDevices, got {:?}",
        snap.status_banner
    );

    // 2. Synchronous error in UpdateClientSettings also preserves previous devices and sets banner.
    let mut updated = snap.settings.clone();
    updated.selected_audio_input = Some("pulse:source:dead_mic_2".to_string());
    updated.selected_audio_output = Some("pulse:sink:dead_spk_2".to_string());
    assert!(handle.send_command(CoreCommand::UpdateClientSettings(Box::new(updated))));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap = handle.snapshot();
    assert_eq!(
        snap.settings.selected_audio_input.as_deref(),
        Some("pulse:source:working_mic")
    );
    assert_eq!(
        snap.settings.selected_audio_output.as_deref(),
        Some("pulse:sink:working_spk")
    );

    // 3. Async worker error rolls back selected_audio_input so retrying the same device is not suppressed.
    {
        let mut c = calls.lock().unwrap();
        c.fail_input = None;
        c.fail_output = None;
        c.input_calls.clear();
    }
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:flaky_mic".to_string()),
        audio_out: Some("pulse:sink:working_spk".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    media.emit_event(MediaEvent::Error(
        "failed to switch audio input: device busy".to_string(),
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap = handle.snapshot();
    assert_eq!(
        snap.settings.selected_audio_input.as_deref(),
        Some("pulse:source:working_mic")
    );
    assert_eq!(
        snap.status_banner.as_deref(),
        Some("failed to switch audio input: device busy")
    );

    // Retry selecting the same device now succeeds and invokes set_audio_input again.
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("pulse:source:flaky_mic".to_string()),
        audio_out: Some("pulse:sink:working_spk".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let c = calls.lock().unwrap();
    assert_eq!(c.input_calls.len(), 2);
}

#[tokio::test]
async fn chained_audio_switch_rollback_restores_original_confirmed_device() {
    let calls = Arc::new(Mutex::new(AudioSwitchCalls::default()));
    let media = Arc::new(RecordingMediaEngine::new(Arc::clone(&calls)));
    let handle = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::clone(&media) as Arc<dyn MediaEngine>,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    // Confirm initial devices A (input & output).
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("mic-A".to_string()),
        audio_out: Some("spk-A".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    media.emit_event(MediaEvent::AudioInputSwitched(Some("mic-A".to_string())));
    media.emit_event(MediaEvent::AudioOutputSwitched(Some("spk-A".to_string())));
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 1. SelectDevices chain: A -> B -> C before B is ready, then C fails -> rollback to A (not B).
    calls.lock().unwrap().input_calls.clear();
    calls.lock().unwrap().output_calls.clear();
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("mic-B".to_string()),
        audio_out: Some("spk-B".to_string()),
        camera: None,
    }));
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("mic-C".to_string()),
        audio_out: Some("spk-C".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    media.emit_event(MediaEvent::Error(
        "failed to switch audio input: busy".to_string(),
    ));
    media.emit_event(MediaEvent::Error(
        "failed to switch audio output: busy".to_string(),
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let snap = handle.snapshot();
    assert_eq!(snap.settings.selected_audio_input.as_deref(), Some("mic-A"));
    assert_eq!(
        snap.settings.selected_audio_output.as_deref(),
        Some("spk-A")
    );

    // Selecting B again is NOT suppressed.
    calls.lock().unwrap().input_calls.clear();
    calls.lock().unwrap().output_calls.clear();
    assert!(handle.send_command(CoreCommand::SelectDevices {
        audio_in: Some("mic-B".to_string()),
        audio_out: Some("spk-B".to_string()),
        camera: None,
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let c = calls.lock().unwrap();
        assert_eq!(c.input_calls, vec![Some("mic-B".to_string())]);
        assert_eq!(c.output_calls, vec![Some("spk-B".to_string())]);
    }

    // Confirm B succeeded; subsequent UpdateClientSettings chain B -> C -> D failing rolls back to B.
    media.emit_event(MediaEvent::AudioInputSwitched(Some("mic-B".to_string())));
    media.emit_event(MediaEvent::AudioOutputSwitched(Some("spk-B".to_string())));
    tokio::time::sleep(Duration::from_millis(40)).await;

    let mut s_c = handle.snapshot().settings;
    s_c.selected_audio_input = Some("mic-C".to_string());
    s_c.selected_audio_output = Some("spk-C".to_string());
    assert!(handle.send_command(CoreCommand::UpdateClientSettings(Box::new(s_c.clone()))));

    let mut s_d = s_c;
    s_d.selected_audio_input = Some("mic-D".to_string());
    s_d.selected_audio_output = Some("spk-D".to_string());
    assert!(handle.send_command(CoreCommand::UpdateClientSettings(Box::new(s_d))));
    tokio::time::sleep(Duration::from_millis(60)).await;

    media.emit_event(MediaEvent::Error(
        "failed to switch audio input: missing".to_string(),
    ));
    media.emit_event(MediaEvent::Error(
        "failed to switch audio output: missing".to_string(),
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let snap = handle.snapshot();
    assert_eq!(snap.settings.selected_audio_input.as_deref(), Some("mic-B"));
    assert_eq!(
        snap.settings.selected_audio_output.as_deref(),
        Some("spk-B")
    );
}
