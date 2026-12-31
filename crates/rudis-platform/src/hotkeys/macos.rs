//! macOS global hotkey backend: `CGPreflightListenEventAccess` + `CGEventTap` via direct
//! CoreGraphics / CoreFoundation FFI.
//!
//! Pure `CGKeyCode` / `otherMouse` mapping tables and tap-timeout failsafe helpers live at module
//! scope so unit tests run on every host OS. Live CoreGraphics FFI is compiled only on
//! `target_os = "macos"`.

use super::matcher::{HotkeyMatcher, ModifierKey};
use super::{PlatformHotkeyAction, PlatformHotkeyEvent, PlatformHotkeyKey, PlatformHotkeysConfig};

#[cfg(target_os = "macos")]
use std::ffi::c_void;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicPtr, Ordering};
#[cfg(target_os = "macos")]
use std::sync::{Arc, Mutex, PoisonError};
#[cfg(target_os = "macos")]
use std::thread::JoinHandle;

#[cfg(target_os = "macos")]
use super::{GlobalHotkeyBackend, PlatformHotkeyBackendStatus};
#[cfg(target_os = "macos")]
use crate::window_host::WindowHost;

pub(crate) const CG_EVENT_FLAG_MASK_ALPHA_SHIFT: u64 = 1 << 16;
pub(crate) const CG_EVENT_FLAG_MASK_SHIFT: u64 = 1 << 17;
pub(crate) const CG_EVENT_FLAG_MASK_CONTROL: u64 = 1 << 18;
pub(crate) const CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 1 << 19;
pub(crate) const CG_EVENT_FLAG_MASK_COMMAND: u64 = 1 << 20;

pub(crate) const NX_DEVICELCTLKEYMASK: u64 = 0x0001;
pub(crate) const NX_DEVICELSHIFTKEYMASK: u64 = 0x0002;
pub(crate) const NX_DEVICERSHIFTKEYMASK: u64 = 0x0004;
pub(crate) const NX_DEVICELCMDKEYMASK: u64 = 0x0008;
pub(crate) const NX_DEVICERCMDKEYMASK: u64 = 0x0010;
pub(crate) const NX_DEVICELALTKEYMASK: u64 = 0x0020;
pub(crate) const NX_DEVICERALTKEYMASK: u64 = 0x0040;
pub(crate) const NX_DEVICERCTLKEYMASK: u64 = 0x2000;

/// Decoded macOS `CGKeyCode` input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacosKeyInput {
    Key(PlatformHotkeyKey),
    Modifier(ModifierKey),
}

