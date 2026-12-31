//! Stateful modifier and chord matcher for global hotkeys.
//!
//! Tracks left and right modifier keys independently before merging them into a
//! [`PlatformModifierSet`], applies subset matching for Push-to-Talk, exact matching
//! without auto-repeat for toggles, and emits [`PlatformHotkeyEvent::ForcePttRelease`]
//! on pause or failsafe reset whenever Push-to-Talk is active.

use rustc_hash::FxHashSet;

use super::{
    PlatformHotkeyAction, PlatformHotkeyEvent, PlatformHotkeyKey, PlatformHotkeysConfig,
    PlatformModifierSet,
};

/// Individual physical modifier key tracked separately before merging left/right pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModifierKey {
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftShift,
    RightShift,
    LeftSuper,
    RightSuper,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModifierKeyState {
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_shift: bool,
    right_shift: bool,
    left_super: bool,
    right_super: bool,
}

impl ModifierKeyState {
    fn set(&mut self, key: ModifierKey, pressed: bool) {
        match key {
            ModifierKey::LeftCtrl => self.left_ctrl = pressed,
            ModifierKey::RightCtrl => self.right_ctrl = pressed,
            ModifierKey::LeftAlt => self.left_alt = pressed,
            ModifierKey::RightAlt => self.right_alt = pressed,
            ModifierKey::LeftShift => self.left_shift = pressed,
            ModifierKey::RightShift => self.right_shift = pressed,
            ModifierKey::LeftSuper => self.left_super = pressed,
            ModifierKey::RightSuper => self.right_super = pressed,
        }
    }

    const fn as_set(self) -> PlatformModifierSet {
        PlatformModifierSet {
            ctrl: self.left_ctrl || self.right_ctrl,
            alt: self.left_alt || self.right_alt,
            shift: self.left_shift || self.right_shift,
            super_key: self.left_super || self.right_super,
        }
    }
}

/// Pure-Rust hotkey state machine shared by OS backends and headless tests.
#[derive(Clone, Debug, Default)]
pub struct HotkeyMatcher {
    config: PlatformHotkeysConfig,
    modifiers: ModifierKeyState,
    pressed_keys: FxHashSet<PlatformHotkeyKey>,
    ptt_active: bool,
    paused: bool,
}

impl HotkeyMatcher {
    #[must_use]
    pub fn new(config: PlatformHotkeysConfig) -> Self {
        Self {
            config,
            modifiers: ModifierKeyState::default(),
            pressed_keys: FxHashSet::default(),
            ptt_active: false,
            paused: false,
        }
    }

    #[must_use]
    pub fn config(&self) -> &PlatformHotkeysConfig {
        &self.config
    }

    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    #[must_use]
    pub const fn is_ptt_active(&self) -> bool {
        self.ptt_active
    }

    #[must_use]
    pub const fn modifiers(&self) -> PlatformModifierSet {
        self.modifiers.as_set()
    }

    /// Replaces the active bindings. If Push-to-Talk is currently active and its binding changed
    /// or was cleared, resets PTT state and emits [`PlatformHotkeyEvent::ForcePttRelease`].
    pub fn update_config(&mut self, config: PlatformHotkeysConfig) -> Vec<PlatformHotkeyEvent> {
        let ptt_changed = self.config.push_to_talk != config.push_to_talk;
        self.config = config;
        if self.ptt_active && ptt_changed {
            self.ptt_active = false;
            return vec![PlatformHotkeyEvent::ForcePttRelease];
        }
        Vec::new()
    }

    /// Pauses or resumes hotkey dispatch. Pausing while Push-to-Talk is active resets key and
    /// modifier state and emits [`PlatformHotkeyEvent::ForcePttRelease`].
    pub fn set_paused(&mut self, paused: bool) -> Vec<PlatformHotkeyEvent> {
        if self.paused == paused {
            return Vec::new();
        }
        self.paused = paused;
        if paused {
            self.failsafe_reset()
        } else {
            Vec::new()
        }
    }

