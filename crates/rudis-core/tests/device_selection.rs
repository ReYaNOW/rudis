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
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_calls
            .push(device_id.clone());
        self.inner.set_audio_input(device_id)
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_calls
            .push(device_id.clone());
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