/// Maps a macOS hardware-positional `CGKeyCode` (`kVK_*`) to a [`MacosKeyInput`].
#[must_use]
pub(crate) fn cgkeycode_to_key_input(keycode: u16) -> Option<MacosKeyInput> {
    use MacosKeyInput::{Key, Modifier};
    use PlatformHotkeyKey as K;

    match keycode {
        // Modifiers
        0x3B => Some(Modifier(ModifierKey::LeftCtrl)),
        0x3E => Some(Modifier(ModifierKey::RightCtrl)),
        0x3A => Some(Modifier(ModifierKey::LeftAlt)),
        0x3D => Some(Modifier(ModifierKey::RightAlt)),
        0x38 => Some(Modifier(ModifierKey::LeftShift)),
        0x3C => Some(Modifier(ModifierKey::RightShift)),
        0x37 => Some(Modifier(ModifierKey::LeftSuper)),
        0x36 => Some(Modifier(ModifierKey::RightSuper)),

        // Letters (ANSI positional)
        0x00 => Some(Key(K::KeyA)),
        0x0B => Some(Key(K::KeyB)),
        0x08 => Some(Key(K::KeyC)),
        0x02 => Some(Key(K::KeyD)),
        0x0E => Some(Key(K::KeyE)),
        0x03 => Some(Key(K::KeyF)),
        0x05 => Some(Key(K::KeyG)),
        0x04 => Some(Key(K::KeyH)),
        0x22 => Some(Key(K::KeyI)),
        0x26 => Some(Key(K::KeyJ)),
        0x28 => Some(Key(K::KeyK)),
        0x25 => Some(Key(K::KeyL)),
        0x2E => Some(Key(K::KeyM)),
        0x2D => Some(Key(K::KeyN)),
        0x1F => Some(Key(K::KeyO)),
        0x23 => Some(Key(K::KeyP)),
        0x0C => Some(Key(K::KeyQ)),
        0x0F => Some(Key(K::KeyR)),
        0x01 => Some(Key(K::KeyS)),
        0x11 => Some(Key(K::KeyT)),
        0x20 => Some(Key(K::KeyU)),
        0x09 => Some(Key(K::KeyV)),
        0x0D => Some(Key(K::KeyW)),
        0x07 => Some(Key(K::KeyX)),
        0x10 => Some(Key(K::KeyY)),
        0x06 => Some(Key(K::KeyZ)),

        // Digits
        0x1D => Some(Key(K::Digit0)),
        0x12 => Some(Key(K::Digit1)),
        0x13 => Some(Key(K::Digit2)),
        0x14 => Some(Key(K::Digit3)),
        0x15 => Some(Key(K::Digit4)),
        0x17 => Some(Key(K::Digit5)),
        0x16 => Some(Key(K::Digit6)),
        0x1A => Some(Key(K::Digit7)),
        0x1C => Some(Key(K::Digit8)),
        0x19 => Some(Key(K::Digit9)),

        // Function keys F1..F20
        0x7A => Some(Key(K::F1)),
        0x78 => Some(Key(K::F2)),
        0x63 => Some(Key(K::F3)),
        0x76 => Some(Key(K::F4)),
        0x60 => Some(Key(K::F5)),
        0x61 => Some(Key(K::F6)),
        0x62 => Some(Key(K::F7)),
        0x64 => Some(Key(K::F8)),
        0x65 => Some(Key(K::F9)),
        0x6D => Some(Key(K::F10)),
        0x67 => Some(Key(K::F11)),
        0x6F => Some(Key(K::F12)),
        0x69 => Some(Key(K::F13)),
        0x6B => Some(Key(K::F14)),
        0x71 => Some(Key(K::F15)),
        0x6A => Some(Key(K::F16)),
        0x40 => Some(Key(K::F17)),
        0x4F => Some(Key(K::F18)),
        0x50 => Some(Key(K::F19)),
        0x5A => Some(Key(K::F20)),

        // Whitespace & punctuation
        0x31 => Some(Key(K::Space)),
        0x30 => Some(Key(K::Tab)),
        0x32 => Some(Key(K::Backquote)),
        0x1B => Some(Key(K::Minus)),
        0x18 => Some(Key(K::Equal)),
        0x21 => Some(Key(K::BracketLeft)),
        0x1E => Some(Key(K::BracketRight)),
        0x2A => Some(Key(K::Backslash)),
        0x29 => Some(Key(K::Semicolon)),
        0x27 => Some(Key(K::Quote)),
        0x2B => Some(Key(K::Comma)),
        0x2F => Some(Key(K::Period)),
        0x2C => Some(Key(K::Slash)),

        // Navigation & editing
        0x7E => Some(Key(K::ArrowUp)),
        0x7D => Some(Key(K::ArrowDown)),
        0x7B => Some(Key(K::ArrowLeft)),
        0x7C => Some(Key(K::ArrowRight)),
        0x72 => Some(Key(K::Insert)),
        0x75 => Some(Key(K::Delete)),
        0x73 => Some(Key(K::Home)),
        0x77 => Some(Key(K::End)),
        0x74 => Some(Key(K::PageUp)),
        0x79 => Some(Key(K::PageDown)),
        0x39 => Some(Key(K::CapsLock)),

        // Numpad
        0x52 => Some(Key(K::Numpad0)),
        0x53 => Some(Key(K::Numpad1)),
        0x54 => Some(Key(K::Numpad2)),
        0x55 => Some(Key(K::Numpad3)),
        0x56 => Some(Key(K::Numpad4)),
        0x57 => Some(Key(K::Numpad5)),
        0x58 => Some(Key(K::Numpad6)),
        0x59 => Some(Key(K::Numpad7)),
        0x5B => Some(Key(K::Numpad8)),
        0x5C => Some(Key(K::Numpad9)),

        _ => None,
    }
}

/// Maps a [`PlatformHotkeyKey`] to its macOS `CGKeyCode`, if one exists in Carbon HIToolbox.
#[must_use]
pub(crate) fn hotkey_key_to_cgkeycode(key: PlatformHotkeyKey) -> Option<u16> {
    use PlatformHotkeyKey as K;

    Some(match key {
        K::KeyA => 0x00,
        K::KeyB => 0x0B,
        K::KeyC => 0x08,
        K::KeyD => 0x02,
        K::KeyE => 0x0E,
        K::KeyF => 0x03,
        K::KeyG => 0x05,
        K::KeyH => 0x04,
        K::KeyI => 0x22,
        K::KeyJ => 0x26,
        K::KeyK => 0x28,
        K::KeyL => 0x25,
        K::KeyM => 0x2E,
        K::KeyN => 0x2D,
        K::KeyO => 0x1F,
        K::KeyP => 0x23,
        K::KeyQ => 0x0C,
        K::KeyR => 0x0F,
        K::KeyS => 0x01,
        K::KeyT => 0x11,
        K::KeyU => 0x20,
        K::KeyV => 0x09,
        K::KeyW => 0x0D,
        K::KeyX => 0x07,
        K::KeyY => 0x10,
        K::KeyZ => 0x06,
        K::Digit0 => 0x1D,
        K::Digit1 => 0x12,
        K::Digit2 => 0x13,
        K::Digit3 => 0x14,
        K::Digit4 => 0x15,
        K::Digit5 => 0x17,
        K::Digit6 => 0x16,
        K::Digit7 => 0x1A,
        K::Digit8 => 0x1C,
        K::Digit9 => 0x19,
        K::F1 => 0x7A,
        K::F2 => 0x78,
        K::F3 => 0x63,
        K::F4 => 0x76,
        K::F5 => 0x60,
        K::F6 => 0x61,
        K::F7 => 0x62,
        K::F8 => 0x64,
        K::F9 => 0x65,
        K::F10 => 0x6D,
        K::F11 => 0x67,
        K::F12 => 0x6F,
        K::F13 => 0x69,
        K::F14 => 0x6B,
        K::F15 => 0x71,
        K::F16 => 0x6A,
        K::F17 => 0x40,
        K::F18 => 0x4F,
        K::F19 => 0x50,
        K::F20 => 0x5A,
        K::Space => 0x31,
        K::Tab => 0x30,
        K::Backquote => 0x32,
        K::Minus => 0x1B,
        K::Equal => 0x18,
        K::BracketLeft => 0x21,
        K::BracketRight => 0x1E,
        K::Backslash => 0x2A,
        K::Semicolon => 0x29,
        K::Quote => 0x27,
        K::Comma => 0x2B,
        K::Period => 0x2F,
        K::Slash => 0x2C,
        K::ArrowUp => 0x7E,
        K::ArrowDown => 0x7D,
        K::ArrowLeft => 0x7B,
        K::ArrowRight => 0x7C,
        K::Insert => 0x72,
        K::Delete => 0x75,
        K::Home => 0x73,
        K::End => 0x77,
        K::PageUp => 0x74,
        K::PageDown => 0x79,
        K::Numpad0 => 0x52,
        K::Numpad1 => 0x53,
        K::Numpad2 => 0x54,
        K::Numpad3 => 0x55,
        K::Numpad4 => 0x56,
        K::Numpad5 => 0x57,
        K::Numpad6 => 0x58,
        K::Numpad7 => 0x59,
        K::Numpad8 => 0x5B,
        K::Numpad9 => 0x5C,
        K::CapsLock => 0x39,
        K::F21 | K::F22 | K::F23 | K::F24 | K::Pause | K::Mouse4 | K::Mouse5 => return None,
    })
}

