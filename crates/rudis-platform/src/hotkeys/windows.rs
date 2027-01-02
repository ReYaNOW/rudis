//! Windows global hotkey backend: `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks with a 100 ms
//! `GetAsyncKeyState` watchdog for Push-to-Talk failsafe release.
//!
//! Pure VK/scancode mapping tables and the watchdog evaluation function live at module scope so
//! unit tests run on every host OS. Live Win32 hook code is compiled only on `target_os = "windows"`.

use super::matcher::{HotkeyMatcher, ModifierKey};
use super::{PlatformHotkeyEvent, PlatformHotkeyKey};

#[cfg(target_os = "windows")]
use std::sync::atomic::AtomicU32;
#[cfg(any(target_os = "windows", test))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "windows", test))]
use std::sync::{Arc, Mutex, PoisonError};
#[cfg(target_os = "windows")]
use std::thread::JoinHandle;

#[cfg(target_os = "windows")]
use super::{
    GlobalHotkeyBackend, PlatformHotkeyBackendStatus, PlatformHotkeysConfig,
    UnavailableHotkeyBackend,
};
#[cfg(target_os = "windows")]
use crate::window_host::WindowHost;

pub(crate) const VK_XBUTTON1: u32 = 0x05;
pub(crate) const VK_XBUTTON2: u32 = 0x06;
pub(crate) const VK_SHIFT: u32 = 0x10;
pub(crate) const VK_CONTROL: u32 = 0x11;
pub(crate) const VK_MENU: u32 = 0x12;
pub(crate) const VK_LWIN: u32 = 0x5B;
pub(crate) const VK_RWIN: u32 = 0x5C;
pub(crate) const VK_LSHIFT: u32 = 0xA0;
pub(crate) const VK_RSHIFT: u32 = 0xA1;
pub(crate) const VK_LCONTROL: u32 = 0xA2;
pub(crate) const VK_RCONTROL: u32 = 0xA3;
pub(crate) const VK_LMENU: u32 = 0xA4;
pub(crate) const VK_RMENU: u32 = 0xA5;

/// Decoded Win32 keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Win32KeyInput {
    Key(PlatformHotkeyKey),
    Modifier(ModifierKey),
}

