//! Settings "Горячие клавиши" tab layout, capture/click handling, rendering,
//! and in-focus hotkey dispatch with global-backend anti-double and fallback.

use rudis_core::traits::{
    GlobalHotkeyAction, GlobalHotkeyBackendStatus, GlobalHotkeysConfig, HotkeyBinding, HotkeyKey,
    ModifierSet, VoiceMode, parse_legacy_ptt_key,
};
use rudis_core::ui_contract::{AppStateSnapshot, ClientSettingsView, CoreCommand};
use rudis_draw::{Color, Rect, palette};
use rudis_text::{TextStyle, TextSystem};

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::settings_modal::{SettingsModalLayout, SettingsModalState};
use crate::settings_tabs::flat_btn;
use crate::widgets::{
    ButtonStyle, apply_button_cursor, draw_button, draw_card_with_fill, measure_button_width,
    rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, Modifiers, MouseButtonKind, UiAction, UiCursor, UiInputEvent};

/// Ordered list of the three bindable Stage 2 voice actions.
pub const HOTKEY_ACTIONS: [GlobalHotkeyAction; 3] = [
    GlobalHotkeyAction::PushToTalk,
    GlobalHotkeyAction::ToggleMute,
    GlobalHotkeyAction::ToggleDeafen,
];

/// Recorded hit-boxes for one action row on the Hotkeys settings tab.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HotkeyActionRowLayout {
    pub action: GlobalHotkeyAction,
    pub row_rect: Rect,
    pub bind_rect: Rect,
    pub clear_rect: Rect,
}

/// Recorded hit-boxes for [`crate::SettingsTab::Hotkeys`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HotkeysTabLayout {
    pub status_card_rect: Option<Rect>,
    pub status_action_rect: Option<Rect>,
    pub action_rows: Vec<HotkeyActionRowLayout>,
}

impl HotkeysTabLayout {
    /// Returns the row layout for `action`, if computed.
    #[must_use]
    pub fn row(&self, action: GlobalHotkeyAction) -> Option<&HotkeyActionRowLayout> {
        self.action_rows.iter().find(|r| r.action == action)
    }
}

/// Tracks keys currently held by in-focus hotkey dispatch (prevents repeat and
/// guarantees release delivery even across text-input focus or modal changes).
#[derive(Clone, Debug, Default)]
pub struct InFocusHotkeysState {
    ptt_held: Option<HotkeyBinding>,
    mute_held: Option<HotkeyKey>,
    deafen_held: Option<HotkeyKey>,
}

impl InFocusHotkeysState {
    /// Releases any held PTT key on window focus loss and clears toggle-key latches.
    pub fn on_focus_lost(&mut self, actions: &mut Vec<UiAction>) {
        if self.ptt_held.take().is_some() {
            actions.push(UiAction::Core(CoreCommand::SetPttActive(false)));
        }
        self.mute_held = None;
        self.deafen_held = None;
    }

    /// Clears only the held PTT latch (e.g. after `ForcePttRelease` or mode switch).
    pub fn clear_ptt(&mut self) {
        self.ptt_held = None;
    }

    /// Clears all held key latches (e.g. on logout).
    pub fn clear_all(&mut self) {
        self.ptt_held = None;
        self.mute_held = None;
        self.deafen_held = None;
    }
}

/// Resolves the effective [`GlobalHotkeysConfig`] from `settings`, migrating legacy `ptt_key`
/// when `settings.hotkeys` is `None`.
#[must_use]
pub fn effective_hotkeys(settings: &ClientSettingsView) -> GlobalHotkeysConfig {
    if let Some(cfg) = settings.hotkeys.as_ref() {
        return cfg.clone();
    }
    GlobalHotkeysConfig {
        push_to_talk: parse_legacy_ptt_key(&settings.ptt_key),
        toggle_mute: None,
        toggle_deafen: None,
    }
}

/// Human-readable PTT binding label synced with `hotkeys.push_to_talk` (used on `AudioVideo` too).
#[must_use]
pub fn ptt_binding_label(settings: &ClientSettingsView) -> String {
    effective_hotkeys(settings)
        .push_to_talk
        .as_ref()
        .map(HotkeyBinding::display_label)
        .unwrap_or_else(|| "Не назначено".to_string())
}

/// Converts UI [`Modifiers`] into canonical [`ModifierSet`].
#[must_use]
pub const fn modifiers_to_set(modifiers: Modifiers) -> ModifierSet {
    ModifierSet {
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
        super_key: modifiers.meta,
    }
}

/// Maps known non-`Other` logical [`KeyCode`] values to canonical [`HotkeyKey`].
/// `KeyCode::Other(_)` intentionally returns `None` so raw winit codes are never persisted.
#[must_use]
pub const fn key_code_to_hotkey_key(key: KeyCode) -> Option<HotkeyKey> {
    match key {
        KeyCode::A => Some(HotkeyKey::KeyA),
        KeyCode::C => Some(HotkeyKey::KeyC),
        KeyCode::M => Some(HotkeyKey::KeyM),
        KeyCode::V => Some(HotkeyKey::KeyV),
        KeyCode::X => Some(HotkeyKey::KeyX),
        KeyCode::F1 => Some(HotkeyKey::F1),
        KeyCode::Space => Some(HotkeyKey::Space),
        KeyCode::Tab => Some(HotkeyKey::Tab),
        KeyCode::Delete => Some(HotkeyKey::Delete),
        KeyCode::Home => Some(HotkeyKey::Home),
        KeyCode::End => Some(HotkeyKey::End),
        KeyCode::Left => Some(HotkeyKey::ArrowLeft),
        KeyCode::Right => Some(HotkeyKey::ArrowRight),
        KeyCode::Up => Some(HotkeyKey::ArrowUp),
        KeyCode::Down => Some(HotkeyKey::ArrowDown),
        KeyCode::Enter | KeyCode::Backspace | KeyCode::Escape | KeyCode::Other(_) => None,
    }
}

