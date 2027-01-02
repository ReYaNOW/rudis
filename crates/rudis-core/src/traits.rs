//! Frozen platform-independent traits and test mocks for `rudis-core`.
//!
//! This module contains zero dependencies on `rudis-platform`, `winit`, `glow`, or `livekit`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rudis_proto::{EffectiveNetworkMode, NetworkTransportClass};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Heap-allocated `Send` future used for object-safe async trait methods on `Arc<dyn MediaEngine>`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque platform device identifier (audio input, audio output, or camera).
pub type DeviceId = String;

/// Errors returned by [`MediaEngine`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MediaEngineError {
    #[error("media engine unavailable: {0}")]
    Unavailable(String),
    #[error("device not found: {0}")]
    DeviceNotFound(String),
    #[error("not connected to a room")]
    NotInRoom,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("media operation failed: {0}")]
    OperationFailed(String),
}

/// Errors returned by [`StateStorage`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("invalid relative storage path: {0}")]
    InvalidPath(String),
    #[error("storage I/O error: {0}")]
    Io(String),
}

/// Errors returned by [`SecretStore`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SecretStoreError {
    #[error("system secret store unavailable: {0}")]
    Unavailable(String),
    #[error("secret store corrupted: {0}")]
    Corrupted(String),
    #[error("secret store I/O error: {0}")]
    Io(String),
}

/// Audio or video hardware device descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDevice {
    pub id: DeviceId,
    pub name: String,
    pub is_default: bool,
}

/// Voice transmission mode.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum VoiceMode {
    Vad { threshold_db: f32 },
    PushToTalk { active: bool },
}

impl Default for VoiceMode {
    fn default() -> Self {
        Self::Vad {
            threshold_db: -42.0,
        }
    }
}

/// Parameters required to join a LiveKit call room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinParams {
    pub url: String,
    pub token: String,
    pub local_user_id: Uuid,
    pub with_video: bool,
    pub audio_in: Option<DeviceId>,
    pub audio_out: Option<DeviceId>,
    pub camera: Option<DeviceId>,
    pub ai_noise_suppression: bool,
    pub effective_mode: EffectiveNetworkMode,
    pub probe_pending: bool,
}

/// Source kind of a remote media track published in a LiveKit room.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTrackKind {
    Microphone,
    Camera,
    ScreenShare,
    ScreenShareAudio,
}

/// Requested simulcast video quality layer for a remote video track subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteVideoQuality {
    Low,
    Medium,
    High,
}

/// Active tiled screen-share subscription parameters managed by `SurvivalVideoArbiter`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileScreenSubscription {
    pub sharer_id: Uuid,
    pub max_w: u16,
    pub max_h: u16,
    pub budget_kbps: u16,
}

/// Target bounding resolution for screen sharing (aspect-preserving, even dimensions).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenResolution {
    #[default]
    P720,
    P1080,
}

/// Target capture and encode frame rate for screen sharing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenFrameRate {
    #[default]
    Fps30,
    Fps60,
}

/// Content priority hint controlling WebRTC degradation preference and screencast mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenContentType {
    #[default]
    Smoothness,
    Clarity,
}

/// Kind of screen-share capture source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenSourceKind {
    Window,
    Monitor,
    Portal,
}

/// Audio capture mode accompanying a screen share.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ScreenAudioMode {
    #[default]
    None,
    Application {
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        stream_id: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    System,
}

/// Metadata describing an available screen-share video source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSourceInfo {
    pub id: String,
    pub kind: ScreenSourceKind,
    pub title: String,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub is_primary: bool,
}

/// Metadata describing an available application audio source for screen sharing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppSourceInfo {
    pub id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub stream_id: Option<String>,
    pub label: String,
}

/// Full configuration for starting a screen share session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareConfig {
    pub source_id: String,
    pub source_kind: ScreenSourceKind,
    pub resolution: ScreenResolution,
    pub fps: ScreenFrameRate,
    pub content_type: ScreenContentType,
    pub audio_mode: ScreenAudioMode,
}

/// Persisted default screen-share preferences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareDefaults {
    #[serde(default)]
    pub resolution: ScreenResolution,
    #[serde(default)]
    pub fps: ScreenFrameRate,
    #[serde(default)]
    pub content_type: ScreenContentType,
    #[serde(default)]
    pub prefer_audio: bool,
}

/// Active local screen-share state exposed to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalScreenShareState {
    pub config: ScreenShareConfig,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_active: bool,
    pub audio_warning: Option<String>,
    pub starting: bool,
}

/// Active remote participant screen-share state tracked by `rudis-core`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteScreenState {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_active: bool,
}

/// Actions bindable to global hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyAction {
    PushToTalk,
    ToggleMute,
    ToggleDeafen,
}

/// Platform-independent keyboard modifier bitset (left/right unified).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModifierSet {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub super_key: bool,
}

impl ModifierSet {
    /// Returns `true` when no modifier keys are active.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.super_key
    }

    /// Returns `true` if every modifier active in `self` is also active in `other`.
    #[must_use]
    pub const fn is_subset_of(self, other: Self) -> bool {
        (!self.ctrl || other.ctrl)
            && (!self.alt || other.alt)
            && (!self.shift || other.shift)
            && (!self.super_key || other.super_key)
    }
}

/// Closed set of physical W3C keyboard keys and side mouse buttons supported for hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyKey {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    Space,
    Tab,
    Backquote,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Comma,
    Period,
    Slash,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    CapsLock,
    Pause,
    Mouse4,
    Mouse5,
}

