//! Bridge between `rudis-platform`'s OS global hotkey backend, `winit` physical keys,
//! and `rudis-core`'s canonical hotkey/command types.

use std::time::{Duration, Instant};

use rudis_core::traits::{
    GlobalHotkeyAction, GlobalHotkeyBackendStatus, GlobalHotkeysConfig, HotkeyBinding, HotkeyKey,
    ModifierSet,
};
use rudis_core::ui_contract::CoreCommand;
use rudis_platform::WindowHost;
use rudis_platform::hotkeys::{
    GlobalHotkeyBackend, PlatformHotkeyAction, PlatformHotkeyBackendStatus, PlatformHotkeyBinding,
    PlatformHotkeyEvent, PlatformHotkeyKey, PlatformHotkeysConfig, PlatformModifierSet,
    create_global_hotkey_backend,
};
use rudis_ui::settings_hotkeys_tab::is_printable_or_space_key;
use rudis_ui::{KeyCode as UiKeyCode, Modifiers};
use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode as WinitPhysicalKey, ModifiersState, NamedKey, PhysicalKey};

pub const DEFAULT_UI_ZOOM: f32 = 1.07;
pub const MIN_UI_ZOOM: f32 = 0.85;
pub const MAX_UI_ZOOM: f32 = 1.50;
pub const UI_ZOOM_STEP: f32 = 0.05;

const ACTIVE_CALL_HOTKEY_POLL_INTERVAL: Duration = Duration::from_millis(16);
const IDLE_TOGGLE_HOTKEY_POLL_INTERVAL: Duration = Duration::from_millis(32);
const WAYLAND_PORTAL_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// UI zoom keyboard shortcut action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiZoomAction {
    ZoomIn,
    ZoomOut,
    Reset,
}

/// Converts `winit` modifier flags into `rudis-ui` [`Modifiers`].
#[must_use]
pub fn translate_modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        meta: state.super_key(),
    }
}

/// Converts a `winit` [`KeyEvent`] into a `rudis-ui` [`UiKeyCode`].
#[must_use]
pub fn translate_key(event: &KeyEvent) -> Option<UiKeyCode> {
    if let Key::Named(named) = &event.logical_key {
        let mapped = match named {
            NamedKey::Enter => Some(UiKeyCode::Enter),
            NamedKey::Backspace => Some(UiKeyCode::Backspace),
            NamedKey::Delete => Some(UiKeyCode::Delete),
            NamedKey::Tab => Some(UiKeyCode::Tab),
            NamedKey::Escape => Some(UiKeyCode::Escape),
            NamedKey::ArrowLeft => Some(UiKeyCode::Left),
            NamedKey::ArrowRight => Some(UiKeyCode::Right),
            NamedKey::ArrowUp => Some(UiKeyCode::Up),
            NamedKey::ArrowDown => Some(UiKeyCode::Down),
            NamedKey::Home => Some(UiKeyCode::Home),
            NamedKey::End => Some(UiKeyCode::End),
            NamedKey::Space => Some(UiKeyCode::Space),
            NamedKey::F1 => Some(UiKeyCode::F1),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }

    if let PhysicalKey::Code(code) = event.physical_key {
        return Some(match code {
            WinitPhysicalKey::Enter | WinitPhysicalKey::NumpadEnter => UiKeyCode::Enter,
            WinitPhysicalKey::Backspace => UiKeyCode::Backspace,
            WinitPhysicalKey::Delete => UiKeyCode::Delete,
            WinitPhysicalKey::Tab => UiKeyCode::Tab,
            WinitPhysicalKey::Escape => UiKeyCode::Escape,
            WinitPhysicalKey::ArrowLeft => UiKeyCode::Left,
            WinitPhysicalKey::ArrowRight => UiKeyCode::Right,
            WinitPhysicalKey::ArrowUp => UiKeyCode::Up,
            WinitPhysicalKey::ArrowDown => UiKeyCode::Down,
            WinitPhysicalKey::Home => UiKeyCode::Home,
            WinitPhysicalKey::End => UiKeyCode::End,
            WinitPhysicalKey::KeyA => UiKeyCode::A,
            WinitPhysicalKey::KeyC => UiKeyCode::C,
            WinitPhysicalKey::KeyM => UiKeyCode::M,
            WinitPhysicalKey::KeyV => UiKeyCode::V,
            WinitPhysicalKey::KeyX => UiKeyCode::X,
            WinitPhysicalKey::Space => UiKeyCode::Space,
            WinitPhysicalKey::F1 => UiKeyCode::F1,
            other => UiKeyCode::Other(other as u32),
        });
    }

    if let Key::Character(text) = &event.logical_key {
        let mut chars = text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return match ch.to_ascii_lowercase() {
                'a' => Some(UiKeyCode::A),
                'c' => Some(UiKeyCode::C),
                'm' => Some(UiKeyCode::M),
                'v' => Some(UiKeyCode::V),
                'x' => Some(UiKeyCode::X),
                ' ' => Some(UiKeyCode::Space),
                _ => None,
            };
        }
    }

    None
}