/// Returns `true` for printable character keys and `Space` (suppressed on `Pressed`
/// without modifiers while a text input has focus).
#[must_use]
pub const fn is_printable_or_space_key(key: HotkeyKey) -> bool {
    matches!(
        key,
        HotkeyKey::KeyA
            | HotkeyKey::KeyB
            | HotkeyKey::KeyC
            | HotkeyKey::KeyD
            | HotkeyKey::KeyE
            | HotkeyKey::KeyF
            | HotkeyKey::KeyG
            | HotkeyKey::KeyH
            | HotkeyKey::KeyI
            | HotkeyKey::KeyJ
            | HotkeyKey::KeyK
            | HotkeyKey::KeyL
            | HotkeyKey::KeyM
            | HotkeyKey::KeyN
            | HotkeyKey::KeyO
            | HotkeyKey::KeyP
            | HotkeyKey::KeyQ
            | HotkeyKey::KeyR
            | HotkeyKey::KeyS
            | HotkeyKey::KeyT
            | HotkeyKey::KeyU
            | HotkeyKey::KeyV
            | HotkeyKey::KeyW
            | HotkeyKey::KeyX
            | HotkeyKey::KeyY
            | HotkeyKey::KeyZ
            | HotkeyKey::Digit0
            | HotkeyKey::Digit1
            | HotkeyKey::Digit2
            | HotkeyKey::Digit3
            | HotkeyKey::Digit4
            | HotkeyKey::Digit5
            | HotkeyKey::Digit6
            | HotkeyKey::Digit7
            | HotkeyKey::Digit8
            | HotkeyKey::Digit9
            | HotkeyKey::Space
            | HotkeyKey::Backquote
            | HotkeyKey::Minus
            | HotkeyKey::Equal
            | HotkeyKey::BracketLeft
            | HotkeyKey::BracketRight
            | HotkeyKey::Backslash
            | HotkeyKey::Semicolon
            | HotkeyKey::Quote
            | HotkeyKey::Comma
            | HotkeyKey::Period
            | HotkeyKey::Slash
            | HotkeyKey::Numpad0
            | HotkeyKey::Numpad1
            | HotkeyKey::Numpad2
            | HotkeyKey::Numpad3
            | HotkeyKey::Numpad4
            | HotkeyKey::Numpad5
            | HotkeyKey::Numpad6
            | HotkeyKey::Numpad7
            | HotkeyKey::Numpad8
            | HotkeyKey::Numpad9
    )
}

/// Extracts a canonical [`HotkeyBinding`] from a capture input event (`KeyDown` or side mouse press).
#[must_use]
pub fn binding_from_capture_event(event: &UiInputEvent) -> Option<HotkeyBinding> {
    match event {
        UiInputEvent::KeyDown {
            key,
            modifiers,
            physical_key,
        } => {
            if *key == KeyCode::Escape {
                return None;
            }
            let hk = (*physical_key).or_else(|| key_code_to_hotkey_key(*key))?;
            Some(HotkeyBinding {
                key: hk,
                modifiers: modifiers_to_set(*modifiers),
            })
        }
        UiInputEvent::MouseButton {
            button,
            state: ElementState::Pressed,
            modifiers,
            ..
        } => {
            let hk = match button {
                MouseButtonKind::Back => HotkeyKey::Mouse4,
                MouseButtonKind::Forward => HotkeyKey::Mouse5,
                _ => return None,
            };
            Some(HotkeyBinding {
                key: hk,
                modifiers: modifiers_to_set(*modifiers),
            })
        }
        _ => None,
    }
}

/// Returns the binding assigned to `action` in `cfg`.
#[must_use]
pub fn binding_for_action(
    cfg: &GlobalHotkeysConfig,
    action: GlobalHotkeyAction,
) -> Option<&HotkeyBinding> {
    match action {
        GlobalHotkeyAction::PushToTalk => cfg.push_to_talk.as_ref(),
        GlobalHotkeyAction::ToggleMute => cfg.toggle_mute.as_ref(),
        GlobalHotkeyAction::ToggleDeafen => cfg.toggle_deafen.as_ref(),
    }
}

/// Returns another action already bound to `candidate`, if any.
#[must_use]
pub fn find_duplicate_action(
    cfg: &GlobalHotkeysConfig,
    target: GlobalHotkeyAction,
    candidate: &HotkeyBinding,
) -> Option<GlobalHotkeyAction> {
    HOTKEY_ACTIONS
        .into_iter()
        .find(|&other| other != target && binding_for_action(cfg, other) == Some(candidate))
}

/// Human-readable Russian title for a hotkey action.
#[must_use]
pub const fn action_display_name(action: GlobalHotkeyAction) -> &'static str {
    match action {
        GlobalHotkeyAction::PushToTalk => "Push-to-Talk (удержание)",
        GlobalHotkeyAction::ToggleMute => "Вкл/выкл микрофона (Mute)",
        GlobalHotkeyAction::ToggleDeafen => "Вкл/выкл звука (Deafen)",
    }
}

fn action_hint(action: GlobalHotkeyAction, toggle_mute_is_none: bool) -> &'static str {
    match action {
        GlobalHotkeyAction::PushToTalk => "Удерживайте клавишу в режиме PTT",
        GlobalHotkeyAction::ToggleMute if toggle_mute_is_none => {
            "Локальный M работает в фокусе, если не задано"
        }
        GlobalHotkeyAction::ToggleMute => "Переключает микрофон в звонке и вне его",
        GlobalHotkeyAction::ToggleDeafen => "Отключает микрофон и звук собеседников",
    }
}

/// Produces an updated [`ClientSettingsView`] with `action` set to `binding` and
/// legacy `ptt_key` kept in sync with `hotkeys.push_to_talk`.
#[must_use]
pub fn apply_hotkey_change(
    base: &ClientSettingsView,
    action: GlobalHotkeyAction,
    binding: Option<HotkeyBinding>,
) -> ClientSettingsView {
    let mut cfg = effective_hotkeys(base);
    match action {
        GlobalHotkeyAction::PushToTalk => cfg.push_to_talk = binding,
        GlobalHotkeyAction::ToggleMute => cfg.toggle_mute = binding,
        GlobalHotkeyAction::ToggleDeafen => cfg.toggle_deafen = binding,
    }
    let mut next = base.clone();
    next.ptt_key = cfg
        .push_to_talk
        .as_ref()
        .map(HotkeyBinding::display_label)
        .unwrap_or_default();
    next.hotkeys = Some(cfg);
    next
}

fn event_pressed_key_and_mods(event: &UiInputEvent) -> Option<(HotkeyKey, ModifierSet)> {
    match event {
        UiInputEvent::KeyDown {
            key,
            modifiers,
            physical_key,
        } => {
            let hk = (*physical_key).or_else(|| key_code_to_hotkey_key(*key))?;
            Some((hk, modifiers_to_set(*modifiers)))
        }
        UiInputEvent::MouseButton {
            button,
            state: ElementState::Pressed,
            modifiers,
            ..
        } => {
            let hk = match button {
                MouseButtonKind::Back => HotkeyKey::Mouse4,
                MouseButtonKind::Forward => HotkeyKey::Mouse5,
                _ => return None,
            };
            Some((hk, modifiers_to_set(*modifiers)))
        }
        _ => None,
    }
}