impl HotkeyKey {
    /// Returns a compact human-readable label for this key.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::KeyA => "A",
            Self::KeyB => "B",
            Self::KeyC => "C",
            Self::KeyD => "D",
            Self::KeyE => "E",
            Self::KeyF => "F",
            Self::KeyG => "G",
            Self::KeyH => "H",
            Self::KeyI => "I",
            Self::KeyJ => "J",
            Self::KeyK => "K",
            Self::KeyL => "L",
            Self::KeyM => "M",
            Self::KeyN => "N",
            Self::KeyO => "O",
            Self::KeyP => "P",
            Self::KeyQ => "Q",
            Self::KeyR => "R",
            Self::KeyS => "S",
            Self::KeyT => "T",
            Self::KeyU => "U",
            Self::KeyV => "V",
            Self::KeyW => "W",
            Self::KeyX => "X",
            Self::KeyY => "Y",
            Self::KeyZ => "Z",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::F13 => "F13",
            Self::F14 => "F14",
            Self::F15 => "F15",
            Self::F16 => "F16",
            Self::F17 => "F17",
            Self::F18 => "F18",
            Self::F19 => "F19",
            Self::F20 => "F20",
            Self::F21 => "F21",
            Self::F22 => "F22",
            Self::F23 => "F23",
            Self::F24 => "F24",
            Self::Space => "Space",
            Self::Tab => "Tab",
            Self::Backquote => "`",
            Self::Minus => "-",
            Self::Equal => "=",
            Self::BracketLeft => "[",
            Self::BracketRight => "]",
            Self::Backslash => "\\",
            Self::Semicolon => ";",
            Self::Quote => "'",
            Self::Comma => ",",
            Self::Period => ".",
            Self::Slash => "/",
            Self::ArrowUp => "Up",
            Self::ArrowDown => "Down",
            Self::ArrowLeft => "Left",
            Self::ArrowRight => "Right",
            Self::Insert => "Insert",
            Self::Delete => "Delete",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Numpad0 => "Num0",
            Self::Numpad1 => "Num1",
            Self::Numpad2 => "Num2",
            Self::Numpad3 => "Num3",
            Self::Numpad4 => "Num4",
            Self::Numpad5 => "Num5",
            Self::Numpad6 => "Num6",
            Self::Numpad7 => "Num7",
            Self::Numpad8 => "Num8",
            Self::Numpad9 => "Num9",
            Self::CapsLock => "CapsLock",
            Self::Pause => "Pause",
            Self::Mouse4 => "Mouse4",
            Self::Mouse5 => "Mouse5",
        }
    }

    fn parse_token(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed {
            "`" | "~" => return Some(Self::Backquote),
            "-" => return Some(Self::Minus),
            "=" => return Some(Self::Equal),
            "[" => return Some(Self::BracketLeft),
            "]" => return Some(Self::BracketRight),
            "\\" => return Some(Self::Backslash),
            ";" => return Some(Self::Semicolon),
            "'" => return Some(Self::Quote),
            "," => return Some(Self::Comma),
            "." => return Some(Self::Period),
            "/" => return Some(Self::Slash),
            _ => {}
        }

        let lower = trimmed.to_ascii_lowercase();
        if let Some(inner) = lower.strip_prefix("key(").and_then(|s| s.strip_suffix(')')) {
            return inner
                .trim()
                .parse::<u32>()
                .ok()
                .and_then(Self::from_legacy_winit_keycode);
        }
        let key = match lower.as_str() {
            "a" | "keya" => Self::KeyA,
            "b" | "keyb" => Self::KeyB,
            "c" | "keyc" => Self::KeyC,
            "d" | "keyd" => Self::KeyD,
            "e" | "keye" => Self::KeyE,
            "f" | "keyf" => Self::KeyF,
            "g" | "keyg" => Self::KeyG,
            "h" | "keyh" => Self::KeyH,
            "i" | "keyi" => Self::KeyI,
            "j" | "keyj" => Self::KeyJ,
            "k" | "keyk" => Self::KeyK,
            "l" | "keyl" => Self::KeyL,
            "m" | "keym" => Self::KeyM,
            "n" | "keyn" => Self::KeyN,
            "o" | "keyo" => Self::KeyO,
            "p" | "keyp" => Self::KeyP,
            "q" | "keyq" => Self::KeyQ,
            "r" | "keyr" => Self::KeyR,
            "s" | "keys" => Self::KeyS,
            "t" | "keyt" => Self::KeyT,
            "u" | "keyu" => Self::KeyU,
            "v" | "keyv" => Self::KeyV,
            "w" | "keyw" => Self::KeyW,
            "x" | "keyx" => Self::KeyX,
            "y" | "keyy" => Self::KeyY,
            "z" | "keyz" => Self::KeyZ,
            "0" | "digit0" => Self::Digit0,
            "1" | "digit1" => Self::Digit1,
            "2" | "digit2" => Self::Digit2,
            "3" | "digit3" => Self::Digit3,
            "4" | "digit4" => Self::Digit4,
            "5" | "digit5" => Self::Digit5,
            "6" | "digit6" => Self::Digit6,
            "7" | "digit7" => Self::Digit7,
            "8" | "digit8" => Self::Digit8,
            "9" | "digit9" => Self::Digit9,
            "f1" => Self::F1,
            "f2" => Self::F2,
            "f3" => Self::F3,
            "f4" => Self::F4,
            "f5" => Self::F5,
            "f6" => Self::F6,
            "f7" => Self::F7,
            "f8" => Self::F8,
            "f9" => Self::F9,
            "f10" => Self::F10,
            "f11" => Self::F11,
            "f12" => Self::F12,
            "f13" => Self::F13,
            "f14" => Self::F14,
            "f15" => Self::F15,
            "f16" => Self::F16,
            "f17" => Self::F17,
            "f18" => Self::F18,
            "f19" => Self::F19,
            "f20" => Self::F20,
            "f21" => Self::F21,
            "f22" => Self::F22,
            "f23" => Self::F23,
            "f24" => Self::F24,
            "space" => Self::Space,
            "tab" => Self::Tab,
            "backquote" | "grave" => Self::Backquote,
            "minus" => Self::Minus,
            "equal" => Self::Equal,
            "bracketleft" => Self::BracketLeft,
            "bracketright" => Self::BracketRight,
            "backslash" => Self::Backslash,
            "semicolon" => Self::Semicolon,
            "quote" => Self::Quote,
            "comma" => Self::Comma,
            "period" => Self::Period,
            "slash" => Self::Slash,
            "arrowup" | "up" => Self::ArrowUp,
            "arrowdown" | "down" => Self::ArrowDown,
            "arrowleft" | "left" => Self::ArrowLeft,
            "arrowright" | "right" => Self::ArrowRight,
            "insert" => Self::Insert,
            "delete" => Self::Delete,
            "home" => Self::Home,
            "end" => Self::End,
            "pageup" => Self::PageUp,
            "pagedown" => Self::PageDown,
            "numpad0" | "num0" => Self::Numpad0,
            "numpad1" | "num1" => Self::Numpad1,
            "numpad2" | "num2" => Self::Numpad2,
            "numpad3" | "num3" => Self::Numpad3,
            "numpad4" | "num4" => Self::Numpad4,
            "numpad5" | "num5" => Self::Numpad5,
            "numpad6" | "num6" => Self::Numpad6,
            "numpad7" | "num7" => Self::Numpad7,
            "numpad8" | "num8" => Self::Numpad8,
            "numpad9" | "num9" => Self::Numpad9,
            "capslock" => Self::CapsLock,
            "pause" => Self::Pause,
            "mouse4" | "mouse 4" | "back" => Self::Mouse4,
            "mouse5" | "mouse 5" | "forward" => Self::Mouse5,
            _ => return None,
        };
        Some(key)
    }

    /// Maps legacy `Key(<discriminant>)` values written by pre-Stage-2 `rudis-desktop`
    /// (`winit::keyboard::KeyCode as u32` in winit 0.30.x) to canonical [`HotkeyKey`].
    fn from_legacy_winit_keycode(code: u32) -> Option<Self> {
        let token = match code {
            0 => "`",
            1 => "\\",
            2 => "[",
            3 => "]",
            4 => ",",
            5..=14 => return Self::parse_token(&format!("digit{}", code - 5)),
            15 => "=",
            19..=44 => {
                let offset = u8::try_from(code - 19).ok()?;
                let ch = char::from(b'a' + offset);
                return Self::parse_token(&ch.to_string());
            }
            45 => "-",
            46 => ".",
            47 => "'",
            48 => ";",
            49 => "/",
            53 => "capslock",
            62 => "space",
            63 => "tab",
            72 => "delete",
            73 => "end",
            75 => "home",
            76 => "insert",
            77 => "pagedown",
            78 => "pageup",
            79 => "arrowdown",
            80 => "arrowleft",
            81 => "arrowright",
            82 => "arrowup",
            84..=93 => return Self::parse_token(&format!("numpad{}", code - 84)),
            119 => "pause",
            159..=182 => return Self::parse_token(&format!("f{}", code - 158)),
            _ => return None,
        };
        Self::parse_token(token)
    }
}