/// Detects `Ctrl/Cmd + (=, -, 0)` UI zoom shortcuts.
#[must_use]
pub fn detect_ui_zoom_shortcut(event: &KeyEvent, modifiers: Modifiers) -> Option<UiZoomAction> {
    if !(modifiers.ctrl || modifiers.meta) || modifiers.alt {
        return None;
    }
    if let PhysicalKey::Code(code) = event.physical_key {
        match code {
            WinitPhysicalKey::Equal | WinitPhysicalKey::NumpadAdd => {
                return Some(UiZoomAction::ZoomIn);
            }
            WinitPhysicalKey::Minus | WinitPhysicalKey::NumpadSubtract => {
                return Some(UiZoomAction::ZoomOut);
            }
            WinitPhysicalKey::Digit0 | WinitPhysicalKey::Numpad0 => {
                return Some(UiZoomAction::Reset);
            }
            _ => {}
        }
    }
    if let Key::Character(text) = &event.logical_key {
        match text.as_str() {
            "=" | "+" => return Some(UiZoomAction::ZoomIn),
            "-" | "_" => return Some(UiZoomAction::ZoomOut),
            "0" => return Some(UiZoomAction::Reset),
            _ => {}
        }
    }
    None
}

/// Applies a zoom step clamped to `[MIN_UI_ZOOM, MAX_UI_ZOOM]`.
#[must_use]
pub fn apply_zoom_step(current: f32, action: UiZoomAction) -> f32 {
    match action {
        UiZoomAction::Reset => DEFAULT_UI_ZOOM.clamp(MIN_UI_ZOOM, MAX_UI_ZOOM),
        UiZoomAction::ZoomIn => {
            (((current + UI_ZOOM_STEP) * 100.0).round() / 100.0).clamp(MIN_UI_ZOOM, MAX_UI_ZOOM)
        }
        UiZoomAction::ZoomOut => {
            (((current - UI_ZOOM_STEP) * 100.0).round() / 100.0).clamp(MIN_UI_ZOOM, MAX_UI_ZOOM)
        }
    }
}

/// Extracts printable non-control text from a `winit` key event when modifiers permit typing.
#[must_use]
pub fn extract_printable_text(event: &KeyEvent, raw_modifiers: ModifiersState) -> Option<String> {
    if !rudis_platform::text_input_modifiers_allowed(raw_modifiers) {
        return None;
    }
    let text = event.text.as_deref()?;
    let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    }
}

/// Converts a `rudis-core` [`GlobalHotkeyAction`] into [`PlatformHotkeyAction`].
#[cfg(test)]
#[must_use]
pub const fn to_platform_action(action: GlobalHotkeyAction) -> PlatformHotkeyAction {
    match action {
        GlobalHotkeyAction::PushToTalk => PlatformHotkeyAction::PushToTalk,
        GlobalHotkeyAction::ToggleMute => PlatformHotkeyAction::ToggleMute,
        GlobalHotkeyAction::ToggleDeafen => PlatformHotkeyAction::ToggleDeafen,
    }
}

/// Converts a [`PlatformHotkeyAction`] into `rudis-core` [`GlobalHotkeyAction`].
#[must_use]
pub const fn from_platform_action(action: PlatformHotkeyAction) -> GlobalHotkeyAction {
    match action {
        PlatformHotkeyAction::PushToTalk => GlobalHotkeyAction::PushToTalk,
        PlatformHotkeyAction::ToggleMute => GlobalHotkeyAction::ToggleMute,
        PlatformHotkeyAction::ToggleDeafen => GlobalHotkeyAction::ToggleDeafen,
    }
}

/// Converts a `rudis-core` [`ModifierSet`] into [`PlatformModifierSet`].
#[must_use]
pub const fn to_platform_modifiers(modifiers: ModifierSet) -> PlatformModifierSet {
    PlatformModifierSet {
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
        super_key: modifiers.super_key,
    }
}

/// Converts a [`PlatformModifierSet`] into `rudis-core` [`ModifierSet`].
#[cfg(test)]
#[must_use]
pub const fn from_platform_modifiers(modifiers: PlatformModifierSet) -> ModifierSet {
    ModifierSet {
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
        super_key: modifiers.super_key,
    }
}

macro_rules! for_each_keyboard_hotkey_key {
    ($mac:ident) => {
        $mac! {
            KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN,
            KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ, Digit0, Digit1,
            Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, F1, F2, F3, F4, F5, F6,
            F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24,
            Space, Tab, Backquote, Minus, Equal, BracketLeft, BracketRight, Backslash, Semicolon,
            Quote, Comma, Period, Slash, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Insert, Delete,
            Home, End, PageUp, PageDown, Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5,
            Numpad6, Numpad7, Numpad8, Numpad9, CapsLock, Pause
        }
    };
}