/// Maps a Win32 virtual-key code + hardware scan code + extended flag to a [`Win32KeyInput`].
#[must_use]
pub(crate) fn win32_key_to_input(vk: u32, scan: u32, extended: bool) -> Option<Win32KeyInput> {
    use PlatformHotkeyKey as K;
    use Win32KeyInput::{Key, Modifier};

    match vk {
        // Explicit left/right modifiers
        VK_LCONTROL => Some(Modifier(ModifierKey::LeftCtrl)),
        VK_RCONTROL => Some(Modifier(ModifierKey::RightCtrl)),
        VK_LMENU => Some(Modifier(ModifierKey::LeftAlt)),
        VK_RMENU => Some(Modifier(ModifierKey::RightAlt)),
        VK_LSHIFT => Some(Modifier(ModifierKey::LeftShift)),
        VK_RSHIFT => Some(Modifier(ModifierKey::RightShift)),
        VK_LWIN => Some(Modifier(ModifierKey::LeftSuper)),
        VK_RWIN => Some(Modifier(ModifierKey::RightSuper)),

        // Generic modifiers disambiguated by extended bit / scan code (0x36 = right shift)
        VK_CONTROL => Some(Modifier(if extended {
            ModifierKey::RightCtrl
        } else {
            ModifierKey::LeftCtrl
        })),
        VK_MENU => Some(Modifier(if extended {
            ModifierKey::RightAlt
        } else {
            ModifierKey::LeftAlt
        })),
        VK_SHIFT => Some(Modifier(if scan == 0x36 {
            ModifierKey::RightShift
        } else {
            ModifierKey::LeftShift
        })),

        // Letters A..Z (0x41..=0x5A)
        0x41 => Some(Key(K::KeyA)),
        0x42 => Some(Key(K::KeyB)),
        0x43 => Some(Key(K::KeyC)),
        0x44 => Some(Key(K::KeyD)),
        0x45 => Some(Key(K::KeyE)),
        0x46 => Some(Key(K::KeyF)),
        0x47 => Some(Key(K::KeyG)),
        0x48 => Some(Key(K::KeyH)),
        0x49 => Some(Key(K::KeyI)),
        0x4A => Some(Key(K::KeyJ)),
        0x4B => Some(Key(K::KeyK)),
        0x4C => Some(Key(K::KeyL)),
        0x4D => Some(Key(K::KeyM)),
        0x4E => Some(Key(K::KeyN)),
        0x4F => Some(Key(K::KeyO)),
        0x50 => Some(Key(K::KeyP)),
        0x51 => Some(Key(K::KeyQ)),
        0x52 => Some(Key(K::KeyR)),
        0x53 => Some(Key(K::KeyS)),
        0x54 => Some(Key(K::KeyT)),
        0x55 => Some(Key(K::KeyU)),
        0x56 => Some(Key(K::KeyV)),
        0x57 => Some(Key(K::KeyW)),
        0x58 => Some(Key(K::KeyX)),
        0x59 => Some(Key(K::KeyY)),
        0x5A => Some(Key(K::KeyZ)),

        // Digits 0..9 (0x30..=0x39)
        0x30 => Some(Key(K::Digit0)),
        0x31 => Some(Key(K::Digit1)),
        0x32 => Some(Key(K::Digit2)),
        0x33 => Some(Key(K::Digit3)),
        0x34 => Some(Key(K::Digit4)),
        0x35 => Some(Key(K::Digit5)),
        0x36 => Some(Key(K::Digit6)),
        0x37 => Some(Key(K::Digit7)),
        0x38 => Some(Key(K::Digit8)),
        0x39 => Some(Key(K::Digit9)),

        // Function keys F1..F24 (0x70..=0x87)
        0x70 => Some(Key(K::F1)),
        0x71 => Some(Key(K::F2)),
        0x72 => Some(Key(K::F3)),
        0x73 => Some(Key(K::F4)),
        0x74 => Some(Key(K::F5)),
        0x75 => Some(Key(K::F6)),
        0x76 => Some(Key(K::F7)),
        0x77 => Some(Key(K::F8)),
        0x78 => Some(Key(K::F9)),
        0x79 => Some(Key(K::F10)),
        0x7A => Some(Key(K::F11)),
        0x7B => Some(Key(K::F12)),
        0x7C => Some(Key(K::F13)),
        0x7D => Some(Key(K::F14)),
        0x7E => Some(Key(K::F15)),
        0x7F => Some(Key(K::F16)),
        0x80 => Some(Key(K::F17)),
        0x81 => Some(Key(K::F18)),
        0x82 => Some(Key(K::F19)),
        0x83 => Some(Key(K::F20)),
        0x84 => Some(Key(K::F21)),
        0x85 => Some(Key(K::F22)),
        0x86 => Some(Key(K::F23)),
        0x87 => Some(Key(K::F24)),

        // Whitespace & OEM punctuation
        0x20 => Some(Key(K::Space)),
        0x09 => Some(Key(K::Tab)),
        0xC0 => Some(Key(K::Backquote)),
        0xBD => Some(Key(K::Minus)),
        0xBB => Some(Key(K::Equal)),
        0xDB => Some(Key(K::BracketLeft)),
        0xDD => Some(Key(K::BracketRight)),
        0xDC => Some(Key(K::Backslash)),
        0xBA => Some(Key(K::Semicolon)),
        0xDE => Some(Key(K::Quote)),
        0xBC => Some(Key(K::Comma)),
        0xBE => Some(Key(K::Period)),
        0xBF => Some(Key(K::Slash)),

        // Navigation & editing
        0x26 => Some(Key(K::ArrowUp)),
        0x28 => Some(Key(K::ArrowDown)),
        0x25 => Some(Key(K::ArrowLeft)),
        0x27 => Some(Key(K::ArrowRight)),
        0x2D => Some(Key(K::Insert)),
        0x2E => Some(Key(K::Delete)),
        0x24 => Some(Key(K::Home)),
        0x23 => Some(Key(K::End)),
        0x21 => Some(Key(K::PageUp)),
        0x22 => Some(Key(K::PageDown)),

        // Numpad 0..9 (0x60..=0x69)
        0x60 => Some(Key(K::Numpad0)),
        0x61 => Some(Key(K::Numpad1)),
        0x62 => Some(Key(K::Numpad2)),
        0x63 => Some(Key(K::Numpad3)),
        0x64 => Some(Key(K::Numpad4)),
        0x65 => Some(Key(K::Numpad5)),
        0x66 => Some(Key(K::Numpad6)),
        0x67 => Some(Key(K::Numpad7)),
        0x68 => Some(Key(K::Numpad8)),
        0x69 => Some(Key(K::Numpad9)),

        0x14 => Some(Key(K::CapsLock)),
        0x13 => Some(Key(K::Pause)),
        VK_XBUTTON1 => Some(Key(K::Mouse4)),
        VK_XBUTTON2 => Some(Key(K::Mouse5)),

        _ => None,
    }
}