/// Key + optional modifier chord bound to a global hotkey action.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub key: HotkeyKey,
    #[serde(default)]
    pub modifiers: ModifierSet,
}

impl HotkeyBinding {
    /// Formats this binding as a human-readable shortcut label (e.g. `Ctrl+Shift+M`, `V`).
    #[must_use]
    pub fn display_label(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.super_key {
            parts.push("Super");
        }
        parts.push(self.key.display_label());
        parts.join("+")
    }
}

/// Parses a legacy `settings.json` `ptt_key` string (e.g. `"V"`, `"KeyV"`, `"Space"`, `"Ctrl+V"`)
/// into a canonical [`HotkeyBinding`]. Returns `None` for empty or unrecognized values.
#[must_use]
pub fn parse_legacy_ptt_key(raw: &str) -> Option<HotkeyBinding> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parts: Vec<&str> = trimmed.split('+').collect();
    if parts.iter().any(|p| p.trim().is_empty()) {
        return None;
    }

    let mut modifiers = ModifierSet::default();
    let (mod_parts, key_part) = parts.split_at(parts.len().saturating_sub(1));
    for part in mod_parts {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers.ctrl = true,
            "alt" | "option" => modifiers.alt = true,
            "shift" => modifiers.shift = true,
            "super" | "meta" | "cmd" | "command" | "win" => modifiers.super_key = true,
            _ => return None,
        }
    }

    let key = HotkeyKey::parse_token(key_part.first().copied()?)?;
    Some(HotkeyBinding { key, modifiers })
}

/// Persisted global hotkey bindings for the three Stage 2 voice actions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalHotkeysConfig {
    #[serde(default)]
    pub push_to_talk: Option<HotkeyBinding>,
    #[serde(default)]
    pub toggle_mute: Option<HotkeyBinding>,
    #[serde(default)]
    pub toggle_deafen: Option<HotkeyBinding>,
}

/// Runtime status of the OS global hotkey backend.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GlobalHotkeyBackendStatus {
    Active {
        backend: String,
        #[serde(default)]
        bound_actions: Vec<GlobalHotkeyAction>,
    },
    WaylandPortal {
        #[serde(default)]
        bound_actions: Vec<GlobalHotkeyAction>,
        #[serde(default)]
        needs_configuration: bool,
    },
    PermissionRequired {
        reason: String,
    },
    #[default]
    Unavailable,
}

impl GlobalHotkeyBackendStatus {
    /// Returns `true` when `action` is currently handled by the OS global hotkey backend.
    #[must_use]
    pub fn handles_action(&self, action: GlobalHotkeyAction) -> bool {
        match self {
            Self::Active { bound_actions, .. } | Self::WaylandPortal { bound_actions, .. } => {
                bound_actions.contains(&action)
            }
            Self::PermissionRequired { .. } | Self::Unavailable => false,
        }
    }
}

/// Real-time audio/video pipeline latency and xrun telemetry reported by [`MediaEngine`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CallPipelineTelemetry {
    // Audio pipeline latencies (ms); None = unmeasured (never fake 0.0)
    pub audio_capture_ms: Option<f32>,
    pub audio_capture_queue_ms: Option<f32>,
    pub audio_encode_ms: Option<f32>,
    pub network_rtt_ms: Option<u32>,
    pub audio_jitter_ms: Option<u32>,
    pub audio_jitter_buffer_ms: Option<f32>,
    pub audio_playout_delay_ms: Option<f32>,
    pub audio_playout_queue_ms: Option<f32>,
    pub audio_decode_ms: Option<f32>,
    pub audio_loss_pct: Option<f32>,
    // Audio xruns / queue drops / backend errors (cumulative counters)
    pub capture_overflow_events: u64,
    pub capture_dropped_samples: u64,
    pub mixer_overflow_events: u64,
    pub mixer_dropped_samples: u64,
    pub playout_overflow_events: u64,
    pub playout_dropped_samples: u64,
    pub playout_underrun_events: u64,
    pub audio_backend_errors: u64,
    pub actual_callback_ms: Option<f32>,
    // Video pipeline latencies (ms) + drops
    pub video_capture_ms: Option<f32>,
    pub video_encode_ms: Option<f32>,
    pub video_jitter_buffer_ms: Option<f32>,
    pub video_decode_ms: Option<f32>,
    pub video_render_ms: Option<f32>,
    pub video_dropped_frames: u64,
}