macro_rules! impl_platform_key_conversions {
    ($($variant:ident),+ $(,)?) => {
        /// Converts a `rudis-core` [`HotkeyKey`] into [`PlatformHotkeyKey`].
        #[must_use]
        pub const fn to_platform_key(key: HotkeyKey) -> PlatformHotkeyKey {
            match key {
                $(HotkeyKey::$variant => PlatformHotkeyKey::$variant,)+
                HotkeyKey::Mouse4 => PlatformHotkeyKey::Mouse4,
                HotkeyKey::Mouse5 => PlatformHotkeyKey::Mouse5,
            }
        }

        /// Converts a [`PlatformHotkeyKey`] into `rudis-core` [`HotkeyKey`].
        #[cfg(test)]
        #[must_use]
        pub const fn from_platform_key(key: PlatformHotkeyKey) -> HotkeyKey {
            match key {
                $(PlatformHotkeyKey::$variant => HotkeyKey::$variant,)+
                PlatformHotkeyKey::Mouse4 => HotkeyKey::Mouse4,
                PlatformHotkeyKey::Mouse5 => HotkeyKey::Mouse5,
            }
        }

        /// Maps a `winit` [`PhysicalKey`] to a canonical [`HotkeyKey`], returning `None` for
        /// unidentified or non-bindable keys (modifiers, Escape, Enter, etc.).
        #[must_use]
        pub const fn winit_physical_key_to_hotkey_key(physical: PhysicalKey) -> Option<HotkeyKey> {
            let PhysicalKey::Code(code) = physical else {
                return None;
            };
            let key = match code {
                $(WinitPhysicalKey::$variant => HotkeyKey::$variant,)+
                _ => return None,
            };
            Some(key)
        }

        /// Maps a canonical [`HotkeyKey`] back to a `winit` [`PhysicalKey`], returning `None`
        /// for side mouse buttons (`Mouse4`/`Mouse5`).
        #[cfg(test)]
        #[must_use]
        pub const fn hotkey_key_to_winit_physical_key(key: HotkeyKey) -> Option<PhysicalKey> {
            let code = match key {
                $(HotkeyKey::$variant => WinitPhysicalKey::$variant,)+
                HotkeyKey::Mouse4 | HotkeyKey::Mouse5 => return None,
            };
            Some(PhysicalKey::Code(code))
        }
    };
}

for_each_keyboard_hotkey_key!(impl_platform_key_conversions);

/// Converts a `rudis-core` [`HotkeyBinding`] into [`PlatformHotkeyBinding`].
#[must_use]
pub const fn to_platform_binding(binding: &HotkeyBinding) -> PlatformHotkeyBinding {
    PlatformHotkeyBinding {
        key: to_platform_key(binding.key),
        modifiers: to_platform_modifiers(binding.modifiers),
    }
}

/// Converts a [`PlatformHotkeyBinding`] into `rudis-core` [`HotkeyBinding`].
#[cfg(test)]
#[must_use]
pub const fn from_platform_binding(binding: PlatformHotkeyBinding) -> HotkeyBinding {
    HotkeyBinding {
        key: from_platform_key(binding.key),
        modifiers: from_platform_modifiers(binding.modifiers),
    }
}

/// Converts a `rudis-core` [`GlobalHotkeysConfig`] into [`PlatformHotkeysConfig`].
#[must_use]
pub fn to_platform_config(config: &GlobalHotkeysConfig) -> PlatformHotkeysConfig {
    PlatformHotkeysConfig {
        push_to_talk: config.push_to_talk.as_ref().map(to_platform_binding),
        toggle_mute: config.toggle_mute.as_ref().map(to_platform_binding),
        toggle_deafen: config.toggle_deafen.as_ref().map(to_platform_binding),
    }
}

/// Converts a [`PlatformHotkeysConfig`] into `rudis-core` [`GlobalHotkeysConfig`].
#[cfg(test)]
#[must_use]
pub fn from_platform_config(config: &PlatformHotkeysConfig) -> GlobalHotkeysConfig {
    GlobalHotkeysConfig {
        push_to_talk: config.push_to_talk.map(from_platform_binding),
        toggle_mute: config.toggle_mute.map(from_platform_binding),
        toggle_deafen: config.toggle_deafen.map(from_platform_binding),
    }
}

/// Converts a [`PlatformHotkeyBackendStatus`] into `rudis-core` [`GlobalHotkeyBackendStatus`].
#[must_use]
pub fn from_platform_status(status: PlatformHotkeyBackendStatus) -> GlobalHotkeyBackendStatus {
    match status {
        PlatformHotkeyBackendStatus::Active {
            backend,
            bound_actions,
        } => GlobalHotkeyBackendStatus::Active {
            backend,
            bound_actions: bound_actions
                .into_iter()
                .map(from_platform_action)
                .collect(),
        },
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions,
            needs_configuration,
        } => GlobalHotkeyBackendStatus::WaylandPortal {
            bound_actions: bound_actions
                .into_iter()
                .map(from_platform_action)
                .collect(),
            needs_configuration,
        },
        PlatformHotkeyBackendStatus::PermissionRequired { reason } => {
            GlobalHotkeyBackendStatus::PermissionRequired { reason }
        }
        PlatformHotkeyBackendStatus::Unavailable => GlobalHotkeyBackendStatus::Unavailable,
    }
}