/// Maps a [`PlatformHotkeyKey`] to its Win32 virtual-key code (for round-trip tests and
/// `GetAsyncKeyState` watchdog polling).
#[must_use]
pub(crate) fn hotkey_key_to_win32_vk(key: PlatformHotkeyKey) -> Option<u32> {
    use PlatformHotkeyKey as K;

    Some(match key {
        K::KeyA => 0x41,
        K::KeyB => 0x42,
        K::KeyC => 0x43,
        K::KeyD => 0x44,
        K::KeyE => 0x45,
        K::KeyF => 0x46,
        K::KeyG => 0x47,
        K::KeyH => 0x48,
        K::KeyI => 0x49,
        K::KeyJ => 0x4A,
        K::KeyK => 0x4B,
        K::KeyL => 0x4C,
        K::KeyM => 0x4D,
        K::KeyN => 0x4E,
        K::KeyO => 0x4F,
        K::KeyP => 0x50,
        K::KeyQ => 0x51,
        K::KeyR => 0x52,
        K::KeyS => 0x53,
        K::KeyT => 0x54,
        K::KeyU => 0x55,
        K::KeyV => 0x56,
        K::KeyW => 0x57,
        K::KeyX => 0x58,
        K::KeyY => 0x59,
        K::KeyZ => 0x5A,
        K::Digit0 => 0x30,
        K::Digit1 => 0x31,
        K::Digit2 => 0x32,
        K::Digit3 => 0x33,
        K::Digit4 => 0x34,
        K::Digit5 => 0x35,
        K::Digit6 => 0x36,
        K::Digit7 => 0x37,
        K::Digit8 => 0x38,
        K::Digit9 => 0x39,
        K::F1 => 0x70,
        K::F2 => 0x71,
        K::F3 => 0x72,
        K::F4 => 0x73,
        K::F5 => 0x74,
        K::F6 => 0x75,
        K::F7 => 0x76,
        K::F8 => 0x77,
        K::F9 => 0x78,
        K::F10 => 0x79,
        K::F11 => 0x7A,
        K::F12 => 0x7B,
        K::F13 => 0x7C,
        K::F14 => 0x7D,
        K::F15 => 0x7E,
        K::F16 => 0x7F,
        K::F17 => 0x80,
        K::F18 => 0x81,
        K::F19 => 0x82,
        K::F20 => 0x83,
        K::F21 => 0x84,
        K::F22 => 0x85,
        K::F23 => 0x86,
        K::F24 => 0x87,
        K::Space => 0x20,
        K::Tab => 0x09,
        K::Backquote => 0xC0,
        K::Minus => 0xBD,
        K::Equal => 0xBB,
        K::BracketLeft => 0xDB,
        K::BracketRight => 0xDD,
        K::Backslash => 0xDC,
        K::Semicolon => 0xBA,
        K::Quote => 0xDE,
        K::Comma => 0xBC,
        K::Period => 0xBE,
        K::Slash => 0xBF,
        K::ArrowUp => 0x26,
        K::ArrowDown => 0x28,
        K::ArrowLeft => 0x25,
        K::ArrowRight => 0x27,
        K::Insert => 0x2D,
        K::Delete => 0x2E,
        K::Home => 0x24,
        K::End => 0x23,
        K::PageUp => 0x21,
        K::PageDown => 0x22,
        K::Numpad0 => 0x60,
        K::Numpad1 => 0x61,
        K::Numpad2 => 0x62,
        K::Numpad3 => 0x63,
        K::Numpad4 => 0x64,
        K::Numpad5 => 0x65,
        K::Numpad6 => 0x66,
        K::Numpad7 => 0x67,
        K::Numpad8 => 0x68,
        K::Numpad9 => 0x69,
        K::CapsLock => 0x14,
        K::Pause => 0x13,
        K::Mouse4 => VK_XBUTTON1,
        K::Mouse5 => VK_XBUTTON2,
    })
}

/// Maps the high word of `MSLLHOOKSTRUCT.mouseData` (`XBUTTON1` = 1, `XBUTTON2` = 2) to a mouse key.
#[must_use]
pub(crate) fn win32_xbutton_to_hotkey_key(xbutton: u16) -> Option<PlatformHotkeyKey> {
    match xbutton {
        1 => Some(PlatformHotkeyKey::Mouse4),
        2 => Some(PlatformHotkeyKey::Mouse5),
        _ => None,
    }
}

/// Pure 100 ms Push-to-Talk watchdog check shared by the Windows `GetAsyncKeyState` timer and
/// unit tests.
///
/// If PTT is active and either the primary key or any required modifier of the PTT chord is no
/// longer physically held, runs `matcher.failsafe_reset()` and returns the resulting events
/// (including [`PlatformHotkeyEvent::ForcePttRelease`]).
pub(crate) fn evaluate_ptt_watchdog(
    matcher: &mut HotkeyMatcher,
    mut is_vk_down: impl FnMut(u32) -> bool,
) -> Vec<PlatformHotkeyEvent> {
    if !matcher.is_ptt_active() {
        return Vec::new();
    }
    let Some(binding) = matcher.config().push_to_talk else {
        return matcher.failsafe_reset();
    };
    let Some(primary_vk) = hotkey_key_to_win32_vk(binding.key) else {
        return matcher.failsafe_reset();
    };
    if !is_vk_down(primary_vk) {
        return matcher.failsafe_reset();
    }
    let mods = binding.modifiers;
    if mods.ctrl && !(is_vk_down(VK_LCONTROL) || is_vk_down(VK_RCONTROL)) {
        return matcher.failsafe_reset();
    }
    if mods.alt && !(is_vk_down(VK_LMENU) || is_vk_down(VK_RMENU)) {
        return matcher.failsafe_reset();
    }
    if mods.shift && !(is_vk_down(VK_LSHIFT) || is_vk_down(VK_RSHIFT)) {
        return matcher.failsafe_reset();
    }
    if mods.super_key && !(is_vk_down(VK_LWIN) || is_vk_down(VK_RWIN)) {
        return matcher.failsafe_reset();
    }
    Vec::new()
}