/// Events emitted asynchronously by [`MediaEngine`].
#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    Connected,
    Reconnecting,
    Disconnected {
        reason: String,
    },
    SpeakingChanged {
        user_id: Uuid,
        speaking: bool,
    },
    LocalMicLevel(f32),
    RemoteAudioLevel {
        user_id: Uuid,
        level: f32,
    },
    ConnectionQualityChanged {
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        transport: String,
        screen_codec: Option<String>,
        screen_hw_encoder: Option<bool>,
        screen_bitrate_kbps: Option<u32>,
        available_incoming_bitrate_kbps: Option<u32>,
    },
    PipelineTelemetry(CallPipelineTelemetry),
    AudioInputSwitched(Option<DeviceId>),
    AudioOutputSwitched(Option<DeviceId>),
    ScreenSourcesUpdated {
        video: Vec<ScreenSourceInfo>,
        audio: Vec<AudioAppSourceInfo>,
    },
    ScreenShareStarted {
        width: u32,
        height: u32,
        fps: u32,
        audio_active: bool,
    },
    ScreenShareUpdated {
        width: u32,
        height: u32,
        fps: u32,
        audio_active: bool,
    },
    ScreenShareStopped {
        reason: Option<String>,
    },
    ScreenAudioUnavailable {
        reason: String,
    },
    RemoteScreenShareChanged {
        user_id: Uuid,
        active: bool,
        width: u32,
        height: u32,
        fps: u32,
    },
    RemoteScreenAudioChanged {
        user_id: Uuid,
        active: bool,
    },
    RemoteTrackPublished {
        user_id: Uuid,
        source: RemoteTrackKind,
        track_sid: String,
        width: u32,
        height: u32,
        fps: u32,
    },
    RemoteTrackUnpublished {
        user_id: Uuid,
        source: RemoteTrackKind,
        track_sid: String,
    },
    ParticipantDisconnected {
        user_id: Uuid,
    },
    RoomDataReceived {
        sender_id: Uuid,
        topic: String,
        payload: Vec<u8>,
    },
    Error(String),
}

/// Logical video stream slot rendered by the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoSlot {
    LocalPreview,
    Remote(Uuid),
    LocalScreen,
    RemoteScreen(Uuid),
}

/// Color space matrix and range for raw planar YUV I420 video frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoColorSpace {
    #[default]
    Bt601Limited,
    Bt709Limited,
    Bt601Full,
    Bt709Full,
}

/// Planar YUV 4:2:0 (I420) video frame delivered to GPU YUV shaders without CPU RGBA conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YuvI420Frame {
    pub width: u32,
    pub height: u32,
    pub y: Arc<[u8]>,
    pub u: Arc<[u8]>,
    pub v: Arc<[u8]>,
    pub color_space: VideoColorSpace,
}

/// Video frame delivered to the UI without per-frame copies (RGBA or direct YUV I420).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiVideoFrame {
    pub slot: VideoSlot,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub premul_rgba: Arc<[u8]>,
    pub yuv_i420: Option<Arc<YuvI420Frame>>,
    pub rotation_deg: u16,
    pub mirror: bool,
}

/// Non-blocking sink invoked on the UI thread during [`MediaEngine::poll_video_frames`].
pub trait FrameSink {
    fn on_frame(&mut self, frame: &UiVideoFrame);
}

