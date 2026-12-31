//! Linux global hotkey backends: Wayland XDG GlobalShortcuts Portal and X11 XInput2 (XI2 >= 2.1).
//!
//! Pure mapping tables, session selection, and Wayland portal state-machine logic live at module
//! scope so unit tests execute on every host OS. Live D-Bus / X11 runtime backends are compiled
//! only on `target_os = "linux"`.

use super::matcher::ModifierKey;
use super::{
    PlatformHotkeyAction, PlatformHotkeyBackendStatus, PlatformHotkeyBinding, PlatformHotkeyEvent,
    PlatformHotkeyKey,
};

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, PoisonError};
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;

#[cfg(target_os = "linux")]
use super::matcher::HotkeyMatcher;
#[cfg(target_os = "linux")]
use super::{GlobalHotkeyBackend, PlatformHotkeysConfig, UnavailableHotkeyBackend};
#[cfg(target_os = "linux")]
use crate::window_host::WindowHost;

pub(crate) const WAYLAND_SHORTCUT_ID_PTT: &str = "push_to_talk";
pub(crate) const WAYLAND_SHORTCUT_ID_MUTE: &str = "toggle_mute";
pub(crate) const WAYLAND_SHORTCUT_ID_DEAFEN: &str = "toggle_deafen";

/// Selected Linux global hotkey backend strategy based on display environment variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxSessionKind {
    WaylandPortal,
    X11Xi2,
    Unavailable,
}

/// Decides which Linux hotkey backend to initialize:
/// `WAYLAND_DISPLAY` -> Wayland Portal; otherwise `DISPLAY` -> X11 XI2; otherwise `Unavailable`.
#[must_use]
pub(crate) fn select_linux_session(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> LinuxSessionKind {
    if wayland_display.is_some_and(|value| !value.trim().is_empty()) {
        return LinuxSessionKind::WaylandPortal;
    }
    if x11_display.is_some_and(|value| !value.trim().is_empty()) {
        return LinuxSessionKind::X11Xi2;
    }
    LinuxSessionKind::Unavailable
}

/// Decoded physical keyboard input from Linux evdev / X11 XI2 keycodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxKeyInput {
    Key(PlatformHotkeyKey),
    Modifier(ModifierKey),
}

/// Maps an X11 XI2 raw key `detail` (`evdev = detail - 8`) to a physical key or modifier.
///
/// Layout-independent: identical physical keys produce the same `PlatformHotkeyKey` regardless
/// of the active XKB keyboard layout (e.g. Russian or Dvorak).
#[must_use]
pub(crate) fn x11_detail_to_key_input(detail: u32) -> Option<LinuxKeyInput> {
    let evdev = detail.checked_sub(8)?;
    evdev_to_key_input(evdev)
}

/// Maps a Linux `input-event-codes.h` evdev keycode to a [`LinuxKeyInput`].
#[must_use]
pub(crate) fn evdev_to_key_input(evdev: u32) -> Option<LinuxKeyInput> {
    use LinuxKeyInput::{Key, Modifier};
    use PlatformHotkeyKey as K;

    match evdev {
        // Modifiers
        29 => Some(Modifier(ModifierKey::LeftCtrl)),
        97 => Some(Modifier(ModifierKey::RightCtrl)),
        56 => Some(Modifier(ModifierKey::LeftAlt)),
        100 => Some(Modifier(ModifierKey::RightAlt)),
        42 => Some(Modifier(ModifierKey::LeftShift)),
        54 => Some(Modifier(ModifierKey::RightShift)),
        125 => Some(Modifier(ModifierKey::LeftSuper)),
        126 => Some(Modifier(ModifierKey::RightSuper)),

        // Number row
        41 => Some(Key(K::Backquote)),
        2 => Some(Key(K::Digit1)),
        3 => Some(Key(K::Digit2)),
        4 => Some(Key(K::Digit3)),
        5 => Some(Key(K::Digit4)),
        6 => Some(Key(K::Digit5)),
        7 => Some(Key(K::Digit6)),
        8 => Some(Key(K::Digit7)),
        9 => Some(Key(K::Digit8)),
        10 => Some(Key(K::Digit9)),
        11 => Some(Key(K::Digit0)),
        12 => Some(Key(K::Minus)),
        13 => Some(Key(K::Equal)),

        // QWERTY row
        15 => Some(Key(K::Tab)),
        16 => Some(Key(K::KeyQ)),
        17 => Some(Key(K::KeyW)),
        18 => Some(Key(K::KeyE)),
        19 => Some(Key(K::KeyR)),
        20 => Some(Key(K::KeyT)),
        21 => Some(Key(K::KeyY)),
        22 => Some(Key(K::KeyU)),
        23 => Some(Key(K::KeyI)),
        24 => Some(Key(K::KeyO)),
        25 => Some(Key(K::KeyP)),
        26 => Some(Key(K::BracketLeft)),
        27 => Some(Key(K::BracketRight)),
        43 => Some(Key(K::Backslash)),

        // Home row
        58 => Some(Key(K::CapsLock)),
        30 => Some(Key(K::KeyA)),
        31 => Some(Key(K::KeyS)),
        32 => Some(Key(K::KeyD)),
        33 => Some(Key(K::KeyF)),
        34 => Some(Key(K::KeyG)),
        35 => Some(Key(K::KeyH)),
        36 => Some(Key(K::KeyJ)),
        37 => Some(Key(K::KeyK)),
        38 => Some(Key(K::KeyL)),
        39 => Some(Key(K::Semicolon)),
        40 => Some(Key(K::Quote)),

        // Bottom row
        44 => Some(Key(K::KeyZ)),
        45 => Some(Key(K::KeyX)),
        46 => Some(Key(K::KeyC)),
        47 => Some(Key(K::KeyV)),
        48 => Some(Key(K::KeyB)),
        49 => Some(Key(K::KeyN)),
        50 => Some(Key(K::KeyM)),
        51 => Some(Key(K::Comma)),
        52 => Some(Key(K::Period)),
        53 => Some(Key(K::Slash)),
        57 => Some(Key(K::Space)),

        // Function keys
        59 => Some(Key(K::F1)),
        60 => Some(Key(K::F2)),
        61 => Some(Key(K::F3)),
        62 => Some(Key(K::F4)),
        63 => Some(Key(K::F5)),
        64 => Some(Key(K::F6)),
        65 => Some(Key(K::F7)),
        66 => Some(Key(K::F8)),
        67 => Some(Key(K::F9)),
        68 => Some(Key(K::F10)),
        87 => Some(Key(K::F11)),
        88 => Some(Key(K::F12)),
        183 => Some(Key(K::F13)),
        184 => Some(Key(K::F14)),
        185 => Some(Key(K::F15)),
        186 => Some(Key(K::F16)),
        187 => Some(Key(K::F17)),
        188 => Some(Key(K::F18)),
        189 => Some(Key(K::F19)),
        190 => Some(Key(K::F20)),
        191 => Some(Key(K::F21)),
        192 => Some(Key(K::F22)),
        193 => Some(Key(K::F23)),
        194 => Some(Key(K::F24)),

        // Navigation & editing
        119 => Some(Key(K::Pause)),
        102 => Some(Key(K::Home)),
        103 => Some(Key(K::ArrowUp)),
        104 => Some(Key(K::PageUp)),
        105 => Some(Key(K::ArrowLeft)),
        106 => Some(Key(K::ArrowRight)),
        107 => Some(Key(K::End)),
        108 => Some(Key(K::ArrowDown)),
        109 => Some(Key(K::PageDown)),
        110 => Some(Key(K::Insert)),
        111 => Some(Key(K::Delete)),

        // Numpad
        82 => Some(Key(K::Numpad0)),
        79 => Some(Key(K::Numpad1)),
        80 => Some(Key(K::Numpad2)),
        81 => Some(Key(K::Numpad3)),
        75 => Some(Key(K::Numpad4)),
        76 => Some(Key(K::Numpad5)),
        77 => Some(Key(K::Numpad6)),
        71 => Some(Key(K::Numpad7)),
        72 => Some(Key(K::Numpad8)),
        73 => Some(Key(K::Numpad9)),

        _ => None,
    }
}