/// Converts a `rudis-core` [`GlobalHotkeyBackendStatus`] into [`PlatformHotkeyBackendStatus`].
#[cfg(test)]
#[must_use]
pub fn to_platform_status(status: GlobalHotkeyBackendStatus) -> PlatformHotkeyBackendStatus {
    match status {
        GlobalHotkeyBackendStatus::Active {
            backend,
            bound_actions,
        } => PlatformHotkeyBackendStatus::Active {
            backend,
            bound_actions: bound_actions.into_iter().map(to_platform_action).collect(),
        },
        GlobalHotkeyBackendStatus::WaylandPortal {
            bound_actions,
            needs_configuration,
        } => PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: bound_actions.into_iter().map(to_platform_action).collect(),
            needs_configuration,
        },
        GlobalHotkeyBackendStatus::PermissionRequired { reason } => {
            PlatformHotkeyBackendStatus::PermissionRequired { reason }
        }
        GlobalHotkeyBackendStatus::Unavailable => PlatformHotkeyBackendStatus::Unavailable,
    }
}

/// Returns `true` when pressing `action` should be suppressed because a Rudis text input
/// has focus and the binding is an unmodified printable key or `Space`.
#[must_use]
fn should_suppress_pressed_in_text_input(
    action: PlatformHotkeyAction,
    config: &GlobalHotkeysConfig,
    text_input_focused: bool,
) -> bool {
    if !text_input_focused {
        return false;
    }
    let binding = match action {
        PlatformHotkeyAction::PushToTalk => config.push_to_talk.as_ref(),
        PlatformHotkeyAction::ToggleMute => config.toggle_mute.as_ref(),
        PlatformHotkeyAction::ToggleDeafen => config.toggle_deafen.as_ref(),
    };
    binding.is_some_and(|b| b.modifiers.is_empty() && is_printable_or_space_key(b.key))
}

/// Translates a [`PlatformHotkeyEvent`] into a [`CoreCommand`].
///
/// - `StatusChanged` and `ForcePttRelease` are always delivered regardless of pause/text focus.
/// - `Released(PushToTalk)` is always delivered to prevent stuck PTT (Review Focus F4).
/// - `Pressed(_)` is dropped while `paused` (hotkey capture) or when `text_input_focused` and
///   the action is bound to an unmodified printable key / `Space`.
/// - `ToggleMute` / `ToggleDeafen` toggle from the latest `(muted, deafened)` snapshot state
///   without triggering any duplicate desktop-side sound playback.
#[must_use]
pub fn translate_hotkey_event(
    event: PlatformHotkeyEvent,
    config: &GlobalHotkeysConfig,
    muted: bool,
    deafened: bool,
    text_input_focused: bool,
    paused: bool,
) -> Option<CoreCommand> {
    match event {
        PlatformHotkeyEvent::StatusChanged(status) => Some(CoreCommand::UpdateGlobalHotkeyStatus(
            from_platform_status(status),
        )),
        PlatformHotkeyEvent::ForcePttRelease => Some(CoreCommand::ForcePttRelease),
        PlatformHotkeyEvent::Released(PlatformHotkeyAction::PushToTalk) => {
            Some(CoreCommand::SetPttActive(false))
        }
        PlatformHotkeyEvent::Released(
            PlatformHotkeyAction::ToggleMute | PlatformHotkeyAction::ToggleDeafen,
        ) => None,
        PlatformHotkeyEvent::Pressed(action) => {
            if paused || should_suppress_pressed_in_text_input(action, config, text_input_focused) {
                return None;
            }
            match action {
                PlatformHotkeyAction::PushToTalk => Some(CoreCommand::SetPttActive(true)),
                PlatformHotkeyAction::ToggleMute => Some(CoreCommand::SetMuted(!muted)),
                PlatformHotkeyAction::ToggleDeafen => Some(CoreCommand::SetDeafened(!deafened)),
            }
        }
    }
}

/// Owns the OS [`GlobalHotkeyBackend`] and keeps its config, pause state, and status
/// synchronized with `rudis-core` and `rudis-ui`.
pub struct DesktopHotkeyController {
    backend: Box<dyn GlobalHotkeyBackend>,
    last_config: GlobalHotkeysConfig,
    last_status: GlobalHotkeyBackendStatus,
    paused: bool,
}

impl DesktopHotkeyController {
    /// Creates a controller backed by the native platform hotkey backend.
    #[must_use]
    pub fn new(initial_config: GlobalHotkeysConfig) -> Self {
        let backend = create_global_hotkey_backend(to_platform_config(&initial_config));
        Self::with_backend(backend, initial_config)
    }

    /// Creates a controller wrapping an explicit [`GlobalHotkeyBackend`] (used in tests).
    #[must_use]
    pub fn with_backend(
        backend: Box<dyn GlobalHotkeyBackend>,
        initial_config: GlobalHotkeysConfig,
    ) -> Self {
        let last_status = from_platform_status(backend.status());
        Self {
            backend,
            last_config: initial_config,
            last_status,
            paused: false,
        }
    }

    /// Returns the initial status command that must be sent to `CoreRuntime` at startup.
    #[must_use]
    pub fn initial_status_command(&self) -> CoreCommand {
        CoreCommand::UpdateGlobalHotkeyStatus(self.last_status.clone())
    }