/// Always processes release of held in-focus hotkeys (runs before modal/text-input routing
/// so `Released(PushToTalk)` is never dropped — Review Focus F4).
pub fn dispatch_in_focus_hotkey_release(
    state: &mut InFocusHotkeysState,
    event: &UiInputEvent,
    actions: &mut Vec<UiAction>,
) -> bool {
    match event {
        UiInputEvent::KeyUp {
            key,
            modifiers,
            physical_key,
        } => {
            let hk = (*physical_key).or_else(|| key_code_to_hotkey_key(*key));
            let mods = modifiers_to_set(*modifiers);
            let mut consumed = false;

            if let Some(held) = state.ptt_held.as_ref() {
                if hk == Some(held.key) {
                    state.ptt_held = None;
                    actions.push(UiAction::Core(CoreCommand::SetPttActive(false)));
                    consumed = true;
                } else if !held.modifiers.is_subset_of(mods) {
                    state.ptt_held = None;
                    actions.push(UiAction::Core(CoreCommand::SetPttActive(false)));
                }
            }
            if hk.is_some() && state.mute_held == hk {
                state.mute_held = None;
                consumed = true;
            }
            if hk.is_some() && state.deafen_held == hk {
                state.deafen_held = None;
                consumed = true;
            }
            consumed
        }
        UiInputEvent::MouseButton {
            button,
            state: ElementState::Released,
            ..
        } => {
            let hk = match button {
                MouseButtonKind::Back => HotkeyKey::Mouse4,
                MouseButtonKind::Forward => HotkeyKey::Mouse5,
                _ => return false,
            };
            let mut consumed = false;
            if state.ptt_held.as_ref().is_some_and(|h| h.key == hk) {
                state.ptt_held = None;
                actions.push(UiAction::Core(CoreCommand::SetPttActive(false)));
                consumed = true;
            }
            if state.mute_held == Some(hk) {
                state.mute_held = None;
                consumed = true;
            }
            if state.deafen_held == Some(hk) {
                state.deafen_held = None;
                consumed = true;
            }
            consumed
        }
        UiInputEvent::ModifiersChanged(modifiers) => {
            let mods = modifiers_to_set(*modifiers);
            if let Some(held) = state.ptt_held.as_ref()
                && !held.modifiers.is_subset_of(mods)
            {
                state.ptt_held = None;
                actions.push(UiAction::Core(CoreCommand::SetPttActive(false)));
            }
            false
        }
        _ => false,
    }
}

/// Dispatches in-focus hotkeys with global-backend anti-double, legacy `M` fallback
/// when `toggle_mute == None`, and text-input suppression of unmodified printable/`Space` presses.
pub fn dispatch_in_focus_hotkeys(
    state: &mut InFocusHotkeysState,
    event: &UiInputEvent,
    snapshot: &AppStateSnapshot,
    window_focused: bool,
    text_input_focused: bool,
    modal_or_overlay_open: bool,
    actions: &mut Vec<UiAction>,
) -> bool {
    if !window_focused || modal_or_overlay_open {
        return false;
    }
    let Some((hk, mods)) = event_pressed_key_and_mods(event) else {
        return false;
    };

    let cfg = effective_hotkeys(&snapshot.settings);
    let status = &snapshot.global_hotkey_status;
    let suppressed_for_text = |binding: &HotkeyBinding| {
        text_input_focused && binding.modifiers.is_empty() && is_printable_or_space_key(binding.key)
    };

    // 1. Toggle Mute: exact modifier matching; preserves local `M` fallback when toggle_mute == None.
    // Checked before subset-match PushToTalk so exact bindings (e.g. Ctrl+V) are not shadowed by PTT (V).
    if !status.handles_action(GlobalHotkeyAction::ToggleMute) {
        let local_m = HotkeyBinding {
            key: HotkeyKey::KeyM,
            modifiers: ModifierSet::default(),
        };
        let fallback_m_free = cfg.push_to_talk.as_ref() != Some(&local_m)
            && cfg.toggle_deafen.as_ref() != Some(&local_m);
        let mute_binding = cfg
            .toggle_mute
            .as_ref()
            .or(fallback_m_free.then_some(&local_m));
        if let Some(binding) = mute_binding
            && binding.key == hk
            && binding.modifiers == mods
            && !suppressed_for_text(binding)
        {
            if state.mute_held != Some(hk) {
                state.mute_held = Some(hk);
                let muted = snapshot.is_muted();
                actions.push(UiAction::Core(CoreCommand::SetMuted(!muted)));
            }
            return true;
        }
    }

    // 2. Toggle Deafen: exact modifier matching (no legacy fallback when None).
    if !status.handles_action(GlobalHotkeyAction::ToggleDeafen)
        && let Some(binding) = cfg.toggle_deafen.as_ref()
        && binding.key == hk
        && binding.modifiers == mods
        && !suppressed_for_text(binding)
    {
        if state.deafen_held != Some(hk) {
            state.deafen_held = Some(hk);
            let deafened = snapshot.is_deafened();
            actions.push(UiAction::Core(CoreCommand::SetDeafened(!deafened)));
        }
        return true;
    }

    // 3. Push-to-Talk: subset modifier matching, active only in PushToTalk mode during a call.
    if !status.handles_action(GlobalHotkeyAction::PushToTalk)
        && snapshot.active_call.is_some()
        && matches!(snapshot.settings.voice_mode, VoiceMode::PushToTalk { .. })
        && let Some(binding) = cfg.push_to_talk.as_ref()
        && binding.key == hk
        && binding.modifiers.is_subset_of(mods)
        && !suppressed_for_text(binding)
    {
        if state.ptt_held.is_none() {
            state.ptt_held = Some(binding.clone());
            actions.push(UiAction::Core(CoreCommand::SetPttActive(true)));
        }
        return true;
    }

    false
}

