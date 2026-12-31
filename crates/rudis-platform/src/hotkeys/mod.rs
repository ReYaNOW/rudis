//! Platform-level global hotkey types, modifier/chord matcher, and backend trait.
//!
//! All types in this module are self-contained mirrors of `rudis-core`'s hotkey POD types so
//! `rudis-platform` compiles and tests independently without depending on `rudis-core`.

pub mod headless;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod linux;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod macos;
pub mod matcher;
#[cfg(any(target_os = "windows", test))]
pub(crate) mod windows;

pub use headless::HeadlessHotkeyBackend;
pub use matcher::{HotkeyMatcher, ModifierKey};

use crate::window_host::WindowHost;

/// Voice action triggered by a global hotkey binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformHotkeyAction {
    PushToTalk,
    ToggleMute,
    ToggleDeafen,
}

/// Platform-independent keyboard modifier bitset (left/right unified).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PlatformModifierSet {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl PlatformModifierSet {
    /// Returns `true` when no modifier keys are active.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.super_key
    }

    /// Returns `true` when every modifier active in `self` is also active in `other`.
    #[must_use]
    pub const fn is_subset_of(self, other: Self) -> bool {
        (!self.ctrl || other.ctrl)
            && (!self.alt || other.alt)
            && (!self.shift || other.shift)
            && (!self.super_key || other.super_key)
    }
}

/// Closed set of physical W3C keyboard keys and side mouse buttons supported for global hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformHotkeyKey {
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

/// Key + optional modifier chord bound to a global hotkey action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlatformHotkeyBinding {
    pub key: PlatformHotkeyKey,
    pub modifiers: PlatformModifierSet,
}

/// Active global hotkey bindings configured on a backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformHotkeysConfig {
    pub push_to_talk: Option<PlatformHotkeyBinding>,
    pub toggle_mute: Option<PlatformHotkeyBinding>,
    pub toggle_deafen: Option<PlatformHotkeyBinding>,
}

impl PlatformHotkeysConfig {
    /// Returns the list of actions that currently have a binding configured.
    #[must_use]
    pub fn bound_actions(&self) -> Vec<PlatformHotkeyAction> {
        let mut actions = Vec::with_capacity(3);
        if self.push_to_talk.is_some() {
            actions.push(PlatformHotkeyAction::PushToTalk);
        }
        if self.toggle_mute.is_some() {
            actions.push(PlatformHotkeyAction::ToggleMute);
        }
        if self.toggle_deafen.is_some() {
            actions.push(PlatformHotkeyAction::ToggleDeafen);
        }
        actions
    }
}

/// Runtime status of an OS global hotkey backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PlatformHotkeyBackendStatus {
    Active {
        backend: String,
        bound_actions: Vec<PlatformHotkeyAction>,
    },
    WaylandPortal {
        bound_actions: Vec<PlatformHotkeyAction>,
        needs_configuration: bool,
    },
    PermissionRequired {
        reason: String,
    },
    #[default]
    Unavailable,
}

impl PlatformHotkeyBackendStatus {
    /// Returns `true` when `action` is currently handled by the global hotkey backend.
    #[must_use]
    pub fn handles_action(&self, action: PlatformHotkeyAction) -> bool {
        match self {
            Self::Active { bound_actions, .. } | Self::WaylandPortal { bound_actions, .. } => {
                bound_actions.contains(&action)
            }
            Self::PermissionRequired { .. } | Self::Unavailable => false,
        }
    }
}

/// Event emitted by a [`GlobalHotkeyBackend`] or [`HotkeyMatcher`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformHotkeyEvent {
    Pressed(PlatformHotkeyAction),
    Released(PlatformHotkeyAction),
    StatusChanged(PlatformHotkeyBackendStatus),
    ForcePttRelease,
}

/// Cross-platform interface for OS-level global hotkey listeners.
pub trait GlobalHotkeyBackend: Send + Sync {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig);
    fn set_paused(&mut self, paused: bool);
    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent>;
    fn configure_shortcuts(&mut self, window: Option<&WindowHost>);
    fn request_permission(&mut self);
    fn status(&self) -> PlatformHotkeyBackendStatus;
}

/// Fallback backend used when the OS hotkey subsystem is unavailable.
#[derive(Debug, Default)]
pub(crate) struct UnavailableHotkeyBackend;

impl GlobalHotkeyBackend for UnavailableHotkeyBackend {
    fn update_config(&mut self, _cfg: PlatformHotkeysConfig) {}

    fn set_paused(&mut self, _paused: bool) {}

    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent> {
        Vec::new()
    }

    fn configure_shortcuts(&mut self, _window: Option<&WindowHost>) {}

    fn request_permission(&mut self) {}

    fn status(&self) -> PlatformHotkeyBackendStatus {
        PlatformHotkeyBackendStatus::Unavailable
    }
}

/// Creates the platform-appropriate global hotkey backend initialized with `config`.
///
/// When headless mode is active (`crate::is_headless()`), returns a [`HeadlessHotkeyBackend`].
/// Otherwise selects the native OS backend and degrades cleanly to
/// [`PlatformHotkeyBackendStatus::Unavailable`] if the display server, portal, or OS hook
/// subsystem cannot be initialized.
#[must_use]
pub fn create_global_hotkey_backend(config: PlatformHotkeysConfig) -> Box<dyn GlobalHotkeyBackend> {
    if crate::is_headless() {
        return Box::new(HeadlessHotkeyBackend::new(config));
    }

    #[cfg(target_os = "linux")]
    {
        linux::create_backend(config)
    }
    #[cfg(target_os = "windows")]
    {
        windows::create_backend(config)
    }
    #[cfg(target_os = "macos")]
    {
        macos::create_backend(config)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = config;
        Box::new(UnavailableHotkeyBackend)
    }
}