    /// Updates backend bindings whenever `config` changes.
    pub fn sync_config(&mut self, config: &GlobalHotkeysConfig) {
        if *config != self.last_config {
            self.last_config = config.clone();
            self.backend.update_config(to_platform_config(config));
            self.last_status = from_platform_status(self.backend.status());
        }
    }

    /// Pauses or resumes global hotkey dispatch (e.g. while capturing a new binding).
    ///
    /// Entering pause immediately returns [`CoreCommand::ForcePttRelease`] so PTT never
    /// stays latched while recording a shortcut.
    #[must_use]
    pub fn set_paused(&mut self, paused: bool) -> Option<CoreCommand> {
        if paused == self.paused {
            return None;
        }
        self.paused = paused;
        self.backend.set_paused(paused);
        if paused {
            Some(CoreCommand::ForcePttRelease)
        } else {
            None
        }
    }

    /// Polls all pending platform hotkey events and translates them into [`CoreCommand`]s.
    #[must_use]
    pub fn poll_commands(
        &mut self,
        mut muted: bool,
        mut deafened: bool,
        text_input_focused: bool,
    ) -> Vec<CoreCommand> {
        let events = self.backend.poll_events();
        let mut commands = Vec::with_capacity(events.len());
        for event in events {
            if let PlatformHotkeyEvent::StatusChanged(ref status) = event {
                self.last_status = from_platform_status(status.clone());
            }
            if let Some(cmd) = translate_hotkey_event(
                event,
                &self.last_config,
                muted,
                deafened,
                text_input_focused,
                self.paused,
            ) {
                match cmd {
                    CoreCommand::SetMuted(next) => {
                        muted = next;
                        if !next {
                            deafened = false;
                        }
                    }
                    CoreCommand::SetDeafened(next) => {
                        deafened = next;
                        if next {
                            muted = true;
                        }
                    }
                    _ => {}
                }
                commands.push(cmd);
            }
        }
        commands
    }

    /// Opens the OS global-shortcut configuration dialog (e.g. Wayland portal).
    pub fn configure_shortcuts(&mut self, window: Option<&WindowHost>) {
        self.backend.configure_shortcuts(window);
    }

    /// Requests OS permission required for global hotkey listening (e.g. macOS Input Monitoring).
    pub fn request_permission(&mut self) {
        self.backend.request_permission();
    }

    /// Returns the poll interval needed to keep global hotkeys responsive, or `None` when
    /// idle `ControlFlow::Wait` should be preserved.
    #[must_use]
    pub fn poll_interval(&self, active_call: bool) -> Option<Duration> {
        match &self.last_status {
            GlobalHotkeyBackendStatus::Active { bound_actions, .. } => {
                if bound_actions.is_empty() {
                    return None;
                }
                if active_call {
                    Some(ACTIVE_CALL_HOTKEY_POLL_INTERVAL)
                } else if bound_actions.contains(&GlobalHotkeyAction::ToggleMute)
                    || bound_actions.contains(&GlobalHotkeyAction::ToggleDeafen)
                {
                    Some(IDLE_TOGGLE_HOTKEY_POLL_INTERVAL)
                } else {
                    None
                }
            }
            GlobalHotkeyBackendStatus::WaylandPortal { bound_actions, .. } => {
                if active_call && !bound_actions.is_empty() {
                    Some(ACTIVE_CALL_HOTKEY_POLL_INTERVAL)
                } else if bound_actions.contains(&GlobalHotkeyAction::ToggleMute)
                    || bound_actions.contains(&GlobalHotkeyAction::ToggleDeafen)
                {
                    Some(IDLE_TOGGLE_HOTKEY_POLL_INTERVAL)
                } else {
                    Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL)
                }
            }
            GlobalHotkeyBackendStatus::PermissionRequired { .. }
            | GlobalHotkeyBackendStatus::Unavailable => None,
        }
    }
}