#[cfg(any(target_os = "windows", test))]
const RAW_HOOK_QUEUE_CAPACITY: usize = 256;

#[cfg(target_os = "windows")]
const WINDOWS_BACKEND_NAME: &str = "windows-ll-hooks";
#[cfg(target_os = "windows")]
const WATCHDOG_INTERVAL_MS: u32 = 100;
#[cfg(target_os = "windows")]
const WM_APP_SYNC_HOOKS: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 1;

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawWinEvent {
    KeyDown(Win32KeyInput),
    KeyUp(Win32KeyInput),
}

#[cfg(any(target_os = "windows", test))]
struct RawHookSender {
    tx: std::sync::mpsc::SyncSender<RawWinEvent>,
    needs_reset: Arc<AtomicBool>,
}

#[cfg(any(target_os = "windows", test))]
impl RawHookSender {
    fn push(&self, event: RawWinEvent) {
        match self.tx.try_send(event) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                // Never block inside WH_KEYBOARD_LL / WH_MOUSE_LL; flag overflow so the consumer
                // discards the partial burst and resets any stuck keys/modifiers.
                self.needs_reset.store(true, Ordering::Release);
            }
        }
    }
}

#[cfg(any(target_os = "windows", test))]
struct RawHookReceiver {
    rx: std::sync::mpsc::Receiver<RawWinEvent>,
    needs_reset: Arc<AtomicBool>,
    capacity: usize,
}