/// Maps macOS `otherMouseDown`/`otherMouseUp` `kCGMouseEventButtonNumber` (`3` -> `Mouse4`,
/// `4` -> `Mouse5`) to a side mouse hotkey key.
#[must_use]
pub(crate) fn macos_other_mouse_button_to_hotkey_key(
    button_number: i64,
) -> Option<PlatformHotkeyKey> {
    match button_number {
        3 => Some(PlatformHotkeyKey::Mouse4),
        4 => Some(PlatformHotkeyKey::Mouse5),
        _ => None,
    }
}

/// Returns `true` when `key` can be observed by the macOS `CGEventTap` backend
/// (either via a Carbon `CGKeyCode` or `otherMouse` button 3/4).
#[must_use]
pub(crate) fn macos_supports_hotkey_key(key: PlatformHotkeyKey) -> bool {
    hotkey_key_to_cgkeycode(key).is_some()
        || matches!(key, PlatformHotkeyKey::Mouse4 | PlatformHotkeyKey::Mouse5)
}

/// Returns the subset of configured actions that the macOS `CGEventTap` backend can actually
/// observe, excluding keys without a Carbon `CGKeyCode` (`F21..F24`, `Pause`).
#[must_use]
pub(crate) fn macos_bound_actions(config: &PlatformHotkeysConfig) -> Vec<PlatformHotkeyAction> {
    let mut actions = Vec::with_capacity(3);
    if config
        .push_to_talk
        .is_some_and(|binding| macos_supports_hotkey_key(binding.key))
    {
        actions.push(PlatformHotkeyAction::PushToTalk);
    }
    if config
        .toggle_mute
        .is_some_and(|binding| macos_supports_hotkey_key(binding.key))
    {
        actions.push(PlatformHotkeyAction::ToggleMute);
    }
    if config
        .toggle_deafen
        .is_some_and(|binding| macos_supports_hotkey_key(binding.key))
    {
        actions.push(PlatformHotkeyAction::ToggleDeafen);
    }
    actions
}

/// Applies a macOS `kCGEventFlagsChanged` event to a [`HotkeyMatcher`].
///
/// Handles both modifier keys and `CapsLock` (`0x39`), which CoreGraphics delivers exclusively via
/// `kCGEventFlagsChanged` with `CG_EVENT_FLAG_MASK_ALPHA_SHIFT` rather than `KeyDown`/`KeyUp`.
/// Because macOS treats `CapsLock` as a hardware-latched toggle, `AlphaShift` set maps to
/// `on_key_down(CapsLock)` and `AlphaShift` clear maps to `on_key_up(CapsLock)`.
///
/// For modifiers, uses device-dependent left/right masks (`NX_DEVICE*KEYMASK`) when present so
/// overlapping Left+Right modifier presses do not stick, and releases both sides of the pair
/// whenever the aggregate `CGEventFlags` bit is clear.
pub(crate) fn apply_macos_flags_changed(
    matcher: &mut HotkeyMatcher,
    keycode: u16,
    flags: u64,
) -> Vec<PlatformHotkeyEvent> {
    let Some(input) = cgkeycode_to_key_input(keycode) else {
        return Vec::new();
    };
    let modifier = match input {
        MacosKeyInput::Modifier(modifier) => modifier,
        MacosKeyInput::Key(PlatformHotkeyKey::CapsLock) => {
            return if (flags & CG_EVENT_FLAG_MASK_ALPHA_SHIFT) != 0 {
                matcher.on_key_down(PlatformHotkeyKey::CapsLock)
            } else {
                matcher.on_key_up(PlatformHotkeyKey::CapsLock)
            };
        }
        MacosKeyInput::Key(_) => return Vec::new(),
    };
    let (aggregate_mask, left_mod, left_mask, right_mod, right_mask) = match modifier {
        ModifierKey::LeftCtrl | ModifierKey::RightCtrl => (
            CG_EVENT_FLAG_MASK_CONTROL,
            ModifierKey::LeftCtrl,
            NX_DEVICELCTLKEYMASK,
            ModifierKey::RightCtrl,
            NX_DEVICERCTLKEYMASK,
        ),
        ModifierKey::LeftAlt | ModifierKey::RightAlt => (
            CG_EVENT_FLAG_MASK_ALTERNATE,
            ModifierKey::LeftAlt,
            NX_DEVICELALTKEYMASK,
            ModifierKey::RightAlt,
            NX_DEVICERALTKEYMASK,
        ),
        ModifierKey::LeftShift | ModifierKey::RightShift => (
            CG_EVENT_FLAG_MASK_SHIFT,
            ModifierKey::LeftShift,
            NX_DEVICELSHIFTKEYMASK,
            ModifierKey::RightShift,
            NX_DEVICERSHIFTKEYMASK,
        ),
        ModifierKey::LeftSuper | ModifierKey::RightSuper => (
            CG_EVENT_FLAG_MASK_COMMAND,
            ModifierKey::LeftSuper,
            NX_DEVICELCMDKEYMASK,
            ModifierKey::RightSuper,
            NX_DEVICERCMDKEYMASK,
        ),
    };

    let mut events = Vec::new();
    if (flags & aggregate_mask) == 0 {
        events.extend(matcher.on_modifier_up(left_mod));
        events.extend(matcher.on_modifier_up(right_mod));
        return events;
    }

    let pair_device_mask = left_mask | right_mask;
    if (flags & pair_device_mask) != 0 {
        if (flags & left_mask) != 0 {
            events.extend(matcher.on_modifier_down(left_mod));
        }
        if (flags & right_mask) != 0 {
            events.extend(matcher.on_modifier_down(right_mod));
        }
        if (flags & left_mask) == 0 {
            events.extend(matcher.on_modifier_up(left_mod));
        }
        if (flags & right_mask) == 0 {
            events.extend(matcher.on_modifier_up(right_mod));
        }
    } else {
        events.extend(matcher.on_modifier_down(modifier));
    }
    events
}