/// Maps X11 XI2 raw button numbers (`8` = Back, `9` = Forward) to side mouse hotkey keys.
#[must_use]
pub(crate) fn x11_button_to_hotkey_key(detail: u32) -> Option<PlatformHotkeyKey> {
    match detail {
        8 => Some(PlatformHotkeyKey::Mouse4),
        9 => Some(PlatformHotkeyKey::Mouse5),
        _ => None,
    }
}

/// Formats a [`PlatformHotkeyBinding`] into an XDG GlobalShortcuts `preferred_trigger` string
/// (e.g. `"CTRL+SHIFT+m"`). Returns `None` for mouse buttons which have no XDG keyboard trigger.
#[must_use]
pub(crate) fn format_xdg_preferred_trigger(binding: PlatformHotkeyBinding) -> Option<String> {
    let keysym = hotkey_key_to_xdg_keysym(binding.key)?;
    let mut parts = Vec::with_capacity(5);
    if binding.modifiers.ctrl {
        parts.push("CTRL");
    }
    if binding.modifiers.alt {
        parts.push("ALT");
    }
    if binding.modifiers.shift {
        parts.push("SHIFT");
    }
    if binding.modifiers.super_key {
        parts.push("LOGO");
    }
    parts.push(keysym);
    Some(parts.join("+"))
}

fn hotkey_key_to_xdg_keysym(key: PlatformHotkeyKey) -> Option<&'static str> {
    use PlatformHotkeyKey as K;
    Some(match key {
        K::KeyA => "a",
        K::KeyB => "b",
        K::KeyC => "c",
        K::KeyD => "d",
        K::KeyE => "e",
        K::KeyF => "f",
        K::KeyG => "g",
        K::KeyH => "h",
        K::KeyI => "i",
        K::KeyJ => "j",
        K::KeyK => "k",
        K::KeyL => "l",
        K::KeyM => "m",
        K::KeyN => "n",
        K::KeyO => "o",
        K::KeyP => "p",
        K::KeyQ => "q",
        K::KeyR => "r",
        K::KeyS => "s",
        K::KeyT => "t",
        K::KeyU => "u",
        K::KeyV => "v",
        K::KeyW => "w",
        K::KeyX => "x",
        K::KeyY => "y",
        K::KeyZ => "z",
        K::Digit0 => "0",
        K::Digit1 => "1",
        K::Digit2 => "2",
        K::Digit3 => "3",
        K::Digit4 => "4",
        K::Digit5 => "5",
        K::Digit6 => "6",
        K::Digit7 => "7",
        K::Digit8 => "8",
        K::Digit9 => "9",
        K::F1 => "F1",
        K::F2 => "F2",
        K::F3 => "F3",
        K::F4 => "F4",
        K::F5 => "F5",
        K::F6 => "F6",
        K::F7 => "F7",
        K::F8 => "F8",
        K::F9 => "F9",
        K::F10 => "F10",
        K::F11 => "F11",
        K::F12 => "F12",
        K::F13 => "F13",
        K::F14 => "F14",
        K::F15 => "F15",
        K::F16 => "F16",
        K::F17 => "F17",
        K::F18 => "F18",
        K::F19 => "F19",
        K::F20 => "F20",
        K::F21 => "F21",
        K::F22 => "F22",
        K::F23 => "F23",
        K::F24 => "F24",
        K::Space => "space",
        K::Tab => "Tab",
        K::Backquote => "grave",
        K::Minus => "minus",
        K::Equal => "equal",
        K::BracketLeft => "bracketleft",
        K::BracketRight => "bracketright",
        K::Backslash => "backslash",
        K::Semicolon => "semicolon",
        K::Quote => "apostrophe",
        K::Comma => "comma",
        K::Period => "period",
        K::Slash => "slash",
        K::ArrowUp => "Up",
        K::ArrowDown => "Down",
        K::ArrowLeft => "Left",
        K::ArrowRight => "Right",
        K::Insert => "Insert",
        K::Delete => "Delete",
        K::Home => "Home",
        K::End => "End",
        K::PageUp => "Prior",
        K::PageDown => "Next",
        K::Numpad0 => "KP_0",
        K::Numpad1 => "KP_1",
        K::Numpad2 => "KP_2",
        K::Numpad3 => "KP_3",
        K::Numpad4 => "KP_4",
        K::Numpad5 => "KP_5",
        K::Numpad6 => "KP_6",
        K::Numpad7 => "KP_7",
        K::Numpad8 => "KP_8",
        K::Numpad9 => "KP_9",
        K::CapsLock => "Caps_Lock",
        K::Pause => "Pause",
        K::Mouse4 | K::Mouse5 => return None,
    })
}