fn status_action_label(status: &GlobalHotkeyBackendStatus) -> Option<(&'static str, ButtonStyle)> {
    match status {
        GlobalHotkeyBackendStatus::WaylandPortal {
            needs_configuration,
            ..
        } => {
            let style = if *needs_configuration {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            Some(("Настроить в системе", style))
        }
        GlobalHotkeyBackendStatus::PermissionRequired { .. } => {
            Some(("Запросить доступ", ButtonStyle::Primary))
        }
        GlobalHotkeyBackendStatus::Active { .. } | GlobalHotkeyBackendStatus::Unavailable => None,
    }
}

impl SettingsModalState {
    pub(crate) fn compute_hotkeys_layout(
        &self,
        layout: &mut SettingsModalLayout,
        snapshot: &AppStateSnapshot,
        body: Rect,
        ts: &mut TextSystem,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let (cx, cy, cw) = (body.x, body.y, body.w);
        let capturing = self.capturing_hotkey;
        let has_duplicate_warning = self.hotkey_duplicate_warning.is_some();
        let status_h = if cfg!(target_os = "windows") {
            106.0
        } else {
            86.0
        };
        let status_card = snap_rect(Rect::new(cx, cy, cw, status_h), s);
        let mut hk_layout = HotkeysTabLayout {
            status_card_rect: Some(status_card),
            status_action_rect: None,
            action_rows: Vec::with_capacity(HOTKEY_ACTIONS.len()),
        };

        if let Some((label, style)) = status_action_label(&snapshot.global_hotkey_status) {
            let bw = measure_button_width(ts, label, None, style, s)
                .max(156.0)
                .min((cw * 0.44).max(140.0));
            hk_layout.status_action_rect = Some(snap_rect(
                Rect::new(
                    status_card.right() - 16.0 - bw,
                    status_card.y + (status_card.h - 32.0) * 0.5,
                    bw,
                    32.0,
                ),
                s,
            ));
        }

        let cfg = effective_hotkeys(&snapshot.settings);
        let warn_offset = if has_duplicate_warning { 42.0 } else { 0.0 };
        let rows_top = status_card.bottom() + 12.0 + warn_offset + 34.0;
        let clear_w =
            measure_button_width(ts, "Очистить", None, ButtonStyle::Secondary, s).max(88.0);
        let row_h = 56.0;
        let row_gap = 8.0;

        for (idx, action) in HOTKEY_ACTIONS.into_iter().enumerate() {
            let ry = rows_top + idx as f32 * (row_h + row_gap);
            let row_rect = snap_rect(Rect::new(cx + 12.0, ry, (cw - 24.0).max(200.0), row_h), s);
            let bind_label = if capturing == Some(action) {
                "Нажмите...".to_string()
            } else {
                binding_for_action(&cfg, action)
                    .map(HotkeyBinding::display_label)
                    .unwrap_or_else(|| "Не назначено".to_string())
            };
            let bind_style = if capturing == Some(action) {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            let bind_w = measure_button_width(ts, &bind_label, None, bind_style, s)
                .max(128.0)
                .min((row_rect.w * 0.36).max(120.0));

            let clear_rect = snap_rect(
                Rect::new(
                    row_rect.right() - 10.0 - clear_w,
                    row_rect.y + (row_rect.h - 32.0) * 0.5,
                    clear_w,
                    32.0,
                ),
                s,
            );
            let bind_rect = snap_rect(
                Rect::new(
                    clear_rect.x - 8.0 - bind_w,
                    row_rect.y + (row_rect.h - 32.0) * 0.5,
                    bind_w,
                    32.0,
                ),
                s,
            );
            hk_layout.action_rows.push(HotkeyActionRowLayout {
                action,
                row_rect,
                bind_rect,
                clear_rect,
            });
        }

        layout.hotkeys = hk_layout;
    }

    /// Transitions into capture mode for `action`, immediately emitting `ForcePttRelease`
    /// on `None -> Some(_)` transition (Review Focus F4).
    pub(crate) fn start_hotkey_capture(
        &mut self,
        action: GlobalHotkeyAction,
        actions: &mut Vec<UiAction>,
    ) {
        let was_capturing = self.capturing_hotkey.is_some();
        self.capturing_hotkey = Some(action);
        self.hotkey_duplicate_warning = None;
        if !was_capturing {
            actions.push(UiAction::Core(CoreCommand::ForcePttRelease));
        }
    }

    /// Processes input events while `capturing_hotkey` is active. Returns `true` if consumed.
    pub(crate) fn handle_hotkey_capture_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let Some(action) = self.capturing_hotkey else {
            return false;
        };
        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.capturing_hotkey = None;
                self.hotkey_duplicate_warning = None;
                true
            }
            UiInputEvent::KeyDown { .. } => {
                let Some(binding) = binding_from_capture_event(event) else {
                    // Ignore unknown / modifier-only keydowns without persisting raw codes.
                    return true;
                };
                self.commit_captured_binding(action, binding, snapshot, actions);
                true
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Back | MouseButtonKind::Forward,
                state: ElementState::Pressed,
                ..
            } => {
                if let Some(binding) = binding_from_capture_event(event) {
                    self.commit_captured_binding(action, binding, snapshot, actions);
                }
                true
            }
            UiInputEvent::Text(_) | UiInputEvent::ImeCommit(_) => true,
            _ => false,
        }
    }

    fn commit_captured_binding(
        &mut self,
        action: GlobalHotkeyAction,
        binding: HotkeyBinding,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        let cfg = effective_hotkeys(&snapshot.settings);
        if let Some(other) = find_duplicate_action(&cfg, action, &binding) {
            self.capturing_hotkey = None;
            self.hotkey_duplicate_warning = Some(format!(
                "Сочетание {} уже назначено на «{}»",
                binding.display_label(),
                action_display_name(other)
            ));
            return;
        }
        self.capturing_hotkey = None;
        self.hotkey_duplicate_warning = None;
        let next = apply_hotkey_change(&snapshot.settings, action, Some(binding));
        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
            next,
        ))));
    }

    pub(crate) fn handle_hotkeys_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if self
            .layout
            .hotkeys
            .status_action_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            match &snapshot.global_hotkey_status {
                GlobalHotkeyBackendStatus::WaylandPortal { .. } => {
                    actions.push(UiAction::ConfigureSystemHotkeys);
                }
                GlobalHotkeyBackendStatus::PermissionRequired { .. } => {
                    actions.push(UiAction::RequestHotkeyPermission);
                }
                GlobalHotkeyBackendStatus::Active { .. }
                | GlobalHotkeyBackendStatus::Unavailable => {}
            }
            return;
        }

        let cfg = effective_hotkeys(&snapshot.settings);
        let rows = self.layout.hotkeys.action_rows.clone();
        for row in rows {
            if rect_contains(row.bind_rect, x, y) {
                if self.capturing_hotkey == Some(row.action) {
                    self.capturing_hotkey = None;
                    self.hotkey_duplicate_warning = None;
                } else {
                    self.start_hotkey_capture(row.action, actions);
                }
                return;
            }
            if rect_contains(row.clear_rect, x, y) {
                if self.capturing_hotkey == Some(row.action) {
                    self.capturing_hotkey = None;
                }
                self.hotkey_duplicate_warning = None;
                if binding_for_action(&cfg, row.action).is_some() {
                    let next = apply_hotkey_change(&snapshot.settings, row.action, None);
                    actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                        next,
                    ))));
                }
                return;
            }
        }
    }

    pub(crate) fn render_hotkeys_tab(
        &self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        body: Rect,
        scale: f32,
        cursor: &mut UiCursor,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);

        // 1. Backend status card.
        if let Some(status_card) = self.layout.hotkeys.status_card_rect {
            let (title, subtitle, accent) = match &snapshot.global_hotkey_status {
                GlobalHotkeyBackendStatus::Active { backend, .. } => (
                    "Глобальные хоткеи активны".to_string(),
                    format!("Бэкенд: {backend}. Работают поверх игр и в фоне."),
                    palette::SUCCESS,
                ),
                GlobalHotkeyBackendStatus::WaylandPortal {
                    needs_configuration,
                    bound_actions,
                } => {
                    let need_cfg = *needs_configuration || bound_actions.is_empty();
                    let title = if need_cfg {
                        "Wayland: требуется настройка портала"
                    } else {
                        "Wayland Portal активен"
                    };
                    (
                        title.to_string(),
                        "Горячие клавиши управляются системным порталом рабочего окружения."
                            .to_string(),
                        if need_cfg {
                            palette::WARNING
                        } else {
                            palette::SUCCESS
                        },
                    )
                }
                GlobalHotkeyBackendStatus::PermissionRequired { reason } => {
                    let msg = if reason.trim().is_empty() {
                        "Разрешите доступ к отслеживанию клавиш в системных настройках."
                    } else {
                        reason.as_str()
                    };
                    (
                        "Требуется системное разрешение".to_string(),
                        msg.to_string(),
                        palette::WARNING,
                    )
                }
                GlobalHotkeyBackendStatus::Unavailable => (
                    "Глобальные хоткеи недоступны".to_string(),
                    "Работают только когда окно Rudis в фокусе.".to_string(),
                    palette::TEXT_SECONDARY,
                ),
            };

            draw_card_with_fill(list, status_card, 10.0, palette::BG, palette::BORDER, s);
            let text_max_w = if let Some(btn_r) = self.layout.hotkeys.status_action_rect {
                (btn_r.x - status_card.x - 28.0).max(120.0)
            } else {
                (status_card.w - 32.0).max(120.0)
            };
            draw_text(
                list,
                ts,
                (
                    snap_dp(status_card.x + 16.0, s),
                    snap_dp(status_card.y + 14.0, s),
                ),
                text_max_w,
                &title,
                TextStyle::sans_bold(13.5, accent),
                s,
            );
            draw_text(
                list,
                ts,
                (
                    snap_dp(status_card.x + 16.0, s),
                    snap_dp(status_card.y + 38.0, s),
                ),
                text_max_w,
                &subtitle,
                TextStyle::sans(12.5, palette::TEXT_SECONDARY),
                s,
            );
            if cfg!(target_os = "windows") {
                draw_text(
                    list,
                    ts,
                    (
                        snap_dp(status_card.x + 16.0, s),
                        snap_dp(status_card.y + 74.0, s),
                    ),
                    (status_card.w - 32.0).max(120.0),
                    "Игры от Администратора не передают клавиши обычному процессу (UIPI).",
                    TextStyle::sans(11.5, palette::TEXT_MUTED),
                    s,
                );
            }
            if let (Some(btn_r), Some((btn_label, btn_style))) = (
                self.layout.hotkeys.status_action_rect,
                status_action_label(&snapshot.global_hotkey_status),
            ) {
                let st = self.button_state(btn_r, false);
                apply_button_cursor(st, cursor);
                draw_button(
                    list,
                    ts,
                    icons,
                    btn_r,
                    flat_btn(btn_label, None, btn_style, st),
                    s,
                );
            }
        }

        // 2. Optional duplicate warning banner.
        let status_bottom = self
            .layout
            .hotkeys
            .status_card_rect
            .map_or(body.y, |r| r.bottom());
        let mut section_top = status_bottom + 12.0;
        if let Some(warn) = self.hotkey_duplicate_warning.as_deref() {
            let warn_rect = snap_rect(Rect::new(body.x, section_top, body.w, 34.0), s);
            draw_card_with_fill(
                list,
                warn_rect,
                8.0,
                Color::hex(0x3B2B1A),
                palette::WARNING,
                s,
            );
            draw_text(
                list,
                ts,
                (
                    snap_dp(warn_rect.x + 12.0, s),
                    snap_dp(warn_rect.y + 9.0, s),
                ),
                (warn_rect.w - 24.0).max(100.0),
                warn,
                TextStyle::sans(12.5, palette::WARNING),
                s,
            );
            section_top += 42.0;
        }

        // 3. Actions card and 3 binding rows.
        let rows_count = self.layout.hotkeys.action_rows.len() as f32;
        let card_h = 38.0 + rows_count * 64.0 + 6.0;
        let actions_card = snap_rect(Rect::new(body.x, section_top, body.w, card_h), s);
        draw_card_with_fill(list, actions_card, 10.0, palette::BG, palette::BORDER, s);
        draw_text(
            list,
            ts,
            (
                snap_dp(actions_card.x + 16.0, s),
                snap_dp(actions_card.y + 12.0, s),
            ),
            (actions_card.w - 32.0).max(120.0),
            "ДЕЙСТВИЯ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );

        let cfg = effective_hotkeys(&snapshot.settings);
        let toggle_mute_is_none = cfg.toggle_mute.is_none();

        for row in &self.layout.hotkeys.action_rows {
            let capturing = self.capturing_hotkey == Some(row.action);
            let border = if capturing {
                palette::ACCENT
            } else {
                palette::BORDER
            };
            draw_card_with_fill(list, row.row_rect, 8.0, palette::SURFACE, border, s);

            let label_w = (row.bind_rect.x - row.row_rect.x - 22.0).max(100.0);
            draw_text(
                list,
                ts,
                (
                    snap_dp(row.row_rect.x + 12.0, s),
                    snap_dp(row.row_rect.y + 9.0, s),
                ),
                label_w,
                action_display_name(row.action),
                TextStyle::sans_bold(13.0, palette::TEXT),
                s,
            );
            draw_text(
                list,
                ts,
                (
                    snap_dp(row.row_rect.x + 12.0, s),
                    snap_dp(row.row_rect.y + 30.0, s),
                ),
                label_w,
                action_hint(row.action, toggle_mute_is_none),
                TextStyle::sans(11.5, palette::TEXT_MUTED),
                s,
            );

            let binding = binding_for_action(&cfg, row.action);
            let (bind_label, bind_style) = if capturing {
                ("Нажмите...".to_string(), ButtonStyle::Primary)
            } else {
                (
                    binding
                        .map(HotkeyBinding::display_label)
                        .unwrap_or_else(|| "Не назначено".to_string()),
                    ButtonStyle::Secondary,
                )
            };
            let bind_st = self.button_state(row.bind_rect, false);
            apply_button_cursor(bind_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                row.bind_rect,
                flat_btn(&bind_label, None, bind_style, bind_st),
                s,
            );

            let clear_disabled = binding.is_none();
            let clear_st = self.button_state(row.clear_rect, clear_disabled);
            apply_button_cursor(clear_st, cursor);
            draw_button(
                list,
                ts,
                icons,
                row.clear_rect,
                flat_btn("Очистить", None, ButtonStyle::Secondary, clear_st),
                s,
            );
        }

        // 4. Footer hint.
        draw_text(
            list,
            ts,
            (
                snap_dp(body.x + 4.0, s),
                snap_dp(actions_card.bottom() + 10.0, s),
            ),
            (body.w - 8.0).max(160.0),
            "Поддерживаются клавиши с модификаторами (Ctrl/Alt/Shift/Super) и Mouse4/Mouse5. Esc отменяет запись.",
            TextStyle::sans(11.5, palette::TEXT_MUTED),
            s,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_core::ui_contract::ActiveCallState;
    use rudis_proto::{CallKind, CallStatus};
    use uuid::Uuid;

    const NO_MODS: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };

    fn mods(ctrl: bool, alt: bool, shift: bool, meta: bool) -> Modifiers {
        Modifiers {
            shift,
            ctrl,
            alt,
            meta,
        }
    }

    fn hk(key: HotkeyKey, ctrl: bool, alt: bool, shift: bool, super_key: bool) -> HotkeyBinding {
        HotkeyBinding {
            key,
            modifiers: ModifierSet {
                ctrl,
                alt,
                shift,
                super_key,
            },
        }
    }

    fn kd(key: KeyCode, physical_key: Option<HotkeyKey>, modifiers: Modifiers) -> UiInputEvent {
        UiInputEvent::KeyDown {
            key,
            modifiers,
            physical_key,
        }
    }

    fn ku(key: KeyCode, physical_key: Option<HotkeyKey>, modifiers: Modifiers) -> UiInputEvent {
        UiInputEvent::KeyUp {
            key,
            modifiers,
            physical_key,
        }
    }

    fn mb(button: MouseButtonKind, state: ElementState, modifiers: Modifiers) -> UiInputEvent {
        UiInputEvent::MouseButton {
            button,
            state,
            x_dp: 0.0,
            y_dp: 0.0,
            modifiers,
        }
    }

    fn snap_with(
        cfg: Option<GlobalHotkeysConfig>,
        voice_mode: VoiceMode,
        in_call: bool,
    ) -> AppStateSnapshot {
        let mut snap = AppStateSnapshot::default();
        snap.settings.hotkeys = cfg;
        snap.settings.voice_mode = voice_mode;
        if in_call {
            snap.active_call = Some(ActiveCallState {
                call_id: Uuid::new_v4(),
                chat_id: Uuid::new_v4(),
                kind: CallKind::Dm,
                status: CallStatus::Active,
                started_at: Utc::now(),
                connected: true,
                reconnecting: false,
                muted: false,
                deafened: false,
                camera_on: false,
                local_screen_share: None,
                participants: Vec::new(),
            });
        }
        snap
    }

    fn run_dispatch(
        state: &mut InFocusHotkeysState,
        event: &UiInputEvent,
        snap: &AppStateSnapshot,
        win_focused: bool,
        text_focused: bool,
        modal_open: bool,
    ) -> (bool, Vec<UiAction>) {
        let mut actions = Vec::new();
        let consumed = dispatch_in_focus_hotkeys(
            state,
            event,
            snap,
            win_focused,
            text_focused,
            modal_open,
            &mut actions,
        );
        (consumed, actions)
    }

    fn run_release(state: &mut InFocusHotkeysState, event: &UiInputEvent) -> (bool, Vec<UiAction>) {
        let mut actions = Vec::new();
        let consumed = dispatch_in_focus_hotkey_release(state, event, &mut actions);
        (consumed, actions)
    }

    #[test]
    fn text_input_focus_suppresses_only_unmodified_printable_and_space_keys() {
        let cases = [
            (
                "unmodified V suppressed in text input",
                hk(HotkeyKey::KeyV, false, false, false, false),
                kd(KeyCode::V, Some(HotkeyKey::KeyV), NO_MODS),
                true,
                false,
            ),
            (
                "unmodified Space suppressed in text input",
                hk(HotkeyKey::Space, false, false, false, false),
                kd(KeyCode::Space, Some(HotkeyKey::Space), NO_MODS),
                true,
                false,
            ),
            (
                "unmodified V fires outside text input",
                hk(HotkeyKey::KeyV, false, false, false, false),
                kd(KeyCode::V, Some(HotkeyKey::KeyV), NO_MODS),
                false,
                true,
            ),
            (
                "modified Ctrl+V fires in text input",
                hk(HotkeyKey::KeyV, true, false, false, false),
                kd(
                    KeyCode::V,
                    Some(HotkeyKey::KeyV),
                    mods(true, false, false, false),
                ),
                true,
                true,
            ),
            (
                "non-printable F1 fires in text input",
                hk(HotkeyKey::F1, false, false, false, false),
                kd(KeyCode::F1, Some(HotkeyKey::F1), NO_MODS),
                true,
                true,
            ),
            (
                "side Mouse4 fires in text input",
                hk(HotkeyKey::Mouse4, false, false, false, false),
                mb(MouseButtonKind::Back, ElementState::Pressed, NO_MODS),
                true,
                true,
            ),
        ];

        for (name, ptt_binding, event, text_focused, expected_consumed) in cases {
            let snap = snap_with(
                Some(GlobalHotkeysConfig {
                    push_to_talk: Some(ptt_binding),
                    toggle_mute: None,
                    toggle_deafen: None,
                }),
                VoiceMode::PushToTalk { active: false },
                true,
            );
            let mut state = InFocusHotkeysState::default();
            let (consumed, actions) =
                run_dispatch(&mut state, &event, &snap, true, text_focused, false);
            assert_eq!(consumed, expected_consumed, "case: {name}");
            let expected = if expected_consumed {
                vec![UiAction::Core(CoreCommand::SetPttActive(true))]
            } else {
                Vec::new()
            };
            assert_eq!(actions, expected, "case: {name}");
        }
    }

    #[test]
    fn ptt_release_works_via_key_up_modifier_drop_mouse_release_and_focus_loss() {
        let ctrl_v = hk(HotkeyKey::KeyV, true, false, false, false);
        let snap = snap_with(
            Some(GlobalHotkeysConfig {
                push_to_talk: Some(ctrl_v),
                toggle_mute: None,
                toggle_deafen: None,
            }),
            VoiceMode::PushToTalk { active: false },
            true,
        );
        let press = kd(
            KeyCode::V,
            Some(HotkeyKey::KeyV),
            mods(true, false, false, false),
        );

        // 1. Key repeat does not re-emit; KeyUp releases and consumes.
        let mut state = InFocusHotkeysState::default();
        assert_eq!(
            run_dispatch(&mut state, &press, &snap, true, false, false),
            (true, vec![UiAction::Core(CoreCommand::SetPttActive(true))])
        );
        assert_eq!(
            run_dispatch(&mut state, &press, &snap, true, false, false),
            (true, Vec::new())
        );
        let rel = ku(
            KeyCode::V,
            Some(HotkeyKey::KeyV),
            mods(true, false, false, false),
        );
        assert_eq!(
            run_release(&mut state, &rel),
            (true, vec![UiAction::Core(CoreCommand::SetPttActive(false))])
        );

        // 2. ModifiersChanged dropping Ctrl releases PTT without consuming.
        assert!(run_dispatch(&mut state, &press, &snap, true, false, false).0);
        assert_eq!(
            run_release(&mut state, &UiInputEvent::ModifiersChanged(NO_MODS)),
            (
                false,
                vec![UiAction::Core(CoreCommand::SetPttActive(false))]
            )
        );

        // 3. Unrelated KeyUp with dropped Ctrl releases PTT without consuming.
        assert!(run_dispatch(&mut state, &press, &snap, true, false, false).0);
        assert_eq!(
            run_release(&mut state, &ku(KeyCode::A, Some(HotkeyKey::KeyA), NO_MODS)),
            (
                false,
                vec![UiAction::Core(CoreCommand::SetPttActive(false))]
            )
        );

        // 4. Focus loss releases PTT.
        assert!(run_dispatch(&mut state, &press, &snap, true, false, false).0);
        let mut actions = Vec::new();
        state.on_focus_lost(&mut actions);
        assert_eq!(
            actions,
            vec![UiAction::Core(CoreCommand::SetPttActive(false))]
        );

        // 5. Mouse5 press (even in text input) + release lifecycle.
        let mouse_snap = snap_with(
            Some(GlobalHotkeysConfig {
                push_to_talk: Some(hk(HotkeyKey::Mouse5, false, false, false, false)),
                toggle_mute: None,
                toggle_deafen: None,
            }),
            VoiceMode::PushToTalk { active: false },
            true,
        );
        assert_eq!(
            run_dispatch(
                &mut state,
                &mb(MouseButtonKind::Forward, ElementState::Pressed, NO_MODS),
                &mouse_snap,
                true,
                true,
                false,
            ),
            (true, vec![UiAction::Core(CoreCommand::SetPttActive(true))])
        );
        assert_eq!(
            run_release(
                &mut state,
                &mb(MouseButtonKind::Forward, ElementState::Released, NO_MODS)
            ),
            (true, vec![UiAction::Core(CoreCommand::SetPttActive(false))])
        );
    }

    #[test]
    fn modifiers_matching_priority_global_anti_double_and_guards() {
        let cfg = GlobalHotkeysConfig {
            push_to_talk: Some(hk(HotkeyKey::KeyV, false, false, false, false)),
            toggle_mute: Some(hk(HotkeyKey::KeyV, true, false, false, false)),
            toggle_deafen: Some(hk(HotkeyKey::KeyC, true, false, true, false)),
        };
        let mut snap = snap_with(Some(cfg), VoiceMode::PushToTalk { active: false }, true);
        let mut state = InFocusHotkeysState::default();

        // Exact ToggleMute (Ctrl+V) wins over subset PushToTalk (V).
        assert_eq!(
            run_dispatch(
                &mut state,
                &kd(
                    KeyCode::V,
                    Some(HotkeyKey::KeyV),
                    mods(true, false, false, false)
                ),
                &snap,
                true,
                false,
                false,
            ),
            (true, vec![UiAction::Core(CoreCommand::SetMuted(true))])
        );

        // Subset match for PTT: Shift+V activates PTT (V).
        assert_eq!(
            run_dispatch(
                &mut state,
                &kd(
                    KeyCode::V,
                    Some(HotkeyKey::KeyV),
                    mods(false, false, true, false)
                ),
                &snap,
                true,
                false,
                false,
            ),
            (true, vec![UiAction::Core(CoreCommand::SetPttActive(true))])
        );
        state.clear_all();

        // Exact match for ToggleDeafen: Ctrl+C misses, Ctrl+Shift+C fires.
        assert_eq!(
            run_dispatch(
                &mut state,
                &kd(
                    KeyCode::C,
                    Some(HotkeyKey::KeyC),
                    mods(true, false, false, false)
                ),
                &snap,
                true,
                false,
                false,
            ),
            (false, Vec::new())
        );
        assert_eq!(
            run_dispatch(
                &mut state,
                &kd(
                    KeyCode::C,
                    Some(HotkeyKey::KeyC),
                    mods(true, false, true, false)
                ),
                &snap,
                true,
                false,
                false,
            ),
            (true, vec![UiAction::Core(CoreCommand::SetDeafened(true))])
        );
        state.clear_all();

        // Global backend anti-double suppresses bound actions only.
        snap.global_hotkey_status = GlobalHotkeyBackendStatus::Active {
            backend: "test".to_string(),
            bound_actions: vec![GlobalHotkeyAction::PushToTalk],
        };
        let bare_v = kd(KeyCode::V, Some(HotkeyKey::KeyV), NO_MODS);
        assert_eq!(
            run_dispatch(&mut state, &bare_v, &snap, true, false, false),
            (false, Vec::new())
        );

        // Unfocused window, open modal, VAD mode, or no active call suppress PTT.
        snap.global_hotkey_status = GlobalHotkeyBackendStatus::Unavailable;
        assert_eq!(
            run_dispatch(&mut state, &bare_v, &snap, false, false, false),
            (false, Vec::new())
        );
        assert_eq!(
            run_dispatch(&mut state, &bare_v, &snap, true, false, true),
            (false, Vec::new())
        );
        snap.settings.voice_mode = VoiceMode::Vad {
            threshold_db: -42.0,
        };
        assert_eq!(
            run_dispatch(&mut state, &bare_v, &snap, true, false, false),
            (false, Vec::new())
        );
        snap.settings.voice_mode = VoiceMode::PushToTalk { active: false };
        snap.active_call = None;
        assert_eq!(
            run_dispatch(&mut state, &bare_v, &snap, true, false, false),
            (false, Vec::new())
        );
    }

    #[test]
    fn legacy_m_fallback_respects_conflicts_and_empty_or_invalid_bindings() {
        for raw in ["", "NotARealKeyName"] {
            let settings = ClientSettingsView {
                hotkeys: None,
                ptt_key: raw.to_string(),
                ..ClientSettingsView::default()
            };
            assert_eq!(effective_hotkeys(&settings).push_to_talk, None);
            assert_eq!(ptt_binding_label(&settings), "Не назначено");
        }

        let bare_m = kd(KeyCode::M, Some(HotkeyKey::KeyM), NO_MODS);
        let snap = snap_with(
            Some(GlobalHotkeysConfig {
                push_to_talk: None,
                toggle_mute: None,
                toggle_deafen: None,
            }),
            VoiceMode::PushToTalk { active: false },
            false,
        );
        let mut state = InFocusHotkeysState::default();
        assert_eq!(
            run_dispatch(&mut state, &bare_m, &snap, true, false, false),
            (true, vec![UiAction::Core(CoreCommand::SetMuted(true))])
        );

        // When bare M is bound to ToggleDeafen, legacy M fallback must NOT shadow it.
        let snap_conflict = snap_with(
            Some(GlobalHotkeysConfig {
                push_to_talk: None,
                toggle_mute: None,
                toggle_deafen: Some(hk(HotkeyKey::KeyM, false, false, false, false)),
            }),
            VoiceMode::PushToTalk { active: false },
            false,
        );
        state.clear_all();
        assert_eq!(
            run_dispatch(&mut state, &bare_m, &snap_conflict, true, false, false),
            (true, vec![UiAction::Core(CoreCommand::SetDeafened(true))])
        );
    }

    #[test]
    fn capture_validation_duplicate_detection_and_ptt_key_sync() {
        assert_eq!(
            binding_from_capture_event(&kd(KeyCode::Escape, None, NO_MODS)),
            None
        );
        assert_eq!(
            binding_from_capture_event(&kd(KeyCode::Other(999), None, NO_MODS)),
            None
        );
        assert_eq!(
            binding_from_capture_event(&mb(MouseButtonKind::Left, ElementState::Pressed, NO_MODS)),
            None
        );
        assert_eq!(
            binding_from_capture_event(&kd(
                KeyCode::Other(42),
                Some(HotkeyKey::F2),
                mods(true, false, false, false),
            )),
            Some(hk(HotkeyKey::F2, true, false, false, false))
        );
        assert_eq!(
            binding_from_capture_event(&mb(
                MouseButtonKind::Back,
                ElementState::Pressed,
                mods(false, true, false, false),
            )),
            Some(hk(HotkeyKey::Mouse4, false, true, false, false))
        );

        let v_binding = hk(HotkeyKey::KeyV, false, false, false, false);
        let cfg = GlobalHotkeysConfig {
            push_to_talk: Some(v_binding.clone()),
            toggle_mute: Some(hk(HotkeyKey::KeyM, true, false, false, false)),
            toggle_deafen: None,
        };
        assert_eq!(
            find_duplicate_action(&cfg, GlobalHotkeyAction::ToggleDeafen, &v_binding),
            Some(GlobalHotkeyAction::PushToTalk)
        );
        assert_eq!(
            find_duplicate_action(&cfg, GlobalHotkeyAction::PushToTalk, &v_binding),
            None
        );

        let snap = snap_with(Some(cfg), VoiceMode::PushToTalk { active: false }, false);
        let mut modal = SettingsModalState::new();
        let mut actions = Vec::new();
        modal.start_hotkey_capture(GlobalHotkeyAction::ToggleDeafen, &mut actions);
        modal.start_hotkey_capture(GlobalHotkeyAction::ToggleDeafen, &mut actions);
        assert_eq!(actions, vec![UiAction::Core(CoreCommand::ForcePttRelease)]);

        // Duplicate binding warns without emitting settings update.
        actions.clear();
        assert!(modal.handle_hotkey_capture_event(
            &kd(KeyCode::V, Some(HotkeyKey::KeyV), NO_MODS),
            &snap,
            &mut actions
        ));
        assert!(actions.is_empty());
        assert!(modal.hotkey_duplicate_warning.is_some());
        assert_eq!(modal.capturing_hotkey, None);

        // Escape cancels capture and clears warning.
        modal.start_hotkey_capture(GlobalHotkeyAction::PushToTalk, &mut actions);
        actions.clear();
        assert!(modal.handle_hotkey_capture_event(
            &kd(KeyCode::Escape, None, NO_MODS),
            &snap,
            &mut actions
        ));
        assert_eq!(modal.capturing_hotkey, None);
        assert!(modal.hotkey_duplicate_warning.is_none());

        // Unknown key is consumed without ending capture or updating settings.
        modal.start_hotkey_capture(GlobalHotkeyAction::PushToTalk, &mut actions);
        actions.clear();
        assert!(modal.handle_hotkey_capture_event(
            &kd(KeyCode::Other(777), None, NO_MODS),
            &snap,
            &mut actions
        ));
        assert_eq!(modal.capturing_hotkey, Some(GlobalHotkeyAction::PushToTalk));
        assert!(actions.is_empty());

        // Valid binding commits and syncs legacy ptt_key; clearing resets ptt_key to "".
        assert!(modal.handle_hotkey_capture_event(
            &kd(
                KeyCode::F1,
                Some(HotkeyKey::F1),
                mods(true, false, false, false)
            ),
            &snap,
            &mut actions,
        ));
        assert_eq!(modal.capturing_hotkey, None);
        assert_eq!(actions.len(), 1);
        let updated = match &actions[0] {
            UiAction::Core(CoreCommand::UpdateClientSettings(next)) => next.as_ref().clone(),
            other => panic!("expected UpdateClientSettings, got {other:?}"),
        };
        assert_eq!(updated.ptt_key, "Ctrl+F1");
        assert_eq!(
            updated
                .hotkeys
                .as_ref()
                .and_then(|h| h.push_to_talk.clone()),
            Some(hk(HotkeyKey::F1, true, false, false, false))
        );

        let cleared = apply_hotkey_change(&updated, GlobalHotkeyAction::PushToTalk, None);
        assert_eq!(cleared.ptt_key, "");
        assert_eq!(
            cleared
                .hotkeys
                .as_ref()
                .and_then(|h| h.push_to_talk.clone()),
            None
        );
    }
}