/// Handles `kCGEventTapDisabledByTimeout` / `kCGEventTapDisabledByUserInput` by resetting the
/// matcher and emitting [`PlatformHotkeyEvent::ForcePttRelease`] if PTT was active.
pub(crate) fn handle_event_tap_disabled(matcher: &mut HotkeyMatcher) -> Vec<PlatformHotkeyEvent> {
    matcher.failsafe_reset()
}

#[cfg(target_os = "macos")]
const MACOS_BACKEND_NAME: &str = "macos-cgeventtap";
#[cfg(target_os = "macos")]
const PERMISSION_REASON: &str = "Input Monitoring permission is required for global hotkeys";

#[cfg(target_os = "macos")]
type CFMachPortRef = *mut c_void;
#[cfg(target_os = "macos")]
type CFRunLoopSourceRef = *mut c_void;
#[cfg(target_os = "macos")]
type CFRunLoopRef = *mut c_void;
#[cfg(target_os = "macos")]
type CFRunLoopObserverRef = *mut c_void;
#[cfg(target_os = "macos")]
type CFRunLoopActivity = usize;
#[cfg(target_os = "macos")]
type CFStringRef = *const c_void;
#[cfg(target_os = "macos")]
type CGEventTapProxy = *mut c_void;
#[cfg(target_os = "macos")]
type CGEventRef = *mut c_void;
#[cfg(target_os = "macos")]
type CGEventTapCallback = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;
#[cfg(target_os = "macos")]
type CFRunLoopObserverCallBack = unsafe extern "C" fn(
    observer: CFRunLoopObserverRef,
    activity: CFRunLoopActivity,
    info: *mut c_void,
);

#[cfg(target_os = "macos")]
#[repr(C)]
struct CFRunLoopObserverContext {
    version: isize,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
}

#[cfg(target_os = "macos")]
const K_CF_RUN_LOOP_ENTRY: CFRunLoopActivity = 1 << 0;

#[cfg(target_os = "macos")]
const K_CG_SESSION_EVENT_TAP: u32 = 1;
#[cfg(target_os = "macos")]
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
#[cfg(target_os = "macos")]
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