/// Platform-independent real-time media engine trait (implemented by `rudis-rtc`).
///
/// All methods take `&self` so callers can share `Arc<dyn MediaEngine>` across UI and async tasks.
pub trait MediaEngine: Send + Sync + 'static {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;
    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;
    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn start_mic_test_loopback(
        &self,
        input_device_id: Option<DeviceId>,
        _output_device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        self.start_mic_test(input_device_id)
    }
    fn stop_mic_test(&self) -> Result<(), MediaEngineError>;

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn stop_camera_preview(&self) -> Result<(), MediaEngineError>;

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>>;
    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>>;
    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>>;

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError>;
    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError>;
    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError>;
    fn set_input_gain(&self, _gain: f32) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_master_output_volume(&self, _gain: f32) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_ai_noise_suppression(&self, _enabled: bool) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError>;
    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError>;

    fn refresh_screen_sources(&self) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn start_screen_share(&self, _config: ScreenShareConfig) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn update_screen_share(
        &self,
        _resolution: ScreenResolution,
        _fps: ScreenFrameRate,
        _content_type: ScreenContentType,
        _audio_mode: ScreenAudioMode,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn stop_screen_share(&self) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_screen_share_volume(&self, _user_id: Uuid, _gain: f32) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn force_ptt_release(&self) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn set_network_profile(
        &self,
        _mode: EffectiveNetworkMode,
        _transport: NetworkTransportClass,
        _probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn set_remote_track_subscription(
        &self,
        _user_id: Uuid,
        _track_sid: &str,
        _subscribed: bool,
        _quality: Option<RemoteVideoQuality>,
        _disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn set_tile_screen_subscription(
        &self,
        _sub: Option<TileScreenSubscription>,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn send_room_data(
        &self,
        _topic: &str,
        _payload: Vec<u8>,
        _reliable: bool,
        _destination_identities: Vec<Uuid>,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn set_hw_h264_disabled(&self, _disabled: bool) -> Result<(), MediaEngineError> {
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent>;
    fn poll_video_frames(&self, sink: &mut dyn FrameSink);
}

/// File metadata returned by [`StateStorage::list_files`] for scoped LRU cache eviction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFileEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub modified_unix_ms: u64,
}

/// Platform-independent file and scoped cache storage trait.
///
/// Implementations in `rudis-desktop` route writes through `rudis-platform` atomic replacement.
pub trait StateStorage: Send + Sync + 'static {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError>;
    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError>;
    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError>;
    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError>;
    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError>;

    /// Resolves a relative storage path to a local filesystem path when backed by disk.
    fn resolve_path(&self, _rel_path: &str) -> Option<PathBuf> {
        None
    }

    /// Returns `true` if a file exists at `rel_path` without requiring callers to inspect bytes.
    fn exists_file(&self, rel_path: &str) -> bool {
        matches!(self.read_file(rel_path), Ok(Some(_)))
    }
}

/// Streaming partial-file storage for resumable downloads and uploads.
///
/// Implementations append chunks directly to `.part` files without rewriting
/// the whole file on each chunk, and persist final files and metadata atomically.
pub trait PartFileStorage: Send + Sync + std::fmt::Debug + 'static {
    /// Returns the current byte length of the partial file for `key`, or `0` if absent.
    fn file_len(&self, key: &str) -> Result<u64, StorageError>;
    /// Appends `chunk` to the partial file for `key` and returns the new total byte length.
    fn append_chunk(&self, key: &str, chunk: &[u8]) -> Result<u64, StorageError>;
    /// Truncates the partial file for `key` to `len` bytes.
    fn truncate(&self, key: &str, len: u64) -> Result<(), StorageError>;
    /// Reads up to `buf.len()` bytes starting at `offset` from the partial file for `key`.
    /// Returns `0` at EOF or when the partial file does not exist.
    fn read_chunk(&self, key: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError>;
    /// Atomically moves the partial file for `key` to `dest_rel_path` and clears sidecar metadata.
    fn commit_atomic(&self, key: &str, dest_rel_path: &str) -> Result<(), StorageError>;
    /// Removes the partial file and any sidecar metadata for `key`.
    fn delete_part(&self, key: &str) -> Result<(), StorageError>;
    /// Reads sidecar metadata bytes for `key`, if present.
    fn read_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError>;
    /// Atomically writes sidecar metadata bytes for `key`.
    fn write_meta(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError>;
    /// Removes all partial files and sidecar metadata (e.g. `.parts/` contents).
    ///
    /// Implementations should treat a missing or empty `.parts/` directory as a clean no-op.
    fn clear_all(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

/// Platform-independent secret storage trait (OS keyring / sealed secret in `rudis-desktop`).
pub trait SecretStore: Send + Sync + 'static {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError>;
    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError>;
    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError>;
}

/// Platform-independent desktop notification, ringtone, and unread badge sink.
pub trait NotificationSink: Send + Sync + 'static {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str);
    fn start_ringtone(&self, call_id: Uuid, caller_name: &str);
    fn stop_ringtone(&self);
    fn play_message_sound(&self);
    fn set_unread_badge(&self, count: u32);
    fn play_mute_sound(&self) {}
    fn play_unmute_sound(&self) {}
    fn play_deafen_sound(&self) {}
    fn play_undeafen_sound(&self) {}
    fn play_call_join_sound(&self) {}
    fn play_call_leave_sound(&self) {}
}

/// Platform-independent handle used by background tasks to wake the UI event loop.
pub trait UiWaker: Send + Sync + 'static {
    fn wake(&self);
}

/// Errors returned by [`UpdateInstaller`] and update HTTP operations.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CoreUpdateError {
    #[error("{0}")]
    Message(String),
}

impl CoreUpdateError {
    /// Creates a new [`CoreUpdateError`] with the given message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// Kind of staged update artifact downloaded for installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreStagedArtifactKind {
    ZipArchive,
    WindowsInstaller,
}

/// Writability and elevation status of the current application install target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreUpdateTargetAccess {
    Writable,
    ReadOnlyRequiresElevation { install_dir: PathBuf },
    Unsupported { reason: String },
}

/// Opaque platform-prepared update payload passed from `rudis-core` back to `rudis-desktop`.
#[derive(Clone)]
pub struct CorePreparedUpdate(pub Arc<dyn std::any::Any + Send + Sync>);

impl std::fmt::Debug for CorePreparedUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CorePreparedUpdate").finish_non_exhaustive()
    }
}

/// Platform-independent update staging and installation bridge implemented by `rudis-desktop`.
pub trait UpdateInstaller: Send + Sync + std::fmt::Debug + 'static {
    fn check_install_target(&self) -> CoreUpdateTargetAccess;
    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError>;
    fn prepare_update(
        &self,
        staged_archive: &Path,
        kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError>;
    fn take_last_update_error(&self) -> Option<String>;
    fn cleanup_stale_staging(&self);
    fn notify_restart_ready(&self, prepared: CorePreparedUpdate);
}

// ---------------------------------------------------------------------------
// Test & headless mocks
// ---------------------------------------------------------------------------

/// No-op [`UpdateInstaller`] suitable for tests and headless runtimes.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopUpdateInstaller;

impl UpdateInstaller for NoopUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        CoreUpdateTargetAccess::Unsupported {
            reason: "updates are not configured for this runtime".to_string(),
        }
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        Err(CoreUpdateError::new(
            "updates are not configured for this runtime",
        ))
    }

    fn prepare_update(
        &self,
        _staged_archive: &Path,
        _kind: CoreStagedArtifactKind,
        _version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        Err(CoreUpdateError::new(
            "updates are not configured for this runtime",
        ))
    }

    fn take_last_update_error(&self) -> Option<String> {
        None
    }

    fn cleanup_stale_staging(&self) {}

    fn notify_restart_ready(&self, _prepared: CorePreparedUpdate) {}
}

/// No-op [`NotificationSink`] suitable for headless and unit tests.
#[derive(Debug, Default)]
pub struct NoopNotificationSink;

impl NotificationSink for NoopNotificationSink {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}
    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
    fn stop_ringtone(&self) {}
    fn play_message_sound(&self) {}
    fn set_unread_badge(&self, _count: u32) {}
}

/// Counting [`UiWaker`] useful for asserting UI wakeups in tests.
#[derive(Debug, Default)]
pub struct CountingUiWaker {
    wakes: AtomicUsize,
}

impl CountingUiWaker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn wake_count(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }
}

impl UiWaker for CountingUiWaker {
    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

/// Recorded `MediaEngine::set_network_profile` call on [`MockMediaEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MockNetworkProfileCall {
    pub mode: EffectiveNetworkMode,
    pub transport: NetworkTransportClass,
    pub probe_pending: bool,
}

/// Recorded `MediaEngine::set_remote_track_subscription` call on [`MockMediaEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockTrackSubscriptionCall {
    pub user_id: Uuid,
    pub track_sid: String,
    pub subscribed: bool,
    pub quality: Option<RemoteVideoQuality>,
    pub disable_fec: bool,
}

/// Recorded `MediaEngine::send_room_data` call on [`MockMediaEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockRoomDataCall {
    pub topic: String,
    pub payload: Vec<u8>,
    pub reliable: bool,
    pub destination_identities: Vec<Uuid>,
}