#[cfg(any(target_os = "windows", test))]
impl RawHookReceiver {
    fn drain_into(
        &mut self,
        matcher: &mut HotkeyMatcher,
        events: &mut Vec<PlatformHotkeyEvent>,
        dispatch: &HookDispatchSlot,
    ) {
        let limit = self.capacity.max(1);
        let mut overflowed =
            self.needs_reset.swap(false, Ordering::AcqRel) || dispatch.take_dropped();

        if !overflowed {
            let mut processed = 0usize;
            while processed < limit {
                let Ok(raw) = self.rx.try_recv() else {
                    break;
                };
                let out = match raw {
                    RawWinEvent::KeyDown(Win32KeyInput::Key(k)) => matcher.on_key_down(k),
                    RawWinEvent::KeyDown(Win32KeyInput::Modifier(m)) => matcher.on_modifier_down(m),
                    RawWinEvent::KeyUp(Win32KeyInput::Key(k)) => matcher.on_key_up(k),
                    RawWinEvent::KeyUp(Win32KeyInput::Modifier(m)) => matcher.on_modifier_up(m),
                };
                events.extend(out);
                processed += 1;
            }

            if processed == limit && self.rx.try_recv().is_ok() {
                overflowed = true;
            }
            if self.needs_reset.swap(false, Ordering::AcqRel) || dispatch.take_dropped() {
                overflowed = true;
            }
        }

        if overflowed {
            // Discard stale buffered events whose matching KeyUp may have been dropped, then
            // reset matcher state so no key or modifier remains stuck.
            for _ in 0..limit {
                if self.rx.try_recv().is_err() {
                    break;
                }
            }
            let _ = self.needs_reset.swap(false, Ordering::AcqRel);
            let _ = dispatch.take_dropped();
            events.extend(matcher.failsafe_reset());
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn raw_hook_channel(capacity: usize) -> (RawHookSender, RawHookReceiver) {
    let cap = capacity.max(1);
    let (tx, rx) = std::sync::mpsc::sync_channel(cap);
    let needs_reset = Arc::new(AtomicBool::new(false));
    (
        RawHookSender {
            tx,
            needs_reset: Arc::clone(&needs_reset),
        },
        RawHookReceiver {
            rx,
            needs_reset,
            capacity: cap,
        },
    )
}

#[cfg(any(target_os = "windows", test))]
struct HookSenderSlot {
    generation: u64,
    tx: Option<RawHookSender>,
}

#[cfg(any(target_os = "windows", test))]
struct HookDispatchSlot {
    slot: Mutex<HookSenderSlot>,
    dropped_while_locked: AtomicBool,
}

#[cfg(any(target_os = "windows", test))]
impl HookDispatchSlot {
    const fn new() -> Self {
        Self {
            slot: Mutex::new(HookSenderSlot {
                generation: 0,
                tx: None,
            }),
            dropped_while_locked: AtomicBool::new(false),
        }
    }

    fn install(&self, tx: RawHookSender) -> u64 {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        slot.generation = slot.generation.wrapping_add(1);
        slot.tx = Some(tx);
        self.dropped_while_locked.store(false, Ordering::Release);
        slot.generation
    }

    fn uninstall(&self, generation: u64) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.generation == generation {
            slot.tx = None;
        }
    }

    fn push(&self, event: RawWinEvent) {
        match self.slot.try_lock() {
            Ok(guard) => {
                if let Some(tx) = guard.tx.as_ref() {
                    tx.push(event);
                }
            }
            Err(_) => {
                // Never block inside the low-level hook; record the drop lock-free so the
                // consumer resets stuck key/modifier state on the next drain.
                self.dropped_while_locked.store(true, Ordering::Release);
            }
        }
    }

    fn take_dropped(&self) -> bool {
        self.dropped_while_locked.swap(false, Ordering::AcqRel)
    }
}

#[cfg(target_os = "windows")]
static HOOK_DISPATCH_SLOT: HookDispatchSlot = HookDispatchSlot::new();

#[cfg(target_os = "windows")]
fn push_raw_hook_event(event: RawWinEvent) {
    HOOK_DISPATCH_SLOT.push(event);
}

#[cfg(target_os = "windows")]
fn config_uses_mouse_buttons(cfg: &PlatformHotkeysConfig) -> bool {
    [cfg.push_to_talk, cfg.toggle_mute, cfg.toggle_deafen]
        .into_iter()
        .flatten()
        .any(|b| matches!(b.key, PlatformHotkeyKey::Mouse4 | PlatformHotkeyKey::Mouse5))
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn keyboard_hook_proc(
    ncode: i32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, WM_KEYDOWN, WM_KEYUP,
        WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    if ncode == HC_ACTION as i32 && lparam != 0 {
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let extended = (info.flags & LLKHF_EXTENDED) != 0;
        if let Some(input) = win32_key_to_input(info.vkCode, info.scanCode, extended) {
            match wparam as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => push_raw_hook_event(RawWinEvent::KeyDown(input)),
                WM_KEYUP | WM_SYSKEYUP => push_raw_hook_event(RawWinEvent::KeyUp(input)),
                _ => {}
            }
        }
    }

    unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn mouse_hook_proc(
    ncode: i32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, MSLLHOOKSTRUCT, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    if ncode == HC_ACTION as i32 && lparam != 0 {
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let xbutton = ((info.mouseData >> 16) & 0xFFFF) as u16;
        if let Some(key) = win32_xbutton_to_hotkey_key(xbutton) {
            match wparam as u32 {
                WM_XBUTTONDOWN => {
                    push_raw_hook_event(RawWinEvent::KeyDown(Win32KeyInput::Key(key)))
                }
                WM_XBUTTONUP => push_raw_hook_event(RawWinEvent::KeyUp(Win32KeyInput::Key(key))),
                _ => {}
            }
        }
    }

    unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
}

#[cfg(target_os = "windows")]
struct WindowsShared {
    matcher: HotkeyMatcher,
    status: PlatformHotkeyBackendStatus,
    events: Vec<PlatformHotkeyEvent>,
    raw_rx: RawHookReceiver,
}

#[cfg(target_os = "windows")]
impl WindowsShared {
    fn drain_raw_into_matcher(&mut self) {
        self.raw_rx
            .drain_into(&mut self.matcher, &mut self.events, &HOOK_DISPATCH_SLOT);
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn create_backend(config: PlatformHotkeysConfig) -> Box<dyn GlobalHotkeyBackend> {
    match WindowsHotkeyBackend::try_new(config) {
        Some(backend) => Box::new(backend),
        None => Box::new(UnavailableHotkeyBackend),
    }
}

#[cfg(target_os = "windows")]
struct WindowsHotkeyBackend {
    shared: Arc<Mutex<WindowsShared>>,
    thread_id: Arc<AtomicU32>,
    stop_requested: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl WindowsHotkeyBackend {
    fn try_new(config: PlatformHotkeysConfig) -> Option<Self> {
        let (raw_tx, raw_rx) = raw_hook_channel(RAW_HOOK_QUEUE_CAPACITY);
        let generation = HOOK_DISPATCH_SLOT.install(raw_tx);

        let status = PlatformHotkeyBackendStatus::Active {
            backend: WINDOWS_BACKEND_NAME.to_string(),
            bound_actions: config.bound_actions(),
        };
        let shared = Arc::new(Mutex::new(WindowsShared {
            matcher: HotkeyMatcher::new(config),
            status,
            events: Vec::new(),
            raw_rx,
        }));
        let thread_id = Arc::new(AtomicU32::new(0));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);

        let thread_shared = Arc::clone(&shared);
        let thread_tid = Arc::clone(&thread_id);
        let thread_stop = Arc::clone(&stop_requested);
        let Ok(worker) = crate::spawn_named("rudis-hotkeys-win", move || {
            run_windows_hook_loop(thread_shared, thread_tid, thread_stop, ready_tx, generation);
        }) else {
            HOOK_DISPATCH_SLOT.uninstall(generation);
            return None;
        };

        match ready_rx.recv() {
            Ok(true) => Some(Self {
                shared,
                thread_id,
                stop_requested,
                worker: Some(worker),
            }),
            _ => {
                crate::reap_unit_thread(worker);
                None
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsHotkeyBackend {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        self.stop_requested.store(true, Ordering::Release);
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(handle) = self.worker.take() {
            crate::reap_unit_thread(handle);
        }
    }
}

#[cfg(target_os = "windows")]
impl GlobalHotkeyBackend for WindowsHotkeyBackend {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig) {
        use windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

        {
            let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain_raw_into_matcher();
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

        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_APP_SYNC_HOOKS, 0, 0);
            }
        }
    }

    fn set_paused(&mut self, paused: bool) {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard.drain_raw_into_matcher();
        let events = guard.matcher.set_paused(paused);
        guard.events.extend(events);
    }

    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent> {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard.drain_raw_into_matcher();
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

#[cfg(target_os = "windows")]
fn run_windows_hook_loop(
    shared: Arc<Mutex<WindowsShared>>,
    thread_id: Arc<AtomicU32>,
    stop_requested: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
    generation: u64,
) {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, HHOOK, KillTimer, MSG, PM_NOREMOVE, PeekMessageW, SetTimer,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
        WM_TIMER,
    };

    let tid = unsafe { GetCurrentThreadId() };
    thread_id.store(tid, Ordering::Release);

    let kb_hook: HHOOK = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_hook_proc),
            std::ptr::null_mut(),
            0,
        )
    };
    if kb_hook.is_null() {
        HOOK_DISPATCH_SLOT.uninstall(generation);
        let _ = ready_tx.send(false);
        return;
    }

    let need_mouse = {
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        config_uses_mouse_buttons(guard.matcher.config())
    };
    let mut mouse_hook: HHOOK = if need_mouse {
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), std::ptr::null_mut(), 0) }
    } else {
        std::ptr::null_mut()
    };