#[cfg(target_os = "macos")]
const K_CG_EVENT_KEY_DOWN: u32 = 10;
#[cfg(target_os = "macos")]
const K_CG_EVENT_KEY_UP: u32 = 11;
#[cfg(target_os = "macos")]
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
#[cfg(target_os = "macos")]
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
#[cfg(target_os = "macos")]
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
#[cfg(target_os = "macos")]
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
#[cfg(target_os = "macos")]
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[cfg(target_os = "macos")]
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
#[cfg(target_os = "macos")]
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallback,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopObserverCreate(
        allocator: *const c_void,
        activities: usize,
        repeats: u8,
        order: isize,
        callout: CFRunLoopObserverCallBack,
        context: *mut CFRunLoopObserverContext,
    ) -> CFRunLoopObserverRef;
    fn CFRunLoopAddObserver(rl: CFRunLoopRef, observer: CFRunLoopObserverRef, mode: CFStringRef);
    fn CFRunLoopRemoveObserver(rl: CFRunLoopRef, observer: CFRunLoopObserverRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

#[cfg(target_os = "macos")]
struct MacosRunLoopState {
    run_loop: Option<CFRunLoopRef>,
    stopped: bool,
}

#[cfg(target_os = "macos")]
unsafe impl Send for MacosRunLoopState {}

#[cfg(target_os = "macos")]
struct MacosShared {
    matcher: HotkeyMatcher,
    status: PlatformHotkeyBackendStatus,
    events: Vec<PlatformHotkeyEvent>,
    tap_port: AtomicPtr<c_void>,
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let shared = unsafe { &*(user_info as *const Mutex<MacosShared>) };

    match event_type {
        K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT | K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT => {
            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let tap = guard.tap_port.load(Ordering::Acquire);
            if !tap.is_null() {
                unsafe {
                    CGEventTapEnable(tap, true);
                }
            }
            let out = handle_event_tap_disabled(&mut guard.matcher);
            guard.events.extend(out);
        }
        K_CG_EVENT_KEY_DOWN => {
            let raw_code =
                unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            if let Ok(code) = u16::try_from(raw_code)
                && let Some(MacosKeyInput::Key(key)) = cgkeycode_to_key_input(code)
            {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let out = guard.matcher.on_key_down(key);
                guard.events.extend(out);
            }
        }
        K_CG_EVENT_KEY_UP => {
            let raw_code =
                unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            if let Ok(code) = u16::try_from(raw_code)
                && let Some(MacosKeyInput::Key(key)) = cgkeycode_to_key_input(code)
            {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let out = guard.matcher.on_key_up(key);
                guard.events.extend(out);
            }
        }
        K_CG_EVENT_FLAGS_CHANGED => {
            let raw_code =
                unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            let flags = unsafe { CGEventGetFlags(event) };
            if let Ok(code) = u16::try_from(raw_code) {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let out = apply_macos_flags_changed(&mut guard.matcher, code, flags);
                guard.events.extend(out);
            }
        }
        K_CG_EVENT_OTHER_MOUSE_DOWN => {
            let btn = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER) };
            if let Some(key) = macos_other_mouse_button_to_hotkey_key(btn) {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let out = guard.matcher.on_key_down(key);
                guard.events.extend(out);
            }
        }
        K_CG_EVENT_OTHER_MOUSE_UP => {
            let btn = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER) };
            if let Some(key) = macos_other_mouse_button_to_hotkey_key(btn) {
                let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let out = guard.matcher.on_key_up(key);
                guard.events.extend(out);
            }
        }
        _ => {}
    }

    event
}

#[cfg(target_os = "macos")]
pub(crate) fn create_backend(config: PlatformHotkeysConfig) -> Box<dyn GlobalHotkeyBackend> {
    Box::new(MacosHotkeyBackend::new(config))
}