#[derive(Debug)]
struct MockMediaState {
    audio_inputs: Vec<MediaDevice>,
    audio_outputs: Vec<MediaDevice>,
    cameras: Vec<MediaDevice>,
    selected_audio_input: Option<DeviceId>,
    selected_audio_output: Option<DeviceId>,
    mic_test_active: bool,
    mic_test_output_device: Option<DeviceId>,
    camera_preview_active: bool,
    active_room: Option<JoinParams>,
    refreshed_tokens: Vec<String>,
    leave_count: usize,
    muted: bool,
    deafened: bool,
    voice_mode: VoiceMode,
    input_gain: f32,
    master_output_volume: f32,
    ai_noise_suppression: bool,
    peer_volumes: HashMap<Uuid, f32>,
    camera_enabled: bool,
    selected_camera: Option<DeviceId>,
    frames: Vec<UiVideoFrame>,
    fail_join_error: Option<String>,
    fail_camera_error: Option<String>,
    network_profile_calls: Vec<MockNetworkProfileCall>,
    track_subscription_calls: Vec<MockTrackSubscriptionCall>,
    tile_screen_subscriptions: Vec<Option<TileScreenSubscription>>,
    room_data_calls: Vec<MockRoomDataCall>,
    hw_h264_disabled_calls: Vec<bool>,
    hw_h264_disabled: bool,
}

impl Default for MockMediaState {
    fn default() -> Self {
        Self {
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            cameras: Vec::new(),
            selected_audio_input: None,
            selected_audio_output: None,
            mic_test_active: false,
            mic_test_output_device: None,
            camera_preview_active: false,
            active_room: None,
            refreshed_tokens: Vec::new(),
            leave_count: 0,
            muted: false,
            deafened: false,
            voice_mode: VoiceMode::default(),
            input_gain: 1.0,
            master_output_volume: 1.0,
            ai_noise_suppression: true,
            peer_volumes: HashMap::new(),
            camera_enabled: false,
            selected_camera: None,
            frames: Vec::new(),
            fail_join_error: None,
            fail_camera_error: None,
            network_profile_calls: Vec::new(),
            track_subscription_calls: Vec::new(),
            tile_screen_subscriptions: Vec::new(),
            room_data_calls: Vec::new(),
            hw_h264_disabled_calls: Vec::new(),
            hw_h264_disabled: false,
        }
    }
}

/// Snapshot of recorded [`MockMediaEngine`] state for assertions in tests.
#[derive(Clone, Debug, PartialEq)]
pub struct MockMediaSnapshot {
    pub selected_audio_input: Option<DeviceId>,
    pub selected_audio_output: Option<DeviceId>,
    pub selected_camera: Option<DeviceId>,
    pub mic_test_active: bool,
    pub mic_test_output_device: Option<DeviceId>,
    pub camera_preview_active: bool,
    pub active_room: Option<JoinParams>,
    pub refreshed_tokens: Vec<String>,
    pub leave_count: usize,
    pub muted: bool,
    pub deafened: bool,
    pub voice_mode: VoiceMode,
    pub input_gain: f32,
    pub master_output_volume: f32,
    pub ai_noise_suppression: bool,
    pub peer_volumes: HashMap<Uuid, f32>,
    pub camera_enabled: bool,
    pub network_profile_calls: Vec<MockNetworkProfileCall>,
    pub track_subscription_calls: Vec<MockTrackSubscriptionCall>,
    pub tile_screen_subscriptions: Vec<Option<TileScreenSubscription>>,
    pub room_data_calls: Vec<MockRoomDataCall>,
    pub hw_h264_disabled_calls: Vec<bool>,
    pub hw_h264_disabled: bool,
}

/// In-memory [`MediaEngine`] implementation for unit, core, UI, and headless tests.
#[derive(Debug)]
pub struct MockMediaEngine {
    state: Mutex<MockMediaState>,
    events_tx: broadcast::Sender<MediaEvent>,
}

impl Default for MockMediaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MockMediaEngine {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            state: Mutex::new(MockMediaState::default()),
            events_tx,
        }
    }

    pub fn set_devices(
        &self,
        audio_inputs: Vec<MediaDevice>,
        audio_outputs: Vec<MediaDevice>,
        cameras: Vec<MediaDevice>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.audio_inputs = audio_inputs;
        st.audio_outputs = audio_outputs;
        st.cameras = cameras;
    }

    pub fn set_fail_join(&self, error: Option<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.fail_join_error = error;
    }

    pub fn set_fail_camera(&self, error: Option<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.fail_camera_error = error;
    }

    pub fn emit_event(&self, event: MediaEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn set_video_frames(&self, frames: Vec<UiVideoFrame>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.frames = frames;
    }

    pub fn clear_recorded_calls(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.network_profile_calls.clear();
        st.track_subscription_calls.clear();
        st.tile_screen_subscriptions.clear();
        st.room_data_calls.clear();
        st.hw_h264_disabled_calls.clear();
    }

    pub fn snapshot(&self) -> MockMediaSnapshot {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        MockMediaSnapshot {
            selected_audio_input: st.selected_audio_input.clone(),
            selected_audio_output: st.selected_audio_output.clone(),
            selected_camera: st.selected_camera.clone(),
            mic_test_active: st.mic_test_active,
            mic_test_output_device: st.mic_test_output_device.clone(),
            camera_preview_active: st.camera_preview_active,
            active_room: st.active_room.clone(),
            refreshed_tokens: st.refreshed_tokens.clone(),
            leave_count: st.leave_count,
            muted: st.muted,
            deafened: st.deafened,
            voice_mode: st.voice_mode,
            input_gain: st.input_gain,
            master_output_volume: st.master_output_volume,
            ai_noise_suppression: st.ai_noise_suppression,
            peer_volumes: st.peer_volumes.clone(),
            camera_enabled: st.camera_enabled,
            network_profile_calls: st.network_profile_calls.clone(),
            track_subscription_calls: st.track_subscription_calls.clone(),
            tile_screen_subscriptions: st.tile_screen_subscriptions.clone(),
            room_data_calls: st.room_data_calls.clone(),
            hw_h264_disabled_calls: st.hw_h264_disabled_calls.clone(),
            hw_h264_disabled: st.hw_h264_disabled,
        }
    }
}

