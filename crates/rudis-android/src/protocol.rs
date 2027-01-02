//! JNI protocol parsers and strict buffer/bounds validation for Android shell callbacks.

use rudis_core::{DeviceId, MediaDevice, RemoteTrackKind};
use rudis_proto::NetworkTransportClass;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Maximum video width or height accepted across the JNI boundary.
pub const MAX_VIDEO_DIMENSION: u32 = 1920;
/// Maximum PCM frames per audio callback (`100 ms` at `48 kHz`).
pub const MAX_AUDIO_FRAMES: usize = 4800;
/// Maximum audio channels accepted from WebRTC audio capture.
pub const MAX_AUDIO_CHANNELS: usize = 2;
/// Maximum audio frequency bands accepted from WebRTC audio capture.
pub const MAX_AUDIO_BANDS: usize = 3;

const HOST_EVENT_TYPES: &[&str] = &[
    "network_changed",
    "set_muted",
    "set_deafened",
    "leave_call",
    "camera_failed",
    "audio_outputs_changed",
    "audio_focus_changed",
    "room_event",
    "leave_ack",
    "trim_memory",
];

const ACTIVITY_EVENT_TYPES: &[&str] = &[
    "set_app_foreground",
    "back_pressed",
    "text_input",
    "text_submit",
    "upload_picked_file",
    "avatar_picked_file",
    "permission_result",
    "call_join_approved",
    "set_camera_enabled",
    "trim_memory",
    "open_from_notification",
];

/// Errors returned when validating or parsing JNI payloads and media buffers.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("invalid UTF-8 payload: {0}")]
    InvalidUtf8(String),
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("unknown event type: {0}")]
    UnknownEvent(String),
    #[error("invalid video dimensions: {width}x{height}")]
    InvalidVideoDimensions { width: u32, height: u32 },
    #[error("invalid video rotation: {0}")]
    InvalidVideoRotation(u16),
    #[error("invalid video buffer length: expected {expected}, got {actual}")]
    InvalidVideoBufferLen { expected: usize, actual: usize },
    #[error("invalid audio buffer: {0}")]
    InvalidAudioBuffer(String),
    #[error("invalid participant UUID: {0}")]
    InvalidUuid(String),
}

/// Memory trim level forwarded from Android `onTrimMemory` / `onLowMemory`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrimLevel {
    Moderate,
    Critical,
}

/// Android `AudioFocus` transition reported by `LiveKitBridge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFocusState {
    Gained,
    LostTransient,
    Lost,
}

/// Room events forwarded from Kotlin `LiveKitBridge` to [`crate::media::AndroidMediaEngine`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AndroidRoomEvent {
    Connected,
    Reconnected,
    Reconnecting,
    Disconnected {
        reason: String,
        #[serde(default)]
        is_local_leave: bool,
    },
    ActiveSpeakersChanged {
        identities: Vec<String>,
    },
    RemoteScreenShareChanged {
        identity: String,
        active: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        fps: u32,
    },
    RemoteScreenAudioChanged {
        identity: String,
        active: bool,
    },
    ConnectionQualityChanged {
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        transport: String,
        #[serde(default)]
        available_incoming_bitrate_kbps: Option<u32>,
    },
    TrackSubscribed {
        identity: String,
    },
    RemoteTrackPublished {
        identity: String,
        source: RemoteTrackKind,
        track_sid: String,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        fps: u32,
    },
    RemoteTrackUnpublished {
        identity: String,
        source: RemoteTrackKind,
        track_sid: String,
    },
    ParticipantDisconnected {
        identity: String,
    },
    Error {
        message: String,
    },
}

/// `Application`-scope events sent to `nativeHostEvent` (no `activityGen`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
    NetworkChanged {
        force_reconnect: bool,
        #[serde(default)]
        transport: NetworkTransportClass,
    },
    SetMuted {
        muted: bool,
    },
    SetDeafened {
        deafened: bool,
    },
    LeaveCall,
    CameraFailed {
        call_session_id: u64,
    },
    AudioOutputsChanged {
        outputs: Vec<MediaDevice>,
        active_id: Option<DeviceId>,
    },
    AudioFocusChanged {
        state: AudioFocusState,
    },
    RoomEvent {
        call_session_id: u64,
        event: AndroidRoomEvent,
    },
    LeaveAck {
        call_session_id: u64,
    },
    TrimMemory {
        level: TrimLevel,
    },
}