    let timer_id = unsafe { SetTimer(std::ptr::null_mut(), 0, WATCHDOG_INTERVAL_MS, None) };
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // Force creation of the Win32 thread message queue before signaling readiness so an immediate
    // `PostThreadMessageW` from `Drop` or `update_config` cannot fail with
    // `ERROR_INVALID_THREAD_ID`.
    unsafe {
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    let _ = ready_tx.send(true);

    loop {
        if stop_requested.load(Ordering::Acquire) {
            break;
        }
        let res = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if res < 0 {
            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain_raw_into_matcher();
            let failsafe_events = guard.matcher.failsafe_reset();
            guard.events.extend(failsafe_events);
            if guard.status != PlatformHotkeyBackendStatus::Unavailable {
                guard.status = PlatformHotkeyBackendStatus::Unavailable;
                guard.events.push(PlatformHotkeyEvent::StatusChanged(
                    PlatformHotkeyBackendStatus::Unavailable,
                ));
            }
            break;
        }
        if res == 0 || stop_requested.load(Ordering::Acquire) {
            break;
        }
        if msg.message == WM_TIMER {
            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain_raw_into_matcher();
            let watchdog_events = evaluate_ptt_watchdog(&mut guard.matcher, |vk| {
                let state = unsafe { GetAsyncKeyState(vk as i32) };
                (state as u16 & 0x8000) != 0
            });
            guard.events.extend(watchdog_events);
        } else if msg.message == WM_APP_SYNC_HOOKS {
            let want_mouse = {
                let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                config_uses_mouse_buttons(guard.matcher.config())
            };
            if want_mouse && mouse_hook.is_null() {
                mouse_hook = unsafe {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), std::ptr::null_mut(), 0)
                };
            } else if !want_mouse && !mouse_hook.is_null() {
                unsafe {
                    UnhookWindowsHookEx(mouse_hook);
                }
                mouse_hook = std::ptr::null_mut();
            }
        } else {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    if timer_id != 0 {
        unsafe {
            KillTimer(std::ptr::null_mut(), timer_id);
        }
    }
    if !mouse_hook.is_null() {
        unsafe {
            UnhookWindowsHookEx(mouse_hook);
        }
    }
    unsafe {
        UnhookWindowsHookEx(kb_hook);
    }
    HOOK_DISPATCH_SLOT.uninstall(generation);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::{
        PlatformHotkeyAction, PlatformHotkeyBinding, PlatformHotkeysConfig, PlatformModifierSet,
    };

    #[test]
    fn windows_vk_scancode_mapping_roundtrip() {
        use PlatformHotkeyKey as K;

        let all_keys = [
            K::KeyA,
            K::KeyB,
            K::KeyC,
            K::KeyD,
            K::KeyE,
            K::KeyF,
            K::KeyG,
            K::KeyH,
            K::KeyI,
            K::KeyJ,
            K::KeyK,
            K::KeyL,
            K::KeyM,
            K::KeyN,
            K::KeyO,
            K::KeyP,
            K::KeyQ,
            K::KeyR,
            K::KeyS,
            K::KeyT,
            K::KeyU,
            K::KeyV,
            K::KeyW,
            K::KeyX,
            K::KeyY,
            K::KeyZ,
            K::Digit0,
            K::Digit1,
            K::Digit2,
            K::Digit3,
            K::Digit4,
            K::Digit5,
            K::Digit6,
            K::Digit7,
            K::Digit8,
            K::Digit9,
            K::F1,
            K::F2,
            K::F3,
            K::F4,
            K::F5,
            K::F6,
            K::F7,
            K::F8,
            K::F9,
            K::F10,
            K::F11,
            K::F12,
            K::F13,
            K::F14,
            K::F15,
            K::F16,
            K::F17,
            K::F18,
            K::F19,
            K::F20,
            K::F21,
            K::F22,
            K::F23,
            K::F24,
            K::Space,
            K::Tab,
            K::Backquote,
            K::Minus,
            K::Equal,
            K::BracketLeft,
            K::BracketRight,
            K::Backslash,
            K::Semicolon,
            K::Quote,
            K::Comma,
            K::Period,
            K::Slash,
            K::ArrowUp,
            K::ArrowDown,
            K::ArrowLeft,
            K::ArrowRight,
            K::Insert,
            K::Delete,
            K::Home,
            K::End,
            K::PageUp,
            K::PageDown,
            K::Numpad0,
            K::Numpad1,
            K::Numpad2,
            K::Numpad3,
            K::Numpad4,
            K::Numpad5,
            K::Numpad6,
            K::Numpad7,
            K::Numpad8,
            K::Numpad9,
            K::CapsLock,
            K::Pause,
            K::Mouse4,
            K::Mouse5,
        ];

        for key in all_keys {
            let vk = hotkey_key_to_win32_vk(key).expect("every PlatformHotkeyKey has a Win32 VK");
            assert_eq!(
                win32_key_to_input(vk, 0, false),
                Some(Win32KeyInput::Key(key))
            );
        }

        // Generic modifier disambiguation via extended flag / scan code.
        assert_eq!(
            win32_key_to_input(VK_CONTROL, 0x1D, false),
            Some(Win32KeyInput::Modifier(ModifierKey::LeftCtrl))
        );
        assert_eq!(
            win32_key_to_input(VK_CONTROL, 0x1D, true),
            Some(Win32KeyInput::Modifier(ModifierKey::RightCtrl))
        );
        assert_eq!(
            win32_key_to_input(VK_SHIFT, 0x2A, false),
            Some(Win32KeyInput::Modifier(ModifierKey::LeftShift))
        );
        assert_eq!(
            win32_key_to_input(VK_SHIFT, 0x36, false),
            Some(Win32KeyInput::Modifier(ModifierKey::RightShift))
        );

        // XBUTTON1 / XBUTTON2 side mouse buttons.
        assert_eq!(
            win32_xbutton_to_hotkey_key(1),
            Some(PlatformHotkeyKey::Mouse4)
        );
        assert_eq!(
            win32_xbutton_to_hotkey_key(2),
            Some(PlatformHotkeyKey::Mouse5)
        );
        assert_eq!(win32_xbutton_to_hotkey_key(0), None);
        assert_eq!(win32_xbutton_to_hotkey_key(3), None);

        // Negative cases: unknown VK codes.
        assert_eq!(win32_key_to_input(0x00, 0, false), None);
        assert_eq!(win32_key_to_input(0xFF, 0, false), None);
    }

    #[test]
    fn watchdog_timeout_emits_force_ptt_release() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            }),
            ..PlatformHotkeysConfig::default()
        });

        // Not active yet -> watchdog is a no-op.
        assert!(evaluate_ptt_watchdog(&mut matcher, |_| false).is_empty());

        // Press Ctrl+V to activate PTT.
        let _ = matcher.on_modifier_down(ModifierKey::LeftCtrl);
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );

        // Both V (0x56) and LeftCtrl are still physically held -> stays active.
        assert!(
            evaluate_ptt_watchdog(&mut matcher, |vk| vk == 0x56 || vk == VK_LCONTROL).is_empty()
        );
        assert!(matcher.is_ptt_active());

        // Primary key V was released across UAC/UIPI boundary -> ForcePttRelease.
        assert_eq!(
            evaluate_ptt_watchdog(&mut matcher, |vk| vk == VK_LCONTROL),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());

        // Re-activate Ctrl+V, then lose the required Ctrl modifier -> ForcePttRelease.
        let _ = matcher.on_modifier_down(ModifierKey::RightCtrl);
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            evaluate_ptt_watchdog(&mut matcher, |vk| vk == 0x56),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());
    }

    #[test]
    fn hook_dispatch_try_lock_contention_drops_key_up_without_sticking_modifiers_or_ptt() {
        let dispatch = HookDispatchSlot::new();
        let (tx, mut rx) = raw_hook_channel(RAW_HOOK_QUEUE_CAPACITY);
        let generation = dispatch.install(tx);

        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            }),
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyM,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_deafen: None,
        });
        let mut events = Vec::new();

        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Modifier(
            ModifierKey::LeftCtrl,
        )));
        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyV,
        )));
        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(
            events,
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());
        assert!(matcher.modifiers().ctrl);
        events.clear();

        // Simulate try_lock contention while KeyUp events arrive in the low-level hook.
        {
            let _held_lock = dispatch
                .slot
                .lock()
                .expect("lock hook slot for contention test");
            dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Key(
                PlatformHotkeyKey::KeyV,
            )));
            dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Modifier(
                ModifierKey::LeftCtrl,
            )));
        }

        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(events, vec![PlatformHotkeyEvent::ForcePttRelease]);
        assert!(!matcher.is_ptt_active());
        assert!(matcher.modifiers().is_empty());
        events.clear();

        // Unmodified ToggleMute still triggers cleanly, proving LeftCtrl is not stuck.
        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyM,
        )));
        dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyM,
        )));
        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(
            events,
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );

        dispatch.uninstall(generation);
        let slot = dispatch.slot.lock().expect("lock after uninstall");
        assert!(slot.tx.is_none());
    }

    #[test]
    fn bounded_hook_queue_overflow_resets_stuck_keys_and_modifiers() {
        let dispatch = HookDispatchSlot::new();
        let (tx, mut rx) = raw_hook_channel(4);
        let _generation = dispatch.install(tx);

        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            }),
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyM,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_deafen: None,
        });
        let mut events = Vec::new();

        // Activate PTT with Ctrl+V.
        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Modifier(
            ModifierKey::LeftCtrl,
        )));
        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyV,
        )));
        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(
            events,
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());
        assert!(matcher.modifiers().ctrl);
        events.clear();

        // Fill the bounded queue to capacity, then push KeyUp events that overflow and get dropped.
        for _ in 0..4 {
            dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Key(
                PlatformHotkeyKey::KeyA,
            )));
        }
        dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyV,
        )));
        dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Modifier(
            ModifierKey::LeftCtrl,
        )));

        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(events, vec![PlatformHotkeyEvent::ForcePttRelease]);
        assert!(!matcher.is_ptt_active());
        assert!(matcher.modifiers().is_empty());
        events.clear();

        // Subsequent unmodified hotkey works, confirming neither KeyV/KeyA nor LeftCtrl is stuck.
        dispatch.push(RawWinEvent::KeyDown(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyM,
        )));
        dispatch.push(RawWinEvent::KeyUp(Win32KeyInput::Key(
            PlatformHotkeyKey::KeyM,
        )));
        rx.drain_into(&mut matcher, &mut events, &dispatch);
        assert_eq!(
            events,
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_hotkey_backend_lifecycle_and_rapid_drop_no_deadlock() {
        use std::time::{Duration, Instant};

        let ptt_keys = [PlatformHotkeyKey::Mouse4, PlatformHotkeyKey::KeyV];
        let start = Instant::now();
        let deadline = start + Duration::from_secs(10);

        for iteration in 0..10usize {
            let initial_config = PlatformHotkeysConfig {
                push_to_talk: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyV,
                    modifiers: PlatformModifierSet::default(),
                }),
                toggle_mute: None,
                toggle_deafen: None,
            };

            let Some(mut backend) = WindowsHotkeyBackend::try_new(initial_config) else {
                panic!("WindowsHotkeyBackend::try_new returned None on iteration {iteration}");
            };

            assert_eq!(
                backend.status(),
                PlatformHotkeyBackendStatus::Active {
                    backend: WINDOWS_BACKEND_NAME.to_string(),
                    bound_actions: vec![PlatformHotkeyAction::PushToTalk],
                }
            );

            // Exercise live config updates across both keyboard-only and mouse-hook bindings.
            let updated_config = PlatformHotkeysConfig {
                push_to_talk: Some(PlatformHotkeyBinding {
                    key: ptt_keys[iteration & 1],
                    modifiers: PlatformModifierSet {
                        ctrl: true,
                        ..PlatformModifierSet::default()
                    },
                }),
                toggle_mute: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyM,
                    modifiers: PlatformModifierSet {
                        ctrl: true,
                        shift: true,
                        ..PlatformModifierSet::default()
                    },
                }),
                toggle_deafen: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyD,
                    modifiers: PlatformModifierSet {
                        ctrl: true,
                        shift: true,
                        ..PlatformModifierSet::default()
                    },
                }),
            };
            backend.update_config(updated_config);
            assert_eq!(
                backend.status(),
                PlatformHotkeyBackendStatus::Active {
                    backend: WINDOWS_BACKEND_NAME.to_string(),
                    bound_actions: vec![
                        PlatformHotkeyAction::PushToTalk,
                        PlatformHotkeyAction::ToggleMute,
                        PlatformHotkeyAction::ToggleDeafen,
                    ],
                }
            );

            backend.set_paused(true);
            backend.set_paused(false);
            let events = backend.poll_events();
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    PlatformHotkeyEvent::StatusChanged(PlatformHotkeyBackendStatus::Active {
                        bound_actions,
                        ..
                    }) if bound_actions.len() == 3
                )),
                "update_config should emit StatusChanged with all 3 bound actions"
            );

            // Detach the worker handle right before Drop so we observe actual thread exit
            // instead of hiding a hung thread inside the background reaper.
            let worker = backend
                .worker
                .take()
                .expect("WindowsHotkeyBackend should own a live worker thread");
            drop(backend);

            while !worker.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "WindowsHotkeyBackend worker thread did not exit within 10s on iteration {iteration}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            worker
                .join()
                .expect("WindowsHotkeyBackend worker thread should exit cleanly");
        }

        assert!(
            start.elapsed() < Duration::from_secs(10),
            "10 WindowsHotkeyBackend create/update/drop cycles took {:?}",
            start.elapsed()
        );
        let slot = HOOK_DISPATCH_SLOT
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            slot.tx.is_none(),
            "hook sender slot should be cleared after final worker exits"
        );
    }
}