impl MediaEngine for MockMediaEngine {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.audio_inputs.clone())
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.audio_outputs.clone())
    }

    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.cameras.clone())
    }

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.selected_audio_input = device_id;
        Ok(())
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.selected_audio_output = device_id;
        Ok(())
    }

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if device_id.is_some() {
            st.selected_audio_input = device_id;
        }
        st.mic_test_active = true;
        Ok(())
    }

    fn start_mic_test_loopback(
        &self,
        input_device_id: Option<DeviceId>,
        output_device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if input_device_id.is_some() {
            st.selected_audio_input = input_device_id;
        }
        st.mic_test_output_device = output_device_id;
        st.mic_test_active = true;
        Ok(())
    }

    fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.mic_test_active = false;
        Ok(())
    }

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if device_id.is_some() {
            st.selected_camera = device_id;
        }
        st.camera_preview_active = true;
        Ok(())
    }

    fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.camera_preview_active = false;
        Ok(())
    }

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = &st.fail_join_error {
                return Err(MediaEngineError::OperationFailed(err.clone()));
            }
            st.camera_enabled = params.with_video;
            st.selected_audio_input = params.audio_in.clone();
            st.selected_audio_output = params.audio_out.clone();
            st.selected_camera = params.camera.clone();
            st.ai_noise_suppression = params.ai_noise_suppression;
            st.active_room = Some(params);
            drop(st);
            let _ = self.events_tx.send(MediaEvent::Connected);
            Ok(())
        })
    }

    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_room.is_none() {
                return Err(MediaEngineError::NotInRoom);
            }
            st.refreshed_tokens.push(token);
            Ok(())
        })
    }

    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_room = None;
            st.camera_enabled = false;
            st.leave_count = st.leave_count.saturating_add(1);
            drop(st);
            let _ = self.events_tx.send(MediaEvent::Disconnected {
                reason: "local_leave".to_string(),
            });
            Ok(())
        })
    }

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.muted = muted;
        Ok(())
    }

    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.deafened = deafened;
        if deafened {
            st.muted = true;
        }
        Ok(())
    }

    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.voice_mode = mode;
        Ok(())
    }

    fn set_input_gain(&self, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "input gain must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.input_gain = gain;
        Ok(())
    }

    fn set_master_output_volume(&self, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "master output volume must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.master_output_volume = gain;
        Ok(())
    }

    fn set_ai_noise_suppression(&self, enabled: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ai_noise_suppression = enabled;
        Ok(())
    }

    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "peer volume gain must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.peer_volumes.insert(user_id, gain);
        Ok(())
    }

    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if enabled && let Some(err) = &st.fail_camera_error {
            return Err(MediaEngineError::OperationFailed(err.clone()));
        }
        st.camera_enabled = enabled;
        if device_id.is_some() {
            st.selected_camera = device_id;
        }
        Ok(())
    }

    fn set_network_profile(
        &self,
        mode: EffectiveNetworkMode,
        transport: NetworkTransportClass,
        probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.network_profile_calls.push(MockNetworkProfileCall {
            mode,
            transport,
            probe_pending,
        });
        Ok(())
    }

    fn set_remote_track_subscription(
        &self,
        user_id: Uuid,
        track_sid: &str,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.track_subscription_calls.push(MockTrackSubscriptionCall {
            user_id,
            track_sid: track_sid.to_string(),
            subscribed,
            quality,
            disable_fec,
        });
        Ok(())
    }

    fn set_tile_screen_subscription(
        &self,
        sub: Option<TileScreenSubscription>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tile_screen_subscriptions.push(sub);
        Ok(())
    }

    fn send_room_data(
        &self,
        topic: &str,
        payload: Vec<u8>,
        reliable: bool,
        destination_identities: Vec<Uuid>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.room_data_calls.push(MockRoomDataCall {
            topic: topic.to_string(),
            payload,
            reliable,
            destination_identities,
        });
        Ok(())
    }

    fn set_hw_h264_disabled(&self, disabled: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hw_h264_disabled = disabled;
        st.hw_h264_disabled_calls.push(disabled);
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
        self.events_tx.subscribe()
    }

    fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        let frames = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.frames.clone()
        };
        for frame in &frames {
            sink.on_frame(frame);
        }
    }
}

#[derive(Clone, Debug)]
struct InMemoryBlob {
    bytes: Vec<u8>,
    modified_unix_ms: u64,
}

fn normalize_rel_path(path: &str, allow_empty: bool) -> Result<String, StorageError> {
    if path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return Err(StorageError::InvalidPath(path.to_string()));
    }
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(StorageError::InvalidPath("empty path".to_string()));
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StorageError::InvalidPath(path.to_string()));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

/// In-memory [`StateStorage`] implementation for tests.
#[derive(Debug, Default)]
pub struct InMemoryStorage {
    files: Mutex<BTreeMap<String, InMemoryBlob>>,
    clock_ms: AtomicU64,
}

impl InMemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StateStorage for InMemoryStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        Ok(files.get(&key).map(|blob| blob.bytes.clone()))
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let ts = self.clock_ms.fetch_add(1, Ordering::SeqCst) + 1;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.insert(
            key,
            InMemoryBlob {
                bytes: bytes.to_vec(),
                modified_unix_ms: ts,
            },
        );
        Ok(())
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.remove(&key);
        Ok(())
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let dir = normalize_rel_path(rel_dir, true)?;
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (path, blob) in files.iter() {
            if prefix.is_empty() || path.starts_with(&prefix) {
                out.push(StoredFileEntry {
                    rel_path: path.clone(),
                    size_bytes: blob.bytes.len() as u64,
                    modified_unix_ms: blob.modified_unix_ms,
                });
            }
        }
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let dir = normalize_rel_path(rel_dir, true)?;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if dir.is_empty() {
            files.clear();
            return Ok(());
        }
        let prefix = format!("{dir}/");
        files.retain(|path, _| path != &dir && !path.starts_with(&prefix));
        Ok(())
    }
}

/// In-memory [`SecretStore`] implementation for tests, with optional unavailability simulation.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    secrets: Mutex<HashMap<String, Vec<u8>>>,
    unavailable: AtomicBool,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    fn check_available(&self) -> Result<(), SecretStoreError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(SecretStoreError::Unavailable(
                "mock secret store disabled".to_string(),
            ));
        }
        Ok(())
    }
}

impl SecretStore for InMemorySecretStore {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError> {
        self.check_available()?;
        let mut map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key.to_string(), bytes.to_vec());
        Ok(())
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        self.check_available()?;
        let map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.get(key).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
        self.check_available()?;
        let mut map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
        Ok(())
    }
}