/// `Activity`-scope events sent to `nativeActivityEvent` (paired with `activityGen`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActivityEvent {
    SetAppForeground {
        foreground: bool,
    },
    BackPressed,
    TextInput {
        field_id: String,
        text: String,
        #[serde(default)]
        selection_start: usize,
        #[serde(default)]
        selection_end: usize,
    },
    TextSubmit {
        field_id: String,
    },
    UploadPickedFile {
        session_epoch: u64,
        chat_id: Uuid,
        path: String,
        filename: String,
        mime_type: String,
        mode: String,
    },
    AvatarPickedFile {
        session_epoch: u64,
        path: String,
        filename: String,
    },
    PermissionResult {
        request_id: u64,
        granted: bool,
    },
    CallJoinApproved {
        chat_id: Uuid,
        with_video: bool,
        #[serde(default)]
        accept_call_id: Option<Uuid>,
    },
    SetCameraEnabled {
        enabled: bool,
    },
    TrimMemory {
        level: TrimLevel,
    },
    OpenFromNotification {
        #[serde(default)]
        chat_id: Option<Uuid>,
        #[serde(default)]
        open_call: bool,
    },
}

/// Unified shell event returned by [`parse_shell_event`].
#[derive(Clone, Debug, PartialEq)]
pub enum ShellEvent {
    Host(HostEvent),
    Activity(ActivityEvent),
}

fn parse_utf8_json_with_type(bytes: &[u8]) -> Result<(String, serde_json::Value), ProtocolError> {
    let text =
        std::str::from_utf8(bytes).map_err(|err| ProtocolError::InvalidUtf8(err.to_string()))?;
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| ProtocolError::InvalidJson(err.to_string()))?;
    let Some(event_type) = value.get("type").and_then(serde_json::Value::as_str) else {
        return Err(ProtocolError::InvalidJson(
            "missing string \"type\" discriminator".to_string(),
        ));
    };
    Ok((event_type.to_string(), value))
}

/// Parses a UTF-8 JSON payload for `nativeHostEvent`.
pub fn parse_host_event(bytes: &[u8]) -> Result<HostEvent, ProtocolError> {
    let (event_type, value) = parse_utf8_json_with_type(bytes)?;
    if !HOST_EVENT_TYPES.contains(&event_type.as_str()) {
        return Err(ProtocolError::UnknownEvent(event_type));
    }
    serde_json::from_value(value).map_err(|err| ProtocolError::InvalidJson(err.to_string()))
}

/// Parses a UTF-8 JSON payload for `nativeActivityEvent`.
pub fn parse_activity_event(bytes: &[u8]) -> Result<ActivityEvent, ProtocolError> {
    let (event_type, value) = parse_utf8_json_with_type(bytes)?;
    if !ACTIVITY_EVENT_TYPES.contains(&event_type.as_str()) {
        return Err(ProtocolError::UnknownEvent(event_type));
    }
    serde_json::from_value(value).map_err(|err| ProtocolError::InvalidJson(err.to_string()))
}

/// Parses a UTF-8 JSON payload into either a [`HostEvent`] or [`ActivityEvent`].
pub fn parse_shell_event(bytes: &[u8]) -> Result<ShellEvent, ProtocolError> {
    let (event_type, value) = parse_utf8_json_with_type(bytes)?;
    if HOST_EVENT_TYPES.contains(&event_type.as_str()) {
        let host = serde_json::from_value(value)
            .map_err(|err| ProtocolError::InvalidJson(err.to_string()))?;
        return Ok(ShellEvent::Host(host));
    }
    if ACTIVITY_EVENT_TYPES.contains(&event_type.as_str()) {
        let activity = serde_json::from_value(value)
            .map_err(|err| ProtocolError::InvalidJson(err.to_string()))?;
        return Ok(ShellEvent::Activity(activity));
    }
    Err(ProtocolError::UnknownEvent(event_type))
}

fn validate_video_dims_and_rotation(
    width: u32,
    height: u32,
    rotation_deg: u16,
) -> Result<(), ProtocolError> {
    if width == 0 || height == 0 || width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return Err(ProtocolError::InvalidVideoDimensions { width, height });
    }
    if !matches!(rotation_deg, 0 | 90 | 180 | 270) {
        return Err(ProtocolError::InvalidVideoRotation(rotation_deg));
    }
    Ok(())
}

/// Validates RGBA8888 frame dimensions, rotation, and exact byte length (`w * h * 4`).
pub fn validate_rgba_frame_buffer(
    width: u32,
    height: u32,
    rotation_deg: u16,
    len: usize,
) -> Result<usize, ProtocolError> {
    validate_video_dims_and_rotation(width, height, rotation_deg)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(ProtocolError::InvalidVideoDimensions { width, height })?;
    if len != expected {
        return Err(ProtocolError::InvalidVideoBufferLen {
            expected,
            actual: len,
        });
    }
    Ok(expected)
}