/// Maps an XDG GlobalShortcuts shortcut ID back to a [`PlatformHotkeyAction`].
#[must_use]
pub(crate) fn parse_xdg_shortcut_id(id: &str) -> Option<PlatformHotkeyAction> {
    match id {
        WAYLAND_SHORTCUT_ID_PTT => Some(PlatformHotkeyAction::PushToTalk),
        WAYLAND_SHORTCUT_ID_MUTE => Some(PlatformHotkeyAction::ToggleMute),
        WAYLAND_SHORTCUT_ID_DEAFEN => Some(PlatformHotkeyAction::ToggleDeafen),
        _ => None,
    }
}

/// Extracts the canonical deduplicated list of actions that have a non-empty trigger description
/// from XDG GlobalShortcuts `(id, trigger_description)` pairs.
#[must_use]
pub(crate) fn parse_bound_actions_from_portal<'a>(
    shortcuts: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<PlatformHotkeyAction> {
    let mut has_ptt = false;
    let mut has_mute = false;
    let mut has_deafen = false;

    for (id, trigger_description) in shortcuts {
        if trigger_description.trim().is_empty() {
            continue;
        }
        match parse_xdg_shortcut_id(id) {
            Some(PlatformHotkeyAction::PushToTalk) => has_ptt = true,
            Some(PlatformHotkeyAction::ToggleMute) => has_mute = true,
            Some(PlatformHotkeyAction::ToggleDeafen) => has_deafen = true,
            None => {}
        }
    }

    let mut actions = Vec::with_capacity(3);
    if has_ptt {
        actions.push(PlatformHotkeyAction::PushToTalk);
    }
    if has_mute {
        actions.push(PlatformHotkeyAction::ToggleMute);
    }
    if has_deafen {
        actions.push(PlatformHotkeyAction::ToggleDeafen);
    }
    actions
}

/// Portal reconfiguration operation chosen for the current session state and portal version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PortalConfigureOp {
    /// Initial `BindShortcuts` call allowed once per session.
    BindInCurrentSession,
    /// Portal v2+: open system shortcut configuration UI on the existing session.
    ConfigureShortcutsV2,
    /// Portal v1: `BindShortcuts` was already called, so close session, recreate, and rebind.
    RecreateSessionAndBind,
}

/// Pure state machine for the Wayland GlobalShortcuts Portal lifecycle and failsafe PTT handling.
#[derive(Clone, Debug)]
pub(crate) struct WaylandPortalState {
    portal_version: u32,
    has_bound_once: bool,
    bound_actions: Vec<PlatformHotkeyAction>,
    ptt_active: bool,
    paused: bool,
}

impl WaylandPortalState {
    #[must_use]
    pub(crate) fn new(portal_version: u32) -> Self {
        Self {
            portal_version,
            has_bound_once: false,
            bound_actions: Vec::new(),
            ptt_active: false,
            paused: false,
        }
    }

    #[must_use]
    pub(crate) fn plan_configure_action(&self) -> PortalConfigureOp {
        if !self.has_bound_once {
            PortalConfigureOp::BindInCurrentSession
        } else if self.portal_version >= 2 {
            PortalConfigureOp::ConfigureShortcutsV2
        } else {
            PortalConfigureOp::RecreateSessionAndBind
        }
    }

    /// Updates state from the initial `ListShortcuts` response without triggering a dialog.
    pub(crate) fn on_list_shortcuts<'a>(
        &mut self,
        shortcuts: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> PlatformHotkeyBackendStatus {
        let mut saw_any_shortcut = false;
        let collected: Vec<(&'a str, &'a str)> = shortcuts
            .into_iter()
            .inspect(|_| saw_any_shortcut = true)
            .collect();
        if saw_any_shortcut {
            self.has_bound_once = true;
        }
        self.bound_actions = parse_bound_actions_from_portal(collected);
        self.current_status()
    }

    /// Updates state after a `BindShortcuts` response (initial or after session recreation).
    pub(crate) fn on_bind_shortcuts<'a>(
        &mut self,
        shortcuts: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> PlatformHotkeyBackendStatus {
        self.has_bound_once = true;
        self.bound_actions = parse_bound_actions_from_portal(shortcuts);
        self.current_status()
    }

    /// Updates state after a `ShortcutsChanged` signal.
    ///
    /// If Push-to-Talk was active and is no longer bound, clears `ptt_active` and emits
    /// [`PlatformHotkeyEvent::ForcePttRelease`].
    pub(crate) fn on_shortcuts_changed<'a>(
        &mut self,
        shortcuts: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (PlatformHotkeyBackendStatus, Vec<PlatformHotkeyEvent>) {
        self.bound_actions = parse_bound_actions_from_portal(shortcuts);
        let mut events = Vec::new();
        if self.ptt_active
            && !self
                .bound_actions
                .contains(&PlatformHotkeyAction::PushToTalk)
        {
            self.ptt_active = false;
            events.push(PlatformHotkeyEvent::ForcePttRelease);
        }
        (self.current_status(), events)
    }

    /// Resets active Push-to-Talk before closing and recreating a portal v1 session.
    pub(crate) fn on_session_recreating(&mut self) -> Vec<PlatformHotkeyEvent> {
        if self.ptt_active {
            self.ptt_active = false;
            vec![PlatformHotkeyEvent::ForcePttRelease]
        } else {
            Vec::new()
        }
    }