fn validate_part_key(key: &str) -> Result<String, StorageError> {
    if key.is_empty()
        || key == "."
        || key == ".."
        || key.contains('/')
        || key.contains('\\')
        || key.contains('\0')
        || key.contains(':')
        || key.chars().any(char::is_control)
    {
        return Err(StorageError::InvalidPath(key.to_string()));
    }
    Ok(key.to_string())
}

/// In-memory [`PartFileStorage`] implementation for tests and default runtime configuration.
#[derive(Debug, Default)]
pub struct MemoryPartFileStorage {
    parts: Mutex<BTreeMap<String, Vec<u8>>>,
    metas: Mutex<BTreeMap<String, Vec<u8>>>,
    committed: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemoryPartFileStorage {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads bytes committed via [`PartFileStorage::commit_atomic`] at `dest_rel_path`.
    #[must_use]
    pub fn read_committed(&self, dest_rel_path: &str) -> Option<Vec<u8>> {
        let key = normalize_rel_path(dest_rel_path, false).ok()?;
        let map = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).cloned()
    }
}

impl PartFileStorage for MemoryPartFileStorage {
    fn file_len(&self, key: &str) -> Result<u64, StorageError> {
        let k = validate_part_key(key)?;
        let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        Ok(parts.get(&k).map_or(0, |b| b.len() as u64))
    }

    fn append_chunk(&self, key: &str, chunk: &[u8]) -> Result<u64, StorageError> {
        let k = validate_part_key(key)?;
        let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = parts.entry(k).or_default();
        entry.extend_from_slice(chunk);
        Ok(entry.len() as u64)
    }

    fn truncate(&self, key: &str, len: u64) -> Result<(), StorageError> {
        let k = validate_part_key(key)?;
        let target = usize::try_from(len)
            .map_err(|_| StorageError::Io("truncate length overflows usize".to_string()))?;
        let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = parts.get_mut(&k) {
            buf.truncate(target);
        } else if target > 0 {
            parts.insert(k, vec![0u8; target]);
        }
        Ok(())
    }

    fn read_chunk(&self, key: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let k = validate_part_key(key)?;
        let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        let Some(data) = parts.get(&k) else {
            return Ok(0);
        };
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= data.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }

    fn commit_atomic(&self, key: &str, dest_rel_path: &str) -> Result<(), StorageError> {
        let k = validate_part_key(key)?;
        let dest = normalize_rel_path(dest_rel_path, false)?;
        let bytes = {
            let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
            parts
                .remove(&k)
                .ok_or_else(|| StorageError::Io(format!("part file not found: {k}")))?
        };
        {
            let mut metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
            metas.remove(&k);
        }
        let mut committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        committed.insert(dest, bytes);
        Ok(())
    }

    fn delete_part(&self, key: &str) -> Result<(), StorageError> {
        let k = validate_part_key(key)?;
        {
            let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
            parts.remove(&k);
        }
        {
            let mut metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
            metas.remove(&k);
        }
        Ok(())
    }

    fn read_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let k = validate_part_key(key)?;
        let metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
        Ok(metas.get(&k).cloned())
    }

    fn write_meta(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let k = validate_part_key(key)?;
        let mut metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
        metas.insert(k, bytes.to_vec());
        Ok(())
    }

    fn clear_all(&self) -> Result<(), StorageError> {
        {
            let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
            parts.clear();
        }
        {
            let mut metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
            metas.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod part_storage_tests {
    use super::*;

    #[test]
    fn part_file_storage_append_truncate_and_atomic_commit() {
        let storage = MemoryPartFileStorage::new();
        let key = "att-123";
        assert_eq!(storage.file_len(key).unwrap(), 0);
        assert_eq!(storage.read_meta(key).unwrap(), None);

        storage.write_meta(key, br#"{"etag":"abc"}"#).unwrap();
        assert_eq!(
            storage.read_meta(key).unwrap().as_deref(),
            Some(br#"{"etag":"abc"}"#.as_slice())
        );

        assert_eq!(storage.append_chunk(key, b"hello ").unwrap(), 6);
        assert_eq!(storage.append_chunk(key, b"world!").unwrap(), 12);
        assert_eq!(storage.file_len(key).unwrap(), 12);

        let mut buf = [0u8; 5];
        assert_eq!(storage.read_chunk(key, 6, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"world");

        storage.truncate(key, 5).unwrap();
        assert_eq!(storage.file_len(key).unwrap(), 5);
        storage.append_chunk(key, b"-rudis").unwrap();

        storage
            .commit_atomic(key, "cache/attachments/att-123.bin")
            .unwrap();
        assert_eq!(storage.file_len(key).unwrap(), 0);
        assert_eq!(storage.read_meta(key).unwrap(), None);
        assert_eq!(
            storage.read_committed("cache/attachments/att-123.bin"),
            Some(b"hello-rudis".to_vec())
        );

        // Invalid keys / traversal paths must be rejected.
        assert!(storage.append_chunk("../escape", b"x").is_err());
        assert!(storage.commit_atomic(key, "../escape").is_err());
    }

    #[test]
    fn part_file_storage_clear_all_removes_parts_and_metas_and_handles_empty() {
        let storage = MemoryPartFileStorage::new();
        storage.clear_all().unwrap();

        storage.append_chunk("att-1", b"partial-1").unwrap();
        storage.write_meta("att-1", br#"{"etag":"e1"}"#).unwrap();
        storage.append_chunk("att-2", b"partial-2").unwrap();
        storage.write_meta("att-2", br#"{"etag":"e2"}"#).unwrap();
        storage.append_chunk("att-committed", b"final").unwrap();
        storage
            .commit_atomic("att-committed", "cache/attachments/att-committed.bin")
            .unwrap();

        storage.clear_all().unwrap();

        assert_eq!(storage.file_len("att-1").unwrap(), 0);
        assert_eq!(storage.read_meta("att-1").unwrap(), None);
        assert_eq!(storage.file_len("att-2").unwrap(), 0);
        assert_eq!(storage.read_meta("att-2").unwrap(), None);
        assert_eq!(
            storage.read_committed("cache/attachments/att-committed.bin"),
            Some(b"final".to_vec())
        );

        storage.clear_all().unwrap();
    }
}