/// Validates YUV I420 frame dimensions, rotation, and exact byte length
/// (`w * h + 2 * ceil(w / 2) * ceil(h / 2)`), returning `(y_len, uv_len, total_len)`.
pub fn validate_yuv_i420_frame_buffer(
    width: u32,
    height: u32,
    rotation_deg: u16,
    len: usize,
) -> Result<(usize, usize, usize), ProtocolError> {
    validate_video_dims_and_rotation(width, height, rotation_deg)?;
    let w = width as usize;
    let h = height as usize;
    let y_len = w
        .checked_mul(h)
        .ok_or(ProtocolError::InvalidVideoDimensions { width, height })?;
    let uv_w = w.div_ceil(2);
    let uv_h = h.div_ceil(2);
    let uv_len = uv_w
        .checked_mul(uv_h)
        .ok_or(ProtocolError::InvalidVideoDimensions { width, height })?;
    let total_len = uv_len
        .checked_mul(2)
        .and_then(|uv_both| y_len.checked_add(uv_both))
        .ok_or(ProtocolError::InvalidVideoDimensions { width, height })?;
    if len != total_len {
        return Err(ProtocolError::InvalidVideoBufferLen {
            expected: total_len,
            actual: len,
        });
    }
    Ok((y_len, uv_len, total_len))
}

/// Validates audio callback parameters and buffer capacity with overflow checks.
pub fn validate_audio_buffer(
    frames: usize,
    channels: usize,
    bands: usize,
    sample_bytes: usize,
    capacity: usize,
) -> Result<usize, ProtocolError> {
    if !(1..=MAX_AUDIO_FRAMES).contains(&frames) {
        return Err(ProtocolError::InvalidAudioBuffer(format!(
            "frames {frames} outside 1..={MAX_AUDIO_FRAMES}"
        )));
    }
    if !(1..=MAX_AUDIO_CHANNELS).contains(&channels) {
        return Err(ProtocolError::InvalidAudioBuffer(format!(
            "channels {channels} outside 1..={MAX_AUDIO_CHANNELS}"
        )));
    }
    if !(1..=MAX_AUDIO_BANDS).contains(&bands) {
        return Err(ProtocolError::InvalidAudioBuffer(format!(
            "bands {bands} outside 1..={MAX_AUDIO_BANDS}"
        )));
    }
    if sample_bytes != 2 && sample_bytes != 4 {
        return Err(ProtocolError::InvalidAudioBuffer(format!(
            "unsupported sample_bytes {sample_bytes}"
        )));
    }
    let required = frames
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(bands))
        .and_then(|n| n.checked_mul(sample_bytes))
        .ok_or_else(|| ProtocolError::InvalidAudioBuffer("audio buffer size overflow".into()))?;
    if required > capacity {
        return Err(ProtocolError::InvalidAudioBuffer(format!(
            "required {required} bytes exceeds capacity {capacity}"
        )));
    }
    Ok(required)
}