    #[must_use]
    pub(crate) fn current_status(&self) -> PlatformHotkeyBackendStatus {
        PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: self.bound_actions.clone(),
            needs_configuration: self.bound_actions.is_empty(),
        }
    }

    pub(crate) fn on_activated(&mut self, shortcut_id: &str) -> Vec<PlatformHotkeyEvent> {
        if self.paused {
            return Vec::new();
        }
        let Some(action) = parse_xdg_shortcut_id(shortcut_id) else {
            return Vec::new();
        };
        if action == PlatformHotkeyAction::PushToTalk {
            if self.ptt_active {
                return Vec::new();
            }
            self.ptt_active = true;
        }
        vec![PlatformHotkeyEvent::Pressed(action)]
    }

    pub(crate) fn on_deactivated(&mut self, shortcut_id: &str) -> Vec<PlatformHotkeyEvent> {
        let Some(action) = parse_xdg_shortcut_id(shortcut_id) else {
            return Vec::new();
        };
        if action == PlatformHotkeyAction::PushToTalk && self.ptt_active {
            self.ptt_active = false;
            return vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk,
            )];
        }
        Vec::new()
    }

    pub(crate) fn on_set_paused(&mut self, paused: bool) -> Vec<PlatformHotkeyEvent> {
        self.paused = paused;
        if paused && self.ptt_active {
            self.ptt_active = false;
            return vec![PlatformHotkeyEvent::ForcePttRelease];
        }
        Vec::new()
    }

    pub(crate) fn on_connection_lost(&mut self) -> Vec<PlatformHotkeyEvent> {
        let mut events = Vec::new();
        if self.ptt_active {
            self.ptt_active = false;
            events.push(PlatformHotkeyEvent::ForcePttRelease);
        }
        events.push(PlatformHotkeyEvent::StatusChanged(
            PlatformHotkeyBackendStatus::Unavailable,
        ));
        events
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn create_backend(config: PlatformHotkeysConfig) -> Box<dyn GlobalHotkeyBackend> {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let x11 = std::env::var("DISPLAY").ok();
    match select_linux_session(wayland.as_deref(), x11.as_deref()) {
        LinuxSessionKind::WaylandPortal => Box::new(WaylandPortalBackend::new(config)),
        LinuxSessionKind::X11Xi2 => match X11Xi2Backend::try_new(config) {
            Some(backend) => Box::new(backend),
            None => Box::new(UnavailableHotkeyBackend),
        },
        LinuxSessionKind::Unavailable => Box::new(UnavailableHotkeyBackend),
    }
}

#[cfg(target_os = "linux")]
enum PortalCommand {
    UpdateConfig(PlatformHotkeysConfig),
    SetPaused(bool),
    Configure(Option<ashpd::WindowIdentifier>),
    Shutdown,
}

#[cfg(target_os = "linux")]
struct WaylandShared {
    status: PlatformHotkeyBackendStatus,
    events: Vec<PlatformHotkeyEvent>,
    ptt_active: bool,
    paused: bool,
}

#[cfg(target_os = "linux")]
struct WaylandPortalBackend {
    shared: Arc<Mutex<WaylandShared>>,
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<PortalCommand>>,
    worker: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl WaylandPortalBackend {
    fn new(config: PlatformHotkeysConfig) -> Self {
        let initial_status = PlatformHotkeyBackendStatus::WaylandPortal {
            bound_actions: Vec::new(),
            needs_configuration: true,
        };
        let shared = Arc::new(Mutex::new(WaylandShared {
            status: initial_status,
            events: Vec::new(),
            ptt_active: false,
            paused: false,
        }));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let thread_shared = Arc::clone(&shared);

        let worker = crate::spawn_named("rudis-hotkeys-wayland", move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                mark_wayland_unavailable(&thread_shared);
                return;
            };
            runtime.block_on(run_wayland_portal_loop(config, thread_shared, cmd_rx));
        });

        match worker {
            Ok(handle) => Self {
                shared,
                cmd_tx: Some(cmd_tx),
                worker: Some(handle),
            },
            Err(_) => {
                mark_wayland_unavailable(&shared);
                Self {
                    shared,
                    cmd_tx: None,
                    worker: None,
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for WaylandPortalBackend {
    fn drop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PortalCommand::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            crate::reap_unit_thread(handle);
        }
    }
}

#[cfg(target_os = "linux")]
impl GlobalHotkeyBackend for WaylandPortalBackend {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(PortalCommand::UpdateConfig(cfg));
        }
    }

    fn set_paused(&mut self, paused: bool) {
        apply_wayland_set_paused(&self.shared, paused);
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(PortalCommand::SetPaused(paused));
        }
    }

    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent> {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut guard.events)
    }

    fn configure_shortcuts(&mut self, window: Option<&WindowHost>) {
        let identifier = extract_window_identifier(window);
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(PortalCommand::Configure(identifier));
        }
    }

    fn request_permission(&mut self) {}

    fn status(&self) -> PlatformHotkeyBackendStatus {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
    }
}

#[cfg(target_os = "linux")]
fn extract_window_identifier(window: Option<&WindowHost>) -> Option<ashpd::WindowIdentifier> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let native = window?.native()?;
    let handle = native.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xlib(xlib) => Some(ashpd::WindowIdentifier::from_xid(xlib.window)),
        RawWindowHandle::Xcb(xcb) => Some(ashpd::WindowIdentifier::from_xid(u64::from(
            xcb.window.get(),
        ))),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn apply_wayland_set_paused(shared: &Arc<Mutex<WaylandShared>>, paused: bool) {
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    guard.paused = paused;
    if paused && guard.ptt_active {
        guard.ptt_active = false;
        guard.events.push(PlatformHotkeyEvent::ForcePttRelease);
    }
}

#[cfg(target_os = "linux")]
fn mark_wayland_unavailable(shared: &Arc<Mutex<WaylandShared>>) {
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.ptt_active {
        guard.ptt_active = false;
        guard.events.push(PlatformHotkeyEvent::ForcePttRelease);
    }
    if guard.status != PlatformHotkeyBackendStatus::Unavailable {
        guard.status = PlatformHotkeyBackendStatus::Unavailable;
        guard.events.push(PlatformHotkeyEvent::StatusChanged(
            PlatformHotkeyBackendStatus::Unavailable,
        ));
    }
}

#[cfg(target_os = "linux")]
fn build_portal_new_shortcuts(
    config: &PlatformHotkeysConfig,
) -> Vec<ashpd::desktop::global_shortcuts::NewShortcut> {
    use ashpd::desktop::global_shortcuts::NewShortcut;

    let mut shortcuts = Vec::with_capacity(3);

    let ptt_trigger = config.push_to_talk.and_then(format_xdg_preferred_trigger);
    shortcuts.push(
        NewShortcut::new(WAYLAND_SHORTCUT_ID_PTT, "Push to Talk")
            .preferred_trigger(ptt_trigger.as_deref()),
    );

    let mute_trigger = config.toggle_mute.and_then(format_xdg_preferred_trigger);
    shortcuts.push(
        NewShortcut::new(WAYLAND_SHORTCUT_ID_MUTE, "Toggle Mute")
            .preferred_trigger(mute_trigger.as_deref()),
    );

    let deafen_trigger = config.toggle_deafen.and_then(format_xdg_preferred_trigger);
    shortcuts.push(
        NewShortcut::new(WAYLAND_SHORTCUT_ID_DEAFEN, "Toggle Deafen")
            .preferred_trigger(deafen_trigger.as_deref()),
    );

    shortcuts
}