/// Updates a scheduled hotkey poll deadline for `interval`, clamping `*slot` earlier
/// whenever the poll interval shrinks (for example `250ms -> 16ms`).
pub fn update_hotkey_poll_deadline(
    slot: &mut Option<Instant>,
    now: Instant,
    interval: Option<Duration>,
) {
    if let Some(interval) = interval {
        let next_due = now + interval;
        let due = slot.get_or_insert(next_due);
        if now >= *due || *due > next_due {
            *due = next_due;
        }
    } else {
        *slot = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::ui_contract::AppStateSnapshot;
    use rudis_platform::hotkeys::HeadlessHotkeyBackend;
    use winit::keyboard::NativeKeyCode;

    macro_rules! collect_all_hotkey_keys {
        ($($variant:ident),+ $(,)?) => {
            vec![$(HotkeyKey::$variant,)+ HotkeyKey::Mouse4, HotkeyKey::Mouse5]
        };
    }

    fn all_hotkey_keys() -> Vec<HotkeyKey> {
        for_each_keyboard_hotkey_key!(collect_all_hotkey_keys)
    }

    #[test]
    fn bridge_roundtrip_platform_and_core_hotkey_types() {
        for action in [
            GlobalHotkeyAction::PushToTalk,
            GlobalHotkeyAction::ToggleMute,
            GlobalHotkeyAction::ToggleDeafen,
        ] {
            assert_eq!(from_platform_action(to_platform_action(action)), action);
        }

        let mods = ModifierSet {
            ctrl: true,
            alt: false,
            shift: true,
            super_key: true,
        };
        assert_eq!(from_platform_modifiers(to_platform_modifiers(mods)), mods);

        for key in all_hotkey_keys() {
            assert_eq!(from_platform_key(to_platform_key(key)), key);
        }

        let cfg = GlobalHotkeysConfig {
            push_to_talk: Some(HotkeyBinding {
                key: HotkeyKey::Mouse4,
                modifiers: ModifierSet::default(),
            }),
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::KeyM,
                modifiers: mods,
            }),
            toggle_deafen: Some(HotkeyBinding {
                key: HotkeyKey::F12,
                modifiers: ModifierSet {
                    alt: true,
                    ..ModifierSet::default()
                },
            }),
        };
        assert_eq!(from_platform_config(&to_platform_config(&cfg)), cfg);

        let statuses = [
            GlobalHotkeyBackendStatus::Active {
                backend: "x11".to_string(),
                bound_actions: vec![
                    GlobalHotkeyAction::PushToTalk,
                    GlobalHotkeyAction::ToggleMute,
                ],
            },
            GlobalHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![GlobalHotkeyAction::ToggleDeafen],
                needs_configuration: true,
            },
            GlobalHotkeyBackendStatus::PermissionRequired {
                reason: "Input Monitoring required".to_string(),
            },
            GlobalHotkeyBackendStatus::Unavailable,
        ];
        for status in statuses {
            assert_eq!(
                from_platform_status(to_platform_status(status.clone())),
                status
            );
        }
    }

    #[test]
    fn bridge_winit_physical_key_to_hotkey_key() {
        for key in all_hotkey_keys() {
            match key {
                HotkeyKey::Mouse4 | HotkeyKey::Mouse5 => {
                    assert_eq!(hotkey_key_to_winit_physical_key(key), None);
                }
                keyboard_key => {
                    let phys = hotkey_key_to_winit_physical_key(keyboard_key)
                        .expect("keyboard key must map to winit PhysicalKey");
                    assert_eq!(winit_physical_key_to_hotkey_key(phys), Some(keyboard_key));
                }
            }
        }

        // Negative cases: non-bindable and unidentified keys return None.
        assert_eq!(
            winit_physical_key_to_hotkey_key(PhysicalKey::Code(WinitPhysicalKey::Escape)),
            None
        );
        assert_eq!(
            winit_physical_key_to_hotkey_key(PhysicalKey::Code(WinitPhysicalKey::ShiftLeft)),
            None
        );
        assert_eq!(
            winit_physical_key_to_hotkey_key(PhysicalKey::Code(WinitPhysicalKey::ControlRight)),
            None
        );
        assert_eq!(
            winit_physical_key_to_hotkey_key(PhysicalKey::Unidentified(
                NativeKeyCode::Unidentified
            )),
            None
        );
    }

    #[test]
    fn bridge_translates_force_ptt_release_one_to_one() {
        let cfg = GlobalHotkeysConfig {
            push_to_talk: Some(HotkeyBinding {
                key: HotkeyKey::KeyV,
                modifiers: ModifierSet::default(),
            }),
            toggle_mute: None,
            toggle_deafen: None,
        };

        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::ForcePttRelease,
                &cfg,
                false,
                false,
                false,
                false,
            ),
            Some(CoreCommand::ForcePttRelease)
        );
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::ForcePttRelease,
                &cfg,
                false,
                false,
                true,
                true,
            ),
            Some(CoreCommand::ForcePttRelease)
        );

        let backend = HeadlessHotkeyBackend::new(to_platform_config(&cfg));
        let mut controller = DesktopHotkeyController::with_backend(Box::new(backend.clone()), cfg);
        backend.inject_event(PlatformHotkeyEvent::ForcePttRelease);
        assert_eq!(
            controller.poll_commands(false, false, true),
            vec![CoreCommand::ForcePttRelease]
        );
    }

    #[test]
    fn bridge_text_input_suppresses_unmodified_printable_pressed_only() {
        let printable_cfg = GlobalHotkeysConfig {
            push_to_talk: Some(HotkeyBinding {
                key: HotkeyKey::KeyV,
                modifiers: ModifierSet::default(),
            }),
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::Space,
                modifiers: ModifierSet::default(),
            }),
            toggle_deafen: Some(HotkeyBinding {
                key: HotkeyKey::KeyD,
                modifiers: ModifierSet {
                    ctrl: true,
                    ..ModifierSet::default()
                },
            }),
        };

        // Unmodified printable / Space Pressed is suppressed while typing in a Rudis text field.
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Pressed(PlatformHotkeyAction::PushToTalk),
                &printable_cfg,
                false,
                false,
                true,
                false,
            ),
            None
        );
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Pressed(PlatformHotkeyAction::ToggleMute),
                &printable_cfg,
                false,
                false,
                true,
                false,
            ),
            None
        );

        // Released(PushToTalk) and ForcePttRelease are ALWAYS delivered (Review Focus F4).
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Released(PlatformHotkeyAction::PushToTalk),
                &printable_cfg,
                false,
                false,
                true,
                false,
            ),
            Some(CoreCommand::SetPttActive(false))
        );
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::ForcePttRelease,
                &printable_cfg,
                false,
                false,
                true,
                false,
            ),
            Some(CoreCommand::ForcePttRelease)
        );

        // Modified printable key (Ctrl+D) is NOT suppressed in text input.
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Pressed(PlatformHotkeyAction::ToggleDeafen),
                &printable_cfg,
                false,
                false,
                true,
                false,
            ),
            Some(CoreCommand::SetDeafened(true))
        );

        // Non-printable keys (F8, Mouse4) are NOT suppressed in text input.
        let non_printable_cfg = GlobalHotkeysConfig {
            push_to_talk: Some(HotkeyBinding {
                key: HotkeyKey::Mouse4,
                modifiers: ModifierSet::default(),
            }),
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::F8,
                modifiers: ModifierSet::default(),
            }),
            toggle_deafen: None,
        };
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Pressed(PlatformHotkeyAction::PushToTalk),
                &non_printable_cfg,
                false,
                false,
                true,
                false,
            ),
            Some(CoreCommand::SetPttActive(true))
        );
        assert_eq!(
            translate_hotkey_event(
                PlatformHotkeyEvent::Pressed(PlatformHotkeyAction::ToggleMute),
                &non_printable_cfg,
                false,
                false,
                true,
                false,
            ),
            Some(CoreCommand::SetMuted(true))
        );
    }

    #[test]
    fn bridge_paused_during_capture_drops_pressed_and_allows_status() {
        let cfg = GlobalHotkeysConfig {
            push_to_talk: Some(HotkeyBinding {
                key: HotkeyKey::KeyV,
                modifiers: ModifierSet::default(),
            }),
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::F9,
                modifiers: ModifierSet::default(),
            }),
            toggle_deafen: Some(HotkeyBinding {
                key: HotkeyKey::F10,
                modifiers: ModifierSet::default(),
            }),
        };
        let backend = HeadlessHotkeyBackend::new(to_platform_config(&cfg));
        let mut controller = DesktopHotkeyController::with_backend(Box::new(backend.clone()), cfg);

        // Entering capture pauses dispatch and immediately forces PTT release.
        assert_eq!(
            controller.set_paused(true),
            Some(CoreCommand::ForcePttRelease)
        );
        assert_eq!(controller.set_paused(true), None);
        assert!(backend.is_paused());

        // Pressed events injected while paused are dropped; StatusChanged and Released(PTT) pass.
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::PushToTalk,
        ));
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        backend.inject_event(PlatformHotkeyEvent::Released(
            PlatformHotkeyAction::PushToTalk,
        ));
        backend.set_status(PlatformHotkeyBackendStatus::PermissionRequired {
            reason: "needs permission".to_string(),
        });

        let cmds = controller.poll_commands(false, false, false);
        assert_eq!(
            cmds,
            vec![
                CoreCommand::SetPttActive(false),
                CoreCommand::UpdateGlobalHotkeyStatus(
                    GlobalHotkeyBackendStatus::PermissionRequired {
                        reason: "needs permission".to_string(),
                    }
                ),
            ]
        );

        // Resuming restores normal Pressed dispatch.
        assert_eq!(controller.set_paused(false), None);
        assert!(!backend.is_paused());
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        assert_eq!(
            controller.poll_commands(false, false, false),
            vec![CoreCommand::SetMuted(true)]
        );
    }

    #[test]
    fn bridge_mute_deafen_dispatch_toggles_from_snapshot_without_duplicate_sound() {
        let cfg = GlobalHotkeysConfig {
            push_to_talk: None,
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::F9,
                modifiers: ModifierSet::default(),
            }),
            toggle_deafen: Some(HotkeyBinding {
                key: HotkeyKey::F10,
                modifiers: ModifierSet::default(),
            }),
        };
        let backend = HeadlessHotkeyBackend::new(to_platform_config(&cfg));
        let mut controller = DesktopHotkeyController::with_backend(Box::new(backend.clone()), cfg);

        // Pre-call snapshot (active_call == None): toggles from local_muted / local_deafened.
        let mut pre_call = AppStateSnapshot::default();
        assert!(!pre_call.is_muted());
        assert!(!pre_call.is_deafened());

        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        backend.inject_event(PlatformHotkeyEvent::Released(
            PlatformHotkeyAction::ToggleMute,
        ));
        assert_eq!(
            controller.poll_commands(pre_call.is_muted(), pre_call.is_deafened(), false),
            vec![CoreCommand::SetMuted(true)]
        );

        pre_call.local_muted = true;
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        assert_eq!(
            controller.poll_commands(pre_call.is_muted(), pre_call.is_deafened(), false),
            vec![CoreCommand::SetMuted(false)]
        );

        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        backend.inject_event(PlatformHotkeyEvent::Released(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        assert_eq!(
            controller.poll_commands(pre_call.is_muted(), pre_call.is_deafened(), false),
            vec![CoreCommand::SetDeafened(true)]
        );

        // In-call snapshot (active_call == Some): toggles from snapshot.is_muted() / is_deafened().
        let in_call = AppStateSnapshot {
            local_muted: true,
            local_deafened: true,
            ..AppStateSnapshot::default()
        };
        assert!(in_call.is_muted());
        assert!(in_call.is_deafened());

        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        assert_eq!(
            controller.poll_commands(in_call.is_muted(), in_call.is_deafened(), false),
            vec![CoreCommand::SetMuted(false)]
        );

        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        assert_eq!(
            controller.poll_commands(in_call.is_muted(), in_call.is_deafened(), false),
            vec![CoreCommand::SetDeafened(false)]
        );
    }

    #[test]
    fn poll_interval_keeps_polling_wayland_portal_when_unbound() {
        let cfg = GlobalHotkeysConfig::default();
        let backend = HeadlessHotkeyBackend::new(to_platform_config(&cfg));
        backend.set_status(PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: Vec::new(),
            needs_configuration: true,
        });
        let mut controller = DesktopHotkeyController::with_backend(Box::new(backend.clone()), cfg);

        assert_eq!(
            controller.poll_interval(false),
            Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL)
        );
        assert_eq!(
            controller.poll_interval(true),
            Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL)
        );

        backend.set_status(PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::PushToTalk],
            needs_configuration: false,
        });
        let _ = controller.poll_commands(false, false, false);
        assert_eq!(
            controller.poll_interval(false),
            Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL)
        );
        assert_eq!(
            controller.poll_interval(true),
            Some(ACTIVE_CALL_HOTKEY_POLL_INTERVAL)
        );

        backend.set_status(PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: vec![PlatformHotkeyAction::ToggleMute],
            needs_configuration: false,
        });
        let _ = controller.poll_commands(false, false, false);
        assert_eq!(
            controller.poll_interval(false),
            Some(IDLE_TOGGLE_HOTKEY_POLL_INTERVAL)
        );

        backend.set_status(PlatformHotkeyBackendStatus::PermissionRequired {
            reason: "needs input monitoring".to_string(),
        });
        let _ = controller.poll_commands(false, false, false);
        assert_eq!(controller.poll_interval(false), None);
        assert_eq!(controller.poll_interval(true), None);
    }

    #[test]
    fn update_hotkey_poll_deadline_clamps_when_interval_shrinks() {
        let start = Instant::now();
        let mut slot = None;

        update_hotkey_poll_deadline(&mut slot, start, Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL));
        assert_eq!(slot, Some(start + WAYLAND_PORTAL_STATUS_POLL_INTERVAL));

        // 10ms later the interval shrinks (250ms -> 16ms): deadline must clamp to now + 16ms.
        let later = start + Duration::from_millis(10);
        update_hotkey_poll_deadline(&mut slot, later, Some(ACTIVE_CALL_HOTKEY_POLL_INTERVAL));
        assert_eq!(slot, Some(later + ACTIVE_CALL_HOTKEY_POLL_INTERVAL));

        // Before expiry with a longer interval, the existing earlier deadline is preserved.
        let mid = later + Duration::from_millis(5);
        update_hotkey_poll_deadline(&mut slot, mid, Some(WAYLAND_PORTAL_STATUS_POLL_INTERVAL));
        assert_eq!(slot, Some(later + ACTIVE_CALL_HOTKEY_POLL_INTERVAL));

        // Once expired, deadline advances by the new interval.
        let expired = later + ACTIVE_CALL_HOTKEY_POLL_INTERVAL;
        update_hotkey_poll_deadline(&mut slot, expired, Some(IDLE_TOGGLE_HOTKEY_POLL_INTERVAL));
        assert_eq!(slot, Some(expired + IDLE_TOGGLE_HOTKEY_POLL_INTERVAL));

        // Passing None clears the scheduled deadline.
        update_hotkey_poll_deadline(&mut slot, expired, None);
        assert_eq!(slot, None);
    }

    #[test]
    fn poll_commands_toggle_mute_then_deafen_while_deafened_re_deafens() {
        let cfg = GlobalHotkeysConfig {
            push_to_talk: None,
            toggle_mute: Some(HotkeyBinding {
                key: HotkeyKey::KeyM,
                modifiers: ModifierSet::default(),
            }),
            toggle_deafen: Some(HotkeyBinding {
                key: HotkeyKey::KeyD,
                modifiers: ModifierSet::default(),
            }),
        };
        let backend = HeadlessHotkeyBackend::new(to_platform_config(&cfg));
        let mut controller = DesktopHotkeyController::with_backend(Box::new(backend.clone()), cfg);

        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        assert_eq!(
            controller.poll_commands(true, true, false),
            vec![CoreCommand::SetMuted(false), CoreCommand::SetDeafened(true)]
        );

        // Symmetric case: ToggleDeafen (enables deafen+mute) then ToggleMute in one batch.
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        backend.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleMute,
        ));
        assert_eq!(
            controller.poll_commands(false, false, false),
            vec![CoreCommand::SetDeafened(true), CoreCommand::SetMuted(false)]
        );
    }
}