    /// Clears all tracked key and modifier state (e.g. after hook timeout, UAC boundary, or
    /// watchdog mismatch). Emits [`PlatformHotkeyEvent::ForcePttRelease`] only if PTT was active.
    pub fn failsafe_reset(&mut self) -> Vec<PlatformHotkeyEvent> {
        self.modifiers = ModifierKeyState::default();
        self.pressed_keys.clear();
        if self.ptt_active {
            self.ptt_active = false;
            vec![PlatformHotkeyEvent::ForcePttRelease]
        } else {
            Vec::new()
        }
    }

    /// Handles a physical modifier key press.
    pub fn on_modifier_down(&mut self, modifier: ModifierKey) -> Vec<PlatformHotkeyEvent> {
        self.modifiers.set(modifier, true);
        Vec::new()
    }

    /// Handles a physical modifier key release. If Push-to-Talk is active and a required modifier
    /// is no longer held, releases Push-to-Talk.
    pub fn on_modifier_up(&mut self, modifier: ModifierKey) -> Vec<PlatformHotkeyEvent> {
        self.modifiers.set(modifier, false);
        if self.paused || !self.ptt_active {
            return Vec::new();
        }
        let current_mods = self.modifiers.as_set();
        if let Some(binding) = self.config.push_to_talk
            && !binding.modifiers.is_subset_of(current_mods)
        {
            self.ptt_active = false;
            return vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk,
            )];
        }
        Vec::new()
    }

    /// Handles a physical non-modifier key or side mouse button press.
    pub fn on_key_down(&mut self, key: PlatformHotkeyKey) -> Vec<PlatformHotkeyEvent> {
        let is_fresh_press = self.pressed_keys.insert(key);
        if !is_fresh_press || self.paused {
            return Vec::new();
        }

        let current_mods = self.modifiers.as_set();
        let mut events = Vec::new();

        if let Some(binding) = self.config.toggle_mute
            && binding.key == key
            && binding.modifiers == current_mods
        {
            events.push(PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute,
            ));
        }

        if let Some(binding) = self.config.toggle_deafen
            && binding.key == key
            && binding.modifiers == current_mods
        {
            events.push(PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleDeafen,
            ));
        }

        if events.is_empty()
            && let Some(binding) = self.config.push_to_talk
            && binding.key == key
            && binding.modifiers.is_subset_of(current_mods)
            && !self.ptt_active
        {
            self.ptt_active = true;
            events.push(PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk,
            ));
        }

        events
    }

    /// Handles a physical non-modifier key or side mouse button release.
    pub fn on_key_up(&mut self, key: PlatformHotkeyKey) -> Vec<PlatformHotkeyEvent> {
        self.pressed_keys.remove(&key);
        if self.paused || !self.ptt_active {
            return Vec::new();
        }
        if let Some(binding) = self.config.push_to_talk
            && binding.key == key
        {
            self.ptt_active = false;
            return vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk,
            )];
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::PlatformHotkeyBinding;

    fn binding(key: PlatformHotkeyKey, modifiers: PlatformModifierSet) -> PlatformHotkeyBinding {
        PlatformHotkeyBinding { key, modifiers }
    }

    #[test]
    fn matcher_ptt_uses_subset_modifiers_and_releases_on_key_or_required_mod_up() {
        // Unmodified PTT works while holding extra game keys/modifiers (Shift+W+V).
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet::default(),
            )),
            ..PlatformHotkeysConfig::default()
        });

        assert!(matcher.on_modifier_down(ModifierKey::LeftShift).is_empty());
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyW).is_empty());
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());

        // Auto-repeat while held does not re-emit Pressed.
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyV).is_empty());

        // Releasing an unrelated modifier or key does not release PTT.
        assert!(matcher.on_modifier_up(ModifierKey::LeftShift).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyW).is_empty());
        assert!(matcher.is_ptt_active());

        // Releasing the PTT key itself emits Released.
        assert_eq!(
            matcher.on_key_up(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!matcher.is_ptt_active());

        // Releasing an already-up key does not panic or emit spurious events.
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyV).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyZ).is_empty());

        // Modified PTT (Ctrl+V) accepts extra Shift (Shift+Ctrl+V) and releases when Ctrl goes up.
        let mut chord_matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            )),
            ..PlatformHotkeysConfig::default()
        });

        assert!(
            chord_matcher
                .on_modifier_down(ModifierKey::LeftShift)
                .is_empty()
        );
        assert!(
            chord_matcher
                .on_modifier_down(ModifierKey::LeftCtrl)
                .is_empty()
        );
        assert_eq!(
            chord_matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        // Releasing non-required Shift keeps PTT active.
        assert!(
            chord_matcher
                .on_modifier_up(ModifierKey::LeftShift)
                .is_empty()
        );
        assert!(chord_matcher.is_ptt_active());

        // Releasing required Ctrl emits Released(PushToTalk).
        assert_eq!(
            chord_matcher.on_modifier_up(ModifierKey::LeftCtrl),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!chord_matcher.is_ptt_active());

        // Subsequent key up of V after Ctrl release does not emit a duplicate Released.
        assert!(chord_matcher.on_key_up(PlatformHotkeyKey::KeyV).is_empty());
    }

    #[test]
    fn matcher_left_right_modifier_merge() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet {
                    shift: true,
                    ..PlatformModifierSet::default()
                },
            )),
            ..PlatformHotkeysConfig::default()
        });

        matcher.on_modifier_down(ModifierKey::LeftShift);
        matcher.on_modifier_down(ModifierKey::RightShift);
        assert!(matcher.modifiers().shift);

        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );

        // Releasing LeftShift while RightShift is still held must keep shift=true and PTT active.
        assert!(matcher.on_modifier_up(ModifierKey::LeftShift).is_empty());
        assert!(matcher.modifiers().shift);
        assert!(matcher.is_ptt_active());

        // Releasing RightShift clears shift and releases PTT.
        assert_eq!(
            matcher.on_modifier_up(ModifierKey::RightShift),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!matcher.modifiers().shift);
        assert!(!matcher.is_ptt_active());
    }

    #[test]
    fn matcher_toggle_mute_deafen_exact_modifiers_and_no_autorepeat() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: None,
            toggle_mute: Some(binding(
                PlatformHotkeyKey::KeyM,
                PlatformModifierSet {
                    ctrl: true,
                    shift: true,
                    ..PlatformModifierSet::default()
                },
            )),
            toggle_deafen: Some(binding(
                PlatformHotkeyKey::KeyD,
                PlatformModifierSet {
                    ctrl: true,
                    alt: true,
                    ..PlatformModifierSet::default()
                },
            )),
        });

        // Missing Shift -> does not trigger ToggleMute.
        matcher.on_modifier_down(ModifierKey::LeftCtrl);
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyM).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyM).is_empty());

        // Extra Alt on top of Ctrl+Shift -> exact match fails.
        matcher.on_modifier_down(ModifierKey::LeftShift);
        matcher.on_modifier_down(ModifierKey::LeftAlt);
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyM).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyM).is_empty());

        // Exact Ctrl+Shift -> triggers ToggleMute once; auto-repeat is ignored.
        matcher.on_modifier_up(ModifierKey::LeftAlt);
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyM),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyM).is_empty());
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyM).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyM).is_empty());

        // Fresh press after release triggers again.
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyM),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyM).is_empty());

        // Exact Ctrl+Alt -> triggers ToggleDeafen once; auto-repeat is ignored.
        matcher.on_modifier_up(ModifierKey::LeftShift);
        matcher.on_modifier_down(ModifierKey::RightAlt);
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyD),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleDeafen
            )]
        );
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyD).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyD).is_empty());
    }

    #[test]
    fn matcher_mouse4_mouse5_bindings() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::Mouse4,
                PlatformModifierSet::default(),
            )),
            toggle_mute: Some(binding(
                PlatformHotkeyKey::Mouse5,
                PlatformModifierSet::default(),
            )),
            toggle_deafen: None,
        });

        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::Mouse4),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            matcher.on_key_up(PlatformHotkeyKey::Mouse4),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );

        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::Mouse5),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
        assert!(matcher.on_key_down(PlatformHotkeyKey::Mouse5).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::Mouse5).is_empty());
    }

    #[test]
    fn matcher_pause_and_reset_emits_force_ptt_release() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet::default(),
            )),
            ..PlatformHotkeysConfig::default()
        });

        // Failsafe reset and pause when PTT is inactive emit nothing.
        assert!(matcher.failsafe_reset().is_empty());
        assert!(matcher.set_paused(true).is_empty());
        assert!(matcher.on_key_down(PlatformHotkeyKey::KeyV).is_empty());
        assert!(matcher.set_paused(false).is_empty());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyV).is_empty());

        // Active PTT -> set_paused(true) emits ForcePttRelease and clears state.
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            matcher.set_paused(true),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());
        assert!(matcher.set_paused(false).is_empty());

        // Active PTT -> failsafe_reset() emits ForcePttRelease and clears modifiers/keys.
        matcher.on_modifier_down(ModifierKey::LeftCtrl);
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            matcher.failsafe_reset(),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());
        assert!(matcher.modifiers().is_empty());

        // Second failsafe_reset while inactive emits nothing.
        assert!(matcher.failsafe_reset().is_empty());
    }

    #[test]
    fn matcher_update_config_emits_force_ptt_release_when_ptt_changes_or_clears() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet::default(),
            )),
            ..PlatformHotkeysConfig::default()
        });

        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());

        // Changing a different binding while PTT is active must not release PTT.
        assert!(
            matcher
                .update_config(PlatformHotkeysConfig {
                    push_to_talk: Some(binding(
                        PlatformHotkeyKey::KeyV,
                        PlatformModifierSet::default(),
                    )),
                    toggle_mute: Some(binding(
                        PlatformHotkeyKey::KeyM,
                        PlatformModifierSet::default(),
                    )),
                    toggle_deafen: None,
                })
                .is_empty()
        );
        assert!(matcher.is_ptt_active());

        // Rebinding push_to_talk while active emits ForcePttRelease.
        assert_eq!(
            matcher.update_config(PlatformHotkeysConfig {
                push_to_talk: Some(binding(
                    PlatformHotkeyKey::KeyB,
                    PlatformModifierSet::default(),
                )),
                ..PlatformHotkeysConfig::default()
            }),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());

        // Clearing push_to_talk while active emits ForcePttRelease.
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyB),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert_eq!(
            matcher.update_config(PlatformHotkeysConfig::default()),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        assert!(!matcher.is_ptt_active());

        // Updating push_to_talk while inactive emits nothing.
        assert!(
            matcher
                .update_config(PlatformHotkeysConfig {
                    push_to_talk: Some(binding(
                        PlatformHotkeyKey::KeyV,
                        PlatformModifierSet::default(),
                    )),
                    ..PlatformHotkeysConfig::default()
                })
                .is_empty()
        );
    }

    #[test]
    fn matcher_exact_toggle_takes_priority_over_subset_ptt() {
        let mut matcher = HotkeyMatcher::new(PlatformHotkeysConfig {
            push_to_talk: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet::default(),
            )),
            toggle_mute: Some(binding(
                PlatformHotkeyKey::KeyV,
                PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            )),
            toggle_deafen: None,
        });

        // Ctrl+V matches ToggleMute exactly and must not trigger subset-match PushToTalk.
        assert!(matcher.on_modifier_down(ModifierKey::LeftCtrl).is_empty());
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleMute
            )]
        );
        assert!(!matcher.is_ptt_active());
        assert!(matcher.on_key_up(PlatformHotkeyKey::KeyV).is_empty());
        assert!(matcher.on_modifier_up(ModifierKey::LeftCtrl).is_empty());

        // Plain V (or Shift+V without matching ToggleMute) still triggers PushToTalk.
        assert!(matcher.on_modifier_down(ModifierKey::LeftShift).is_empty());
        assert_eq!(
            matcher.on_key_down(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(matcher.is_ptt_active());
        assert_eq!(
            matcher.on_key_up(PlatformHotkeyKey::KeyV),
            vec![PlatformHotkeyEvent::Released(
                PlatformHotkeyAction::PushToTalk
            )]
        );
        assert!(!matcher.is_ptt_active());
    }
}