#[cfg(target_os = "linux")]
async fn next_stream_item<S>(stream: &mut S) -> Option<S::Item>
where
    S: ashpd::zbus::export::futures_core::Stream + Unpin,
{
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

#[cfg(target_os = "linux")]
fn session_object_path<T: ashpd::desktop::SessionPortal>(
    session: &ashpd::desktop::Session<T>,
) -> Option<String> {
    match serde_json::to_value(session).ok()? {
        serde_json::Value::String(path) => Some(path),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
async fn run_wayland_portal_loop(
    mut config: PlatformHotkeysConfig,
    shared: Arc<Mutex<WaylandShared>>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<PortalCommand>,
) {
    use ashpd::desktop::CreateSessionOptions;
    use ashpd::desktop::global_shortcuts::{
        BindShortcutsOptions, ConfigureShortcutsOptions, GlobalShortcuts, ListShortcutsOptions,
    };

    let Ok(portal) = GlobalShortcuts::new().await else {
        mark_wayland_unavailable(&shared);
        return;
    };

    let Ok(mut session) = portal.create_session(CreateSessionOptions::default()).await else {
        mark_wayland_unavailable(&shared);
        return;
    };

    let mut session_path = session_object_path(&session);
    let mut state = WaylandPortalState::new(portal.version());

    // Query existing shortcuts without opening any system dialog on startup.
    if let Ok(req) = portal
        .list_shortcuts(&session, ListShortcutsOptions::default())
        .await
        && let Ok(listed) = req.response()
    {
        let pairs: Vec<(&str, &str)> = listed
            .shortcuts()
            .iter()
            .map(|s| (s.id(), s.trigger_description()))
            .collect();
        let new_status = state.on_list_shortcuts(pairs);
        push_wayland_status(&shared, new_status);
    }

    let (Ok(activated_stream), Ok(deactivated_stream), Ok(changed_stream)) = (
        portal.receive_activated().await,
        portal.receive_deactivated().await,
        portal.receive_shortcuts_changed().await,
    ) else {
        let _ = session.close().await;
        mark_wayland_unavailable(&shared);
        return;
    };

    let mut activated_stream = Box::pin(activated_stream);
    let mut deactivated_stream = Box::pin(deactivated_stream);
    let mut changed_stream = Box::pin(changed_stream);

    enum SessionLoopExit {
        Recreate(Option<ashpd::WindowIdentifier>),
        Shutdown,
        ConnectionLost,
    }

    loop {
        let Ok(closed_stream) = session.receive_closed().await else {
            let _ = session.close().await;
            let events = state.on_connection_lost();
            push_wayland_events(&shared, events);
            break;
        };
        let mut closed_stream = Box::pin(closed_stream);

        let exit = loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PortalCommand::UpdateConfig(new_cfg)) => {
                            config = new_cfg;
                        }
                        Some(PortalCommand::SetPaused(paused)) => {
                            let events = state.on_set_paused(paused);
                            push_wayland_events(&shared, events);
                        }
                        Some(PortalCommand::Configure(identifier)) => {
                            match state.plan_configure_action() {
                                PortalConfigureOp::BindInCurrentSession => {
                                    let shortcuts = build_portal_new_shortcuts(&config);
                                    if let Ok(req) = portal
                                        .bind_shortcuts(
                                            &session,
                                            &shortcuts,
                                            identifier.as_ref(),
                                            BindShortcutsOptions::default(),
                                        )
                                        .await
                                        && let Ok(bound) = req.response()
                                    {
                                        let pairs: Vec<(&str, &str)> = bound
                                            .shortcuts()
                                            .iter()
                                            .map(|s| (s.id(), s.trigger_description()))
                                            .collect();
                                        let new_status = state.on_bind_shortcuts(pairs);
                                        push_wayland_status(&shared, new_status);
                                    }
                                }
                                PortalConfigureOp::ConfigureShortcutsV2 => {
                                    let _ = portal
                                        .configure_shortcuts(
                                            &session,
                                            identifier.as_ref(),
                                            ConfigureShortcutsOptions::default(),
                                        )
                                        .await;
                                }
                                PortalConfigureOp::RecreateSessionAndBind => {
                                    break SessionLoopExit::Recreate(identifier);
                                }
                            }
                        }
                        Some(PortalCommand::Shutdown) | None => {
                            break SessionLoopExit::Shutdown;
                        }
                    }
                }
                activated = next_stream_item(&mut activated_stream) => {
                    let Some(ev) = activated else {
                        let events = state.on_connection_lost();
                        push_wayland_events(&shared, events);
                        break SessionLoopExit::ConnectionLost;
                    };
                    if session_path.as_deref() == Some(ev.session_handle().as_str()) {
                        let events = state.on_activated(ev.shortcut_id());
                        push_wayland_events(&shared, events);
                    }
                }
                deactivated = next_stream_item(&mut deactivated_stream) => {
                    let Some(ev) = deactivated else {
                        let events = state.on_connection_lost();
                        push_wayland_events(&shared, events);
                        break SessionLoopExit::ConnectionLost;
                    };
                    if session_path.as_deref() == Some(ev.session_handle().as_str()) {
                        let events = state.on_deactivated(ev.shortcut_id());
                        push_wayland_events(&shared, events);
                    }
                }
                changed = next_stream_item(&mut changed_stream) => {
                    let Some(ev) = changed else {
                        let events = state.on_connection_lost();
                        push_wayland_events(&shared, events);
                        break SessionLoopExit::ConnectionLost;
                    };
                    if session_path.as_deref() == Some(ev.session_handle().as_str()) {
                        let pairs: Vec<(&str, &str)> = ev
                            .shortcuts()
                            .iter()
                            .map(|s| (s.id(), s.trigger_description()))
                            .collect();
                        let (new_status, events) = state.on_shortcuts_changed(pairs);
                        push_wayland_events(&shared, events);
                        push_wayland_status(&shared, new_status);
                    }
                }
                _closed = next_stream_item(&mut closed_stream) => {
                    let events = state.on_connection_lost();
                    push_wayland_events(&shared, events);
                    break SessionLoopExit::ConnectionLost;
                }
            }
        };

        drop(closed_stream);

        match exit {
            SessionLoopExit::Shutdown => {
                let _ = session.close().await;
                break;
            }
            SessionLoopExit::ConnectionLost => {
                break;
            }
            SessionLoopExit::Recreate(identifier) => {
                let release_events = state.on_session_recreating();
                push_wayland_events(&shared, release_events);
                let _ = session.close().await;
                if let Ok(new_session) =
                    portal.create_session(CreateSessionOptions::default()).await
                {
                    session = new_session;
                    session_path = session_object_path(&session);
                    let shortcuts = build_portal_new_shortcuts(&config);
                    if let Ok(req) = portal
                        .bind_shortcuts(
                            &session,
                            &shortcuts,
                            identifier.as_ref(),
                            BindShortcutsOptions::default(),
                        )
                        .await
                        && let Ok(bound) = req.response()
                    {
                        let pairs: Vec<(&str, &str)> = bound
                            .shortcuts()
                            .iter()
                            .map(|s| (s.id(), s.trigger_description()))
                            .collect();
                        let new_status = state.on_bind_shortcuts(pairs);
                        push_wayland_status(&shared, new_status);
                    }
                } else {
                    let events = state.on_connection_lost();
                    push_wayland_events(&shared, events);
                    break;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn push_wayland_status(
    shared: &Arc<Mutex<WaylandShared>>,
    new_status: PlatformHotkeyBackendStatus,
) {
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.status != new_status {
        guard.status = new_status.clone();
        guard
            .events
            .push(PlatformHotkeyEvent::StatusChanged(new_status));
    }
}

#[cfg(target_os = "linux")]
fn push_wayland_events(shared: &Arc<Mutex<WaylandShared>>, events: Vec<PlatformHotkeyEvent>) {
    if events.is_empty() {
        return;
    }
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    for event in events {
        match event {
            PlatformHotkeyEvent::Pressed(action) => {
                if guard.paused {
                    continue;
                }
                if action == PlatformHotkeyAction::PushToTalk {
                    guard.ptt_active = true;
                }
                guard.events.push(PlatformHotkeyEvent::Pressed(action));
            }
            PlatformHotkeyEvent::Released(PlatformHotkeyAction::PushToTalk) => {
                if guard.ptt_active {
                    guard.ptt_active = false;
                    guard.events.push(PlatformHotkeyEvent::Released(
                        PlatformHotkeyAction::PushToTalk,
                    ));
                }
            }
            PlatformHotkeyEvent::Released(action) => {
                if !guard.paused {
                    guard.events.push(PlatformHotkeyEvent::Released(action));
                }
            }
            PlatformHotkeyEvent::ForcePttRelease => {
                if guard.ptt_active {
                    guard.ptt_active = false;
                    guard.events.push(PlatformHotkeyEvent::ForcePttRelease);
                }
            }
            PlatformHotkeyEvent::StatusChanged(new_status) => {
                if guard.status != new_status {
                    guard.status = new_status.clone();
                    guard
                        .events
                        .push(PlatformHotkeyEvent::StatusChanged(new_status));
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
const X11_BACKEND_NAME: &str = "x11-xi2";

#[cfg(target_os = "linux")]
struct X11Shared {
    matcher: HotkeyMatcher,
    status: PlatformHotkeyBackendStatus,
    events: Vec<PlatformHotkeyEvent>,
}

#[cfg(target_os = "linux")]
struct X11Xi2Backend {
    shared: Arc<Mutex<X11Shared>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl X11Xi2Backend {
    fn try_new(config: PlatformHotkeysConfig) -> Option<Self> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xinput;
        use x11rb::rust_connection::RustConnection;

        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let version = xinput::xi_query_version(&conn, 2, 1).ok()?.reply().ok()?;
        if version.major_version < 2 || (version.major_version == 2 && version.minor_version < 1) {
            return None;
        }

        let root = conn.setup().roots.get(screen_num)?.root;
        let mask = xinput::XIEventMask::RAW_KEY_PRESS
            | xinput::XIEventMask::RAW_KEY_RELEASE
            | xinput::XIEventMask::RAW_BUTTON_PRESS
            | xinput::XIEventMask::RAW_BUTTON_RELEASE;
        let event_mask = xinput::EventMask {
            deviceid: u16::from(xinput::Device::ALL_MASTER),
            mask: vec![mask],
        };
        xinput::xi_select_events(&conn, root, &[event_mask]).ok()?;
        conn.flush().ok()?;

        let status = PlatformHotkeyBackendStatus::Active {
            backend: X11_BACKEND_NAME.to_string(),
            bound_actions: config.bound_actions(),
        };
        let shared = Arc::new(Mutex::new(X11Shared {
            matcher: HotkeyMatcher::new(config),
            status,
            events: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);

        let worker = crate::spawn_named("rudis-hotkeys-x11", move || {
            run_x11_xi2_loop(conn, thread_shared, thread_stop);
        })
        .ok()?;

        Some(Self {
            shared,
            stop,
            worker: Some(worker),
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for X11Xi2Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            crate::reap_unit_thread(handle);
        }
    }
}

#[cfg(target_os = "linux")]
impl GlobalHotkeyBackend for X11Xi2Backend {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig) {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let bound_actions = cfg.bound_actions();
        let events = guard.matcher.update_config(cfg);
        guard.events.extend(events);

        if let PlatformHotkeyBackendStatus::Active { backend, .. } = &guard.status {
            let new_status = PlatformHotkeyBackendStatus::Active {
                backend: backend.clone(),
                bound_actions,
            };
            if new_status != guard.status {
                guard.status = new_status.clone();
                guard
                    .events
                    .push(PlatformHotkeyEvent::StatusChanged(new_status));
            }
        }
    }

    fn set_paused(&mut self, paused: bool) {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let events = guard.matcher.set_paused(paused);
        guard.events.extend(events);
    }

    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent> {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut guard.events)
    }

    fn configure_shortcuts(&mut self, _window: Option<&WindowHost>) {}

    fn request_permission(&mut self) {}

    fn status(&self) -> PlatformHotkeyBackendStatus {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
    }
}

#[cfg(target_os = "linux")]
fn run_x11_xi2_loop(
    conn: x11rb::rust_connection::RustConnection,
    shared: Arc<Mutex<X11Shared>>,
    stop: Arc<AtomicBool>,
) {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;

    let fd = conn.stream().as_raw_fd();

    while !stop.load(Ordering::Acquire) {
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => match event {
                    Event::XinputRawKeyPress(raw) => {
                        if let Some(input) = x11_detail_to_key_input(raw.detail) {
                            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            let out = match input {
                                LinuxKeyInput::Key(key) => guard.matcher.on_key_down(key),
                                LinuxKeyInput::Modifier(m) => guard.matcher.on_modifier_down(m),
                            };
                            guard.events.extend(out);
                        }
                    }
                    Event::XinputRawKeyRelease(raw) => {
                        if let Some(input) = x11_detail_to_key_input(raw.detail) {
                            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            let out = match input {
                                LinuxKeyInput::Key(key) => guard.matcher.on_key_up(key),
                                LinuxKeyInput::Modifier(m) => guard.matcher.on_modifier_up(m),
                            };
                            guard.events.extend(out);
                        }
                    }
                    Event::XinputRawButtonPress(raw) => {
                        if let Some(key) = x11_button_to_hotkey_key(raw.detail) {
                            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            let out = guard.matcher.on_key_down(key);
                            guard.events.extend(out);
                        }
                    }
                    Event::XinputRawButtonRelease(raw) => {
                        if let Some(key) = x11_button_to_hotkey_key(raw.detail) {
                            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            let out = guard.matcher.on_key_up(key);
                            guard.events.extend(out);
                        }
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(_) => {
                    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    let reset = guard.matcher.failsafe_reset();
                    guard.events.extend(reset);
                    guard.status = PlatformHotkeyBackendStatus::Unavailable;
                    guard.events.push(PlatformHotkeyEvent::StatusChanged(
                        PlatformHotkeyBackendStatus::Unavailable,
                    ));
                    return;
                }
            }
        }

        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Wait up to 50 ms for X11 socket readability so idle CPU stays zero and Drop exits fast.
        let rc = unsafe { libc::poll(&mut pollfd, 1, 50) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let reset = guard.matcher.failsafe_reset();
                guard.events.extend(reset);
                guard.status = PlatformHotkeyBackendStatus::Unavailable;
                guard.events.push(PlatformHotkeyEvent::StatusChanged(
                    PlatformHotkeyBackendStatus::Unavailable,
                ));
                return;
            }
        } else if (pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let reset = guard.matcher.failsafe_reset();
            guard.events.extend(reset);
            guard.status = PlatformHotkeyBackendStatus::Unavailable;
            guard.events.push(PlatformHotkeyEvent::StatusChanged(
                PlatformHotkeyBackendStatus::Unavailable,
            ));
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::PlatformModifierSet;

    #[test]
    fn linux_evdev_keycode_mapping_layout_independent() {
        // Physical X11 keycodes: evdev = detail - 8 (independent of Russian/Latin layout).
        assert_eq!(
            x11_detail_to_key_input(47 + 8),
            Some(LinuxKeyInput::Key(PlatformHotkeyKey::KeyV))
        );
        assert_eq!(
            x11_detail_to_key_input(50 + 8),
            Some(LinuxKeyInput::Key(PlatformHotkeyKey::KeyM))
        );
        assert_eq!(
            x11_detail_to_key_input(29 + 8),
            Some(LinuxKeyInput::Modifier(ModifierKey::LeftCtrl))
        );
        assert_eq!(
            x11_detail_to_key_input(125 + 8),
            Some(LinuxKeyInput::Modifier(ModifierKey::LeftSuper))
        );
        assert_eq!(
            x11_detail_to_key_input(183 + 8),
            Some(LinuxKeyInput::Key(PlatformHotkeyKey::F13))
        );
        assert_eq!(
            x11_detail_to_key_input(194 + 8),
            Some(LinuxKeyInput::Key(PlatformHotkeyKey::F24))
        );

        // X11 XI2 side mouse buttons: 8 -> Mouse4, 9 -> Mouse5.
        assert_eq!(x11_button_to_hotkey_key(8), Some(PlatformHotkeyKey::Mouse4));
        assert_eq!(x11_button_to_hotkey_key(9), Some(PlatformHotkeyKey::Mouse5));
        assert_eq!(x11_button_to_hotkey_key(1), None);
        assert_eq!(x11_button_to_hotkey_key(0), None);
        assert_eq!(x11_button_to_hotkey_key(42), None);

        // Negative cases: detail < 8 underflow and unknown evdev code.
        assert_eq!(x11_detail_to_key_input(0), None);
        assert_eq!(x11_detail_to_key_input(7), None);
        assert_eq!(x11_detail_to_key_input(9999), None);
    }

    #[test]
    fn linux_session_selector_prefers_wayland_then_x11_then_unavailable() {
        assert_eq!(
            select_linux_session(Some("wayland-0"), Some(":0")),
            LinuxSessionKind::WaylandPortal
        );
        assert_eq!(
            select_linux_session(Some("wayland-1"), None),
            LinuxSessionKind::WaylandPortal
        );
        assert_eq!(
            select_linux_session(None, Some(":0")),
            LinuxSessionKind::X11Xi2
        );
        assert_eq!(
            select_linux_session(Some("  "), Some(":1")),
            LinuxSessionKind::X11Xi2
        );
        assert_eq!(
            select_linux_session(Some(""), Some("  ")),
            LinuxSessionKind::Unavailable
        );
        assert_eq!(
            select_linux_session(None, None),
            LinuxSessionKind::Unavailable
        );
    }

    #[test]
    fn wayland_portal_trigger_formatting_and_v1_v2_rebind_state() {
        assert_eq!(
            format_xdg_preferred_trigger(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet::default(),
            }),
            Some("v".to_string())
        );
        assert_eq!(
            format_xdg_preferred_trigger(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyM,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    shift: true,
                    ..PlatformModifierSet::default()
                },
            }),
            Some("CTRL+SHIFT+m".to_string())
        );
        assert_eq!(
            format_xdg_preferred_trigger(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::F13,
                modifiers: PlatformModifierSet {
                    alt: true,
                    super_key: true,
                    ..PlatformModifierSet::default()
                },
            }),
            Some("ALT+LOGO+F13".to_string())
        );
        assert_eq!(
            format_xdg_preferred_trigger(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::Mouse4,
                modifiers: PlatformModifierSet::default(),
            }),
            None
        );

        // Negative cases: empty/malformed shortcut IDs and empty triggers are ignored.
        assert_eq!(parse_xdg_shortcut_id(""), None);
        assert_eq!(parse_xdg_shortcut_id("unknown_action"), None);
        assert_eq!(
            parse_bound_actions_from_portal([
                ("push_to_talk", "Ctrl+V"),
                ("toggle_mute", "   "),
                ("", "Ctrl+M"),
                ("bogus", "Ctrl+D"),
                ("toggle_deafen", "Ctrl+Shift+D"),
            ]),
            vec![
                PlatformHotkeyAction::PushToTalk,
                PlatformHotkeyAction::ToggleDeafen,
            ]
        );

        // Portal v2 lifecycle: initial ListShortcuts empty -> BindInCurrentSession -> ConfigureShortcutsV2.
        let mut v2 = WaylandPortalState::new(2);
        assert_eq!(
            v2.plan_configure_action(),
            PortalConfigureOp::BindInCurrentSession
        );
        assert_eq!(
            v2.on_list_shortcuts([]),
            PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: Vec::new(),
                needs_configuration: true,
            }
        );
        assert_eq!(
            v2.plan_configure_action(),
            PortalConfigureOp::BindInCurrentSession
        );
        assert_eq!(
            v2.on_bind_shortcuts([("push_to_talk", "V")]),
            PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![PlatformHotkeyAction::PushToTalk],
                needs_configuration: false,
            }
        );
        assert_eq!(
            v2.plan_configure_action(),
            PortalConfigureOp::ConfigureShortcutsV2
        );

        // Portal v1 lifecycle: after first bind -> RecreateSessionAndBind.
        let mut v1 = WaylandPortalState::new(1);
        assert_eq!(
            v1.plan_configure_action(),
            PortalConfigureOp::BindInCurrentSession
        );
        let _ = v1.on_list_shortcuts([("push_to_talk", "V")]);
        assert_eq!(
            v1.plan_configure_action(),
            PortalConfigureOp::RecreateSessionAndBind
        );

        // Recreating a v1 session while PTT is active emits ForcePttRelease.
        assert_eq!(
            v1.on_activated(WAYLAND_SHORTCUT_ID_PTT),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            v1.on_session_recreating(),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(v1.on_session_recreating().is_empty());

        // Removing Push-to-Talk in ShortcutsChanged while PTT is active emits ForcePttRelease.
        assert_eq!(
            v1.on_activated(WAYLAND_SHORTCUT_ID_PTT),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        let (status_still_bound, events_still_bound) =
            v1.on_shortcuts_changed([(WAYLAND_SHORTCUT_ID_PTT, "V")]);
        assert_eq!(
            status_still_bound,
            PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![PlatformHotkeyAction::PushToTalk],
                needs_configuration: false,
            }
        );
        assert!(events_still_bound.is_empty());

        let (status_removed, events_removed) =
            v1.on_shortcuts_changed([(WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M")]);
        assert_eq!(
            status_removed,
            PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![PlatformHotkeyAction::ToggleMute],
                needs_configuration: false,
            }
        );
        assert_eq!(events_removed, vec![PlatformHotkeyEvent::ForcePttRelease]);

        // Failsafe F4: pausing or losing portal connection while PTT is active emits ForcePttRelease.
        assert_eq!(
            v2.on_activated(WAYLAND_SHORTCUT_ID_PTT),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            v2.on_set_paused(true),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(v2.on_set_paused(false).is_empty());
        assert_eq!(
            v2.on_activated(WAYLAND_SHORTCUT_ID_PTT),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            v2.on_connection_lost(),
            vec![
                PlatformHotkeyEvent::ForcePttRelease,
                PlatformHotkeyEvent::StatusChanged(PlatformHotkeyBackendStatus::Unavailable),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_shared_pause_and_connection_lost_no_duplicates_or_leaked_events() {
        // Case A: connection lost emits exactly one ForcePttRelease and one Unavailable status.
        let shared = Arc::new(Mutex::new(WaylandShared {
            status: PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![PlatformHotkeyAction::PushToTalk],
                needs_configuration: false,
            },
            events: Vec::new(),
            ptt_active: true,
            paused: false,
        }));
        let mut state = WaylandPortalState::new(2);
        let _ = state.on_bind_shortcuts([(WAYLAND_SHORTCUT_ID_PTT, "V")]);
        let _ = state.on_activated(WAYLAND_SHORTCUT_ID_PTT);

        let events = state.on_connection_lost();
        push_wayland_events(&shared, events);
        // Even if mark_wayland_unavailable runs afterwards, status/PTT are already settled.
        mark_wayland_unavailable(&shared);

        let guard = shared.lock().unwrap();
        assert_eq!(guard.status, PlatformHotkeyBackendStatus::Unavailable);
        assert!(!guard.ptt_active);
        assert_eq!(
            guard.events,
            vec![
                PlatformHotkeyEvent::ForcePttRelease,
                PlatformHotkeyEvent::StatusChanged(PlatformHotkeyBackendStatus::Unavailable),
            ]
        );
        drop(guard);

        // Case B: set_paused(true) drops racing Activated events and does not duplicate ForcePttRelease.
        let shared = Arc::new(Mutex::new(WaylandShared {
            status: PlatformHotkeyBackendStatus::WaylandPortal {
                bound_actions: vec![
                    PlatformHotkeyAction::PushToTalk,
                    PlatformHotkeyAction::ToggleMute,
                ],
                needs_configuration: false,
            },
            events: Vec::new(),
            ptt_active: true,
            paused: false,
        }));
        let mut state = WaylandPortalState::new(2);
        let _ = state.on_bind_shortcuts([
            (WAYLAND_SHORTCUT_ID_PTT, "V"),
            (WAYLAND_SHORTCUT_ID_MUTE, "Ctrl+M"),
        ]);
        let _ = state.on_activated(WAYLAND_SHORTCUT_ID_PTT);

        apply_wayland_set_paused(&shared, true);

        let racing_mute = state.on_activated(WAYLAND_SHORTCUT_ID_MUTE);
        push_wayland_events(&shared, racing_mute);
        let racing_deactivated = state.on_deactivated(WAYLAND_SHORTCUT_ID_PTT);
        push_wayland_events(&shared, racing_deactivated);
        let pause_events = state.on_set_paused(true);
        push_wayland_events(&shared, pause_events);

        let guard = shared.lock().unwrap();
        assert!(!guard.ptt_active);
        assert_eq!(guard.events, vec![PlatformHotkeyEvent::ForcePttRelease]);
    }
}