/// Parses a LiveKit `participant.identity` string strictly as a UUID.
pub fn parse_participant_uuid(identity: &str) -> Result<Uuid, ProtocolError> {
    Uuid::parse_str(identity.trim()).map_err(|err| ProtocolError::InvalidUuid(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_negative_inputs() {
        // Invalid UTF-8.
        assert!(matches!(
            parse_shell_event(&[0xFF, 0xFE, 0xFD]),
            Err(ProtocolError::InvalidUtf8(_))
        ));
        assert!(matches!(
            parse_host_event(&[0xFF, 0x80]),
            Err(ProtocolError::InvalidUtf8(_))
        ));

        // Broken JSON.
        assert!(matches!(
            parse_shell_event(b"{not-valid-json"),
            Err(ProtocolError::InvalidJson(_))
        ));

        // Unknown event type.
        assert!(matches!(
            parse_shell_event(br#"{"type":"totally_unknown_event"}"#),
            Err(ProtocolError::UnknownEvent(_))
        ));
        assert!(matches!(
            parse_host_event(br#"{"type":"nonexistent"}"#),
            Err(ProtocolError::UnknownEvent(_))
        ));
        assert!(matches!(
            parse_activity_event(br#"{"type":"nonexistent"}"#),
            Err(ProtocolError::UnknownEvent(_))
        ));

        // Valid host & activity events parse cleanly.
        assert_eq!(
            parse_shell_event(br#"{"type":"network_changed","force_reconnect":true}"#),
            Ok(ShellEvent::Host(HostEvent::NetworkChanged {
                force_reconnect: true,
                transport: NetworkTransportClass::Unknown,
            }))
        );
        assert_eq!(
            parse_shell_event(br#"{"type":"back_pressed"}"#),
            Ok(ShellEvent::Activity(ActivityEvent::BackPressed))
        );
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        let approved_with_accept = format!(
            r#"{{"type":"call_join_approved","chat_id":"{chat_id}","with_video":true,"accept_call_id":"{call_id}"}}"#
        );
        assert_eq!(
            parse_activity_event(approved_with_accept.as_bytes()),
            Ok(ActivityEvent::CallJoinApproved {
                chat_id,
                with_video: true,
                accept_call_id: Some(call_id),
            })
        );
        let approved_without_accept =
            format!(r#"{{"type":"call_join_approved","chat_id":"{chat_id}","with_video":false}}"#);
        assert_eq!(
            parse_activity_event(approved_without_accept.as_bytes()),
            Ok(ActivityEvent::CallJoinApproved {
                chat_id,
                with_video: false,
                accept_call_id: None,
            })
        );
        assert_eq!(
            parse_activity_event(br#"{"type":"set_camera_enabled","enabled":true}"#),
            Ok(ActivityEvent::SetCameraEnabled { enabled: true })
        );
        let open_chat_payload =
            format!(r#"{{"type":"open_from_notification","chat_id":"{chat_id}"}}"#);
        assert_eq!(
            parse_activity_event(open_chat_payload.as_bytes()),
            Ok(ActivityEvent::OpenFromNotification {
                chat_id: Some(chat_id),
                open_call: false,
            })
        );
        assert_eq!(
            parse_activity_event(br#"{"type":"open_from_notification","open_call":true}"#),
            Ok(ActivityEvent::OpenFromNotification {
                chat_id: None,
                open_call: true,
            })
        );
        assert_eq!(
            parse_host_event(br#"{"type":"camera_failed","call_session_id":42}"#),
            Ok(HostEvent::CameraFailed {
                call_session_id: 42
            })
        );

        // Video dimensions out of bounds: w = 0, h = 0, w = 1921, h = 1921.
        assert!(matches!(
            validate_rgba_frame_buffer(0, 100, 0, 0),
            Err(ProtocolError::InvalidVideoDimensions { .. })
        ));
        assert!(matches!(
            validate_rgba_frame_buffer(100, 0, 0, 0),
            Err(ProtocolError::InvalidVideoDimensions { .. })
        ));
        assert!(matches!(
            validate_rgba_frame_buffer(1921, 100, 0, 1921 * 100 * 4),
            Err(ProtocolError::InvalidVideoDimensions { .. })
        ));
        assert!(matches!(
            validate_yuv_i420_frame_buffer(100, 1921, 0, 100 * 1921 * 3 / 2),
            Err(ProtocolError::InvalidVideoDimensions { .. })
        ));

        // Invalid rotation.
        assert!(matches!(
            validate_rgba_frame_buffer(4, 4, 45, 64),
            Err(ProtocolError::InvalidVideoRotation(45))
        ));
        assert!(matches!(
            validate_yuv_i420_frame_buffer(4, 4, 135, 24),
            Err(ProtocolError::InvalidVideoRotation(135))
        ));

        // Wrong buffer lengths for RGBA and YUV (including odd dimensions).
        assert!(matches!(
            validate_rgba_frame_buffer(4, 4, 0, 63),
            Err(ProtocolError::InvalidVideoBufferLen {
                expected: 64,
                actual: 63
            })
        ));
        // For 5x3 I420: Y = 15, U = ceil(5/2)*ceil(3/2) = 3*2 = 6, V = 6 => total = 27.
        assert_eq!(
            validate_yuv_i420_frame_buffer(5, 3, 90, 27),
            Ok((15, 6, 27))
        );
        assert!(matches!(
            validate_yuv_i420_frame_buffer(5, 3, 90, 26),
            Err(ProtocolError::InvalidVideoBufferLen {
                expected: 27,
                actual: 26
            })
        ));

        // Audio buffer negative cases: frames = 0, frames = 4801, channels = 0/3, bands = 0/4, small cap.
        assert!(matches!(
            validate_audio_buffer(0, 1, 1, 2, 960),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(4801, 1, 1, 2, 20_000),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(480, 0, 1, 2, 960),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(480, 3, 1, 2, 9600),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(480, 1, 0, 2, 960),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(480, 1, 4, 2, 9600),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert!(matches!(
            validate_audio_buffer(480, 2, 1, 2, 1919),
            Err(ProtocolError::InvalidAudioBuffer(_))
        ));
        assert_eq!(validate_audio_buffer(480, 2, 1, 2, 1920), Ok(1920));

        // Non-UUID participant identity.
        assert!(matches!(
            parse_participant_uuid("not-a-uuid"),
            Err(ProtocolError::InvalidUuid(_))
        ));
    }
}