#[cfg(target_os = "macos")]
struct MacosHotkeyBackend {
    shared: Arc<Mutex<MacosShared>>,
    run_loop: Arc<Mutex<MacosRunLoopState>>,
    worker: Option<JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl MacosHotkeyBackend {
    fn new(config: PlatformHotkeysConfig) -> Self {
        let has_access = unsafe { CGPreflightListenEventAccess() };
        let initial_status = if has_access {
            PlatformHotkeyBackendStatus::Active {
                backend: MACOS_BACKEND_NAME.to_string(),
                bound_actions: macos_bound_actions(&config),
            }
        } else {
            PlatformHotkeyBackendStatus::PermissionRequired {
                reason: PERMISSION_REASON.to_string(),
            }
        };

        let mut backend = Self {
            shared: Arc::new(Mutex::new(MacosShared {
                matcher: HotkeyMatcher::new(config),
                status: initial_status,
                events: Vec::new(),
                tap_port: AtomicPtr::new(std::ptr::null_mut()),
            })),
            run_loop: Arc::new(Mutex::new(MacosRunLoopState {
                run_loop: None,
                stopped: false,
            })),
            worker: None,
        };

        if has_access {
            backend.start_tap_thread();
        }
        backend
    }

    fn start_tap_thread(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let thread_shared = Arc::clone(&self.shared);
        let thread_rl = Arc::clone(&self.run_loop);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);

        let Ok(handle) = crate::spawn_named("rudis-hotkeys-macos", move || {
            run_macos_event_tap_loop(thread_shared, thread_rl, ready_tx);
        }) else {
            let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.status = PlatformHotkeyBackendStatus::Unavailable;
            guard.events.push(PlatformHotkeyEvent::StatusChanged(
                PlatformHotkeyBackendStatus::Unavailable,
            ));
            return;
        };

        match ready_rx.recv() {
            Ok(true) => {
                self.worker = Some(handle);
                let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                let new_status = PlatformHotkeyBackendStatus::Active {
                    backend: MACOS_BACKEND_NAME.to_string(),
                    bound_actions: macos_bound_actions(guard.matcher.config()),
                };
                if guard.status != new_status {
                    guard.status = new_status.clone();
                    guard
                        .events
                        .push(PlatformHotkeyEvent::StatusChanged(new_status));
                }
            }
            _ => {
                crate::reap_unit_thread(handle);
                let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                guard.status = PlatformHotkeyBackendStatus::Unavailable;
                guard.events.push(PlatformHotkeyEvent::StatusChanged(
                    PlatformHotkeyBackendStatus::Unavailable,
                ));
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosHotkeyBackend {
    fn drop(&mut self) {
        {
            let mut guard = self.run_loop.lock().unwrap_or_else(PoisonError::into_inner);
            guard.stopped = true;
            if let Some(rl) = guard.run_loop {
                unsafe {
                    CFRunLoopStop(rl);
                }
            }
        }
        if let Some(handle) = self.worker.take() {
            crate::reap_unit_thread(handle);
        }
    }
}

#[cfg(target_os = "macos")]
impl GlobalHotkeyBackend for MacosHotkeyBackend {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig) {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let bound_actions = macos_bound_actions(&cfg);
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

    fn request_permission(&mut self) {
        let granted =
            unsafe { CGRequestListenEventAccess() } || unsafe { CGPreflightListenEventAccess() };
        if granted {
            self.start_tap_thread();
        }
    }

    fn status(&self) -> PlatformHotkeyBackendStatus {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn run_loop_entry_observer_callback(
    _observer: CFRunLoopObserverRef,
    _activity: CFRunLoopActivity,
    info: *mut c_void,
) {
    if info.is_null() {
        return;
    }
    let slot = unsafe { &mut *info.cast::<Option<std::sync::mpsc::SyncSender<bool>>>() };
    if let Some(tx) = slot.take() {
        let _ = tx.send(true);
    }
}

#[cfg(target_os = "macos")]
fn run_macos_event_tap_loop(
    shared: Arc<Mutex<MacosShared>>,
    run_loop_slot: Arc<Mutex<MacosRunLoopState>>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
) {
    let mask: u64 = (1 << K_CG_EVENT_KEY_DOWN)
        | (1 << K_CG_EVENT_KEY_UP)
        | (1 << K_CG_EVENT_FLAGS_CHANGED)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
        | (1 << K_CG_EVENT_OTHER_MOUSE_UP);

    let user_info = Arc::as_ptr(&shared) as *mut c_void;
    let tap = unsafe {
        CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
            mask,
            event_tap_callback,
            user_info,
        )
    };
    if tap.is_null() {
        let _ = ready_tx.send(false);
        return;
    }

    {
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard.tap_port.store(tap, Ordering::Release);
    }

    let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0) };
    if source.is_null() {
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .tap_port
            .store(std::ptr::null_mut(), Ordering::Release);
        unsafe {
            CFMachPortInvalidate(tap);
            CFRelease(tap);
        }
        let _ = ready_tx.send(false);
        return;
    }

    let ready_slot_ptr = Box::into_raw(Box::new(Some(ready_tx)));
    let mut observer_ctx = CFRunLoopObserverContext {
        version: 0,
        info: ready_slot_ptr.cast::<c_void>(),
        retain: None,
        release: None,
        copy_description: None,
    };
    let observer = unsafe {
        CFRunLoopObserverCreate(
            std::ptr::null(),
            K_CF_RUN_LOOP_ENTRY,
            0,
            0,
            run_loop_entry_observer_callback,
            &mut observer_ctx,
        )
    };
    if observer.is_null() {
        let mut ready_slot = unsafe { Box::from_raw(ready_slot_ptr) };
        if let Some(tx) = ready_slot.take() {
            let _ = tx.send(false);
        }
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .tap_port
            .store(std::ptr::null_mut(), Ordering::Release);
        unsafe {
            CFMachPortInvalidate(tap);
            CFRelease(source);
            CFRelease(tap);
        }
        return;
    }

    let rl = unsafe { CFRunLoopGetCurrent() };
    let already_stopped = {
        let mut guard = run_loop_slot.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.stopped {
            true
        } else {
            unsafe {
                let _ = CFRetain(rl);
            }
            guard.run_loop = Some(rl);
            false
        }
    };

    if !already_stopped {
        unsafe {
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CFRunLoopAddObserver(rl, observer, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
        }

        let should_run = {
            let guard = run_loop_slot.lock().unwrap_or_else(PoisonError::into_inner);
            !guard.stopped
        };
        if should_run {
            unsafe {
                CFRunLoopRun();
            }
        }

        unsafe {
            CFRunLoopRemoveObserver(rl, observer, kCFRunLoopCommonModes);
            CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
        }
    }

    unsafe {
        CFRelease(observer);
    }
    let mut ready_slot = unsafe { Box::from_raw(ready_slot_ptr) };
    if let Some(tx) = ready_slot.take() {
        let _ = tx.send(false);
    }

    let retained_rl = {
        let mut guard = run_loop_slot.lock().unwrap_or_else(PoisonError::into_inner);
        guard.run_loop.take()
    };
    if let Some(retained) = retained_rl {
        unsafe {
            CFRelease(retained);
        }
    }
    {
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .tap_port
            .store(std::ptr::null_mut(), Ordering::Release);
    }
    unsafe {
        CGEventTapEnable(tap, false);
        CFMachPortInvalidate(tap);
        CFRelease(source);
        CFRelease(tap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::{PlatformHotkeyBinding, PlatformModifierSet};

    #[test]
    fn macos_cgkeycode_mapping_roundtrip() {
        use PlatformHotkeyKey as K;

        let supported_keys = [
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
        ];

        for key in supported_keys {
            let code = hotkey_key_to_cgkeycode(key).expect("supported macOS key has CGKeyCode");
            assert_eq!(cgkeycode_to_key_input(code), Some(MacosKeyInput::Key(key)));
        }

        // Side mouse buttons: otherMouse button 3 -> Mouse4, 4 -> Mouse5.
        assert_eq!(
            macos_other_mouse_button_to_hotkey_key(3),
            Some(PlatformHotkeyKey::Mouse4)
        );
        assert_eq!(
            macos_other_mouse_button_to_hotkey_key(4),
            Some(PlatformHotkeyKey::Mouse5)
        );
        assert_eq!(macos_other_mouse_button_to_hotkey_key(0), None);
        assert_eq!(macos_other_mouse_button_to_hotkey_key(2), None);
        assert_eq!(macos_other_mouse_button_to_hotkey_key(5), None);

        // Negative cases: unknown CGKeyCode and unmapped keys.
        assert_eq!(cgkeycode_to_key_input(0xFFFF), None);
        assert_eq!(hotkey_key_to_cgkeycode(PlatformHotkeyKey::F24), None);
        assert_eq!(hotkey_key_to_cgkeycode(PlatformHotkeyKey::Mouse4), None);

        // Modifiers via flagsChanged + kCGEventTapDisabledByTimeout -> ForcePttRelease.
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet {
                    super_key: true,
                    ..PlatformModifierSet::default()
                },
            }),
            ..PlatformHotkeysConfig::default()
        });
        assert!(
            apply_macos_flags_changed(&mut matcher, 0x37, CG_EVENT_FLAG_MASK_COMMAND).is_empty()
        );
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            handle_event_tap_disabled(&mut matcher),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());
    }

    #[test]
    fn macos_left_and_right_shift_release_without_sticking() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet {
                    shift: true,
                    ..PlatformModifierSet::default()
                },
            }),
            ..PlatformHotkeysConfig::default()
        });

        // LeftShift down, then RightShift down, then V down -> PTT active.
        assert!(
            apply_macos_flags_changed(
                &mut matcher,
                0x38,
                CG_EVENT_FLAG_MASK_SHIFT | NX_DEVICELSHIFTKEYMASK,
            )
            .is_empty()
        );
        assert!(
            apply_macos_flags_changed(
                &mut matcher,
                0x3C,
                CG_EVENT_FLAG_MASK_SHIFT | NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
            )
            .is_empty()
        );
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());

        // LeftShift up while RightShift still held -> PTT stays active.
        assert!(
            apply_macos_flags_changed(
                &mut matcher,
                0x38,
                CG_EVENT_FLAG_MASK_SHIFT | NX_DEVICERSHIFTKEYMASK,
            )
            .is_empty()
        );
        assert!(matcher.is_ptt_active());
        assert!(matcher.modifiers().shift);

        // RightShift up -> both shifts released, PTT releases without sticking.
        assert_eq!(
            apply_macos_flags_changed(&mut matcher, 0x3C, 0),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!matcher.is_ptt_active());
        assert!(!matcher.modifiers().shift);

        // Aggregate-clear releases both sides even if Left+Right Ctrl were pressed via aggregate-only flags.
        assert!(
            apply_macos_flags_changed(
                &mut matcher,
                0x3B,
                CG_EVENT_FLAG_MASK_CONTROL | NX_DEVICELCTLKEYMASK,
            )
            .is_empty()
        );
        assert!(
            apply_macos_flags_changed(
                &mut matcher,
                0x3E,
                CG_EVENT_FLAG_MASK_CONTROL | NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
            )
            .is_empty()
        );
        assert!(matcher.modifiers().ctrl);
        assert!(apply_macos_flags_changed(&mut matcher, 0x3E, 0).is_empty());
        assert!(!matcher.modifiers().ctrl);
    }

    #[test]
    fn macos_caps_lock_flags_changed_and_unsupported_keys_excluded_from_bound_actions() {
        // CapsLock PTT via kCGEventFlagsChanged (0x39 + AlphaShift flag).
        let mut ptt_matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::CapsLock,
                modifiers: PlatformModifierSet::default(),
            }),
            ..PlatformHotkeysConfig::default()
        });

        assert_eq!(
            apply_macos_flags_changed(&mut ptt_matcher, 0x39, CG_EVENT_FLAG_MASK_ALPHA_SHIFT),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(ptt_matcher.is_ptt_active());

        // Repeated FlagsChanged while AlphaShift stays set does not duplicate Pressed.
        assert!(
            apply_macos_flags_changed(&mut ptt_matcher, 0x39, CG_EVENT_FLAG_MASK_ALPHA_SHIFT)
                .is_empty()
        );

        // AlphaShift cleared releases PTT.
        assert_eq!(
            apply_macos_flags_changed(&mut ptt_matcher, 0x39, 0),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!ptt_matcher.is_ptt_active());

        // CapsLock toggle with modifier (Ctrl+CapsLock).
        let mut toggle_matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::CapsLock,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            }),
            ..PlatformHotkeysConfig::default()
        });
        assert!(
            apply_macos_flags_changed(
                &mut toggle_matcher,
                0x3B,
                CG_EVENT_FLAG_MASK_CONTROL | NX_DEVICELCTLKEYMASK,
            )
            .is_empty()
        );
        assert_eq!(
            apply_macos_flags_changed(
                &mut toggle_matcher,
                0x39,
                CG_EVENT_FLAG_MASK_CONTROL | CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
            ),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
        assert!(
            apply_macos_flags_changed(&mut toggle_matcher, 0x39, CG_EVENT_FLAG_MASK_CONTROL)
                .is_empty()
        );
        assert_eq!(
            apply_macos_flags_changed(
                &mut toggle_matcher,
                0x39,
                CG_EVENT_FLAG_MASK_CONTROL | CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
            ),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );

        // F21..F24 and Pause have no Carbon CGKeyCode and must be excluded from bound_actions.
        let unsupported_cfg = PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::F24,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::Pause,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_deafen: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::F21,
                modifiers: PlatformModifierSet::default(),
            }),
        };
        assert!(macos_bound_actions(&unsupported_cfg).is_empty());
        assert!(!macos_supports_hotkey_key(PlatformHotkeyKey::F22));
        assert!(!macos_supports_hotkey_key(PlatformHotkeyKey::F23));

        // CapsLock and Mouse4/Mouse5 remain supported and included in bound_actions.
        let mixed_cfg = PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::CapsLock,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::Mouse4,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_deafen: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::F22,
                modifiers: PlatformModifierSet::default(),
            }),
        };
        assert_eq!(
            macos_bound_actions(&mixed_cfg),
            vec![
                PlatformHotkeyAction::PushToTalk,
                PlatformHotkeyAction::ToggleMute,
            ]
        );
        assert!(macos_supports_hotkey_key(PlatformHotkeyKey::Mouse5));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_hotkey_backend_graceful_status_and_drop() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let deadline = start + Duration::from_secs(10);

        for iteration in 0..3usize {
            let initial_config = PlatformHotkeysConfig {
                push_to_talk: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyV,
                    modifiers: PlatformModifierSet::default(),
                }),
                toggle_mute: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyM,
                    modifiers: PlatformModifierSet {
                        super_key: true,
                        ..PlatformModifierSet::default()
                    },
                }),
                toggle_deafen: None,
            };

            enum InitialState {
                Active,
                PermissionRequired,
                Unavailable,
            }

            let mut backend = MacosHotkeyBackend::new(initial_config.clone());
            let initial_status = backend.status();
            let initial_state = match &initial_status {
                PlatformHotkeyBackendStatus::PermissionRequired { reason } => {
                    assert!(
                        !reason.is_empty(),
                        "PermissionRequired status should include a non-empty reason"
                    );
                    InitialState::PermissionRequired
                }
                PlatformHotkeyBackendStatus::Unavailable => {
                    assert!(
                        backend.worker.is_none(),
                        "Unavailable macOS hotkey backend must not keep a worker thread"
                    );
                    InitialState::Unavailable
                }
                PlatformHotkeyBackendStatus::Active {
                    backend: backend_name,
                    bound_actions,
                } => {
                    assert_eq!(backend_name, MACOS_BACKEND_NAME);
                    assert_eq!(bound_actions, &macos_bound_actions(&initial_config));
                    InitialState::Active
                }
                other => panic!(
                    "unexpected initial macOS hotkey backend status on iteration {iteration}: {other:?}"
                ),
            };

            let updated_config = PlatformHotkeysConfig {
                push_to_talk: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::Mouse4,
                    modifiers: PlatformModifierSet::default(),
                }),
                toggle_mute: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyM,
                    modifiers: PlatformModifierSet {
                        super_key: true,
                        shift: true,
                        ..PlatformModifierSet::default()
                    },
                }),
                toggle_deafen: Some(PlatformHotkeyBinding {
                    key: PlatformHotkeyKey::KeyD,
                    modifiers: PlatformModifierSet {
                        super_key: true,
                        shift: true,
                        ..PlatformModifierSet::default()
                    },
                }),
            };
            backend.update_config(updated_config.clone());
            backend.set_paused(true);
            backend.set_paused(false);
            let events = backend.poll_events();

            match initial_state {
                InitialState::Active => {
                    assert_eq!(
                        backend.status(),
                        PlatformHotkeyBackendStatus::Active {
                            backend: MACOS_BACKEND_NAME.to_string(),
                            bound_actions: macos_bound_actions(&updated_config),
                        }
                    );
                    assert!(
                        events.iter().any(|event| matches!(
                            event,
                            PlatformHotkeyEvent::StatusChanged(
                                PlatformHotkeyBackendStatus::Active { bound_actions, .. }
                            ) if bound_actions.len() == 3
                        )),
                        "update_config on an active macOS backend should emit StatusChanged"
                    );
                }
                InitialState::PermissionRequired => {
                    assert!(
                        matches!(
                            backend.status(),
                            PlatformHotkeyBackendStatus::PermissionRequired { reason }
                                if !reason.is_empty()
                        ),
                        "status should remain PermissionRequired after update_config"
                    );
                    assert!(events.is_empty());
                }
                InitialState::Unavailable => {
                    assert_eq!(
                        backend.status(),
                        PlatformHotkeyBackendStatus::Unavailable,
                        "status should remain Unavailable after update_config"
                    );
                    assert!(
                        backend.worker.is_none(),
                        "Unavailable macOS hotkey backend must still have no worker thread"
                    );
                    assert_eq!(
                        events,
                        vec![PlatformHotkeyEvent::StatusChanged(
                            PlatformHotkeyBackendStatus::Unavailable
                        )],
                        "Unavailable macOS hotkey backend should only report initial Unavailable status"
                    );
                    assert!(
                        backend.poll_events().is_empty(),
                        "Unavailable macOS hotkey backend should have no further events"
                    );
                }
            }

            let worker = backend.worker.take();
            drop(backend);

            if let Some(worker) = worker {
                while !worker.is_finished() {
                    assert!(
                        Instant::now() < deadline,
                        "MacosHotkeyBackend worker thread did not exit within 10s on iteration {iteration}"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                worker
                    .join()
                    .expect("MacosHotkeyBackend worker thread should exit cleanly");
            }
        }

        assert!(
            start.elapsed() < Duration::from_secs(10),
            "3 MacosHotkeyBackend create/update/drop cycles took {:?}",
            start.elapsed()
        );
    }
}
