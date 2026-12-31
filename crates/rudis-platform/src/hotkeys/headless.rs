//! Deterministic in-memory global hotkey backend for headless runs and automated tests.

use std::sync::{Arc, Mutex, PoisonError};

use crate::window_host::WindowHost;

use super::matcher::{HotkeyMatcher, ModifierKey};
use super::{
    GlobalHotkeyBackend, PlatformHotkeyBackendStatus, PlatformHotkeyEvent, PlatformHotkeyKey,
    PlatformHotkeysConfig,
};

const HEADLESS_BACKEND_NAME: &str = "headless";

#[derive(Debug)]
struct HeadlessHotkeyState {
    matcher: HotkeyMatcher,
    status: PlatformHotkeyBackendStatus,
    events: Vec<PlatformHotkeyEvent>,
    configure_calls: usize,
    permission_requests: usize,
}

/// Deterministic [`GlobalHotkeyBackend`] implementation for `rudis-headless` and unit tests.
///
/// Cloning shares the same underlying queue and matcher state so a test can hold a handle
/// while the backend is boxed as `Box<dyn GlobalHotkeyBackend>`.
#[derive(Clone, Debug)]
pub struct HeadlessHotkeyBackend {
    state: Arc<Mutex<HeadlessHotkeyState>>,
}

impl Default for HeadlessHotkeyBackend {
    fn default() -> Self {
        Self::new(PlatformHotkeysConfig::default())
    }
}

impl HeadlessHotkeyBackend {
    #[must_use]
    pub fn new(config: PlatformHotkeysConfig) -> Self {
        let status = PlatformHotkeyBackendStatus::Active {
            backend: HEADLESS_BACKEND_NAME.to_string(),
            bound_actions: config.bound_actions(),
        };
        Self {
            state: Arc::new(Mutex::new(HeadlessHotkeyState {
                matcher: HotkeyMatcher::new(config),
                status,
                events: Vec::new(),
                configure_calls: 0,
                permission_requests: 0,
            })),
        }
    }

    /// Enqueues a raw [`PlatformHotkeyEvent`] directly for the next [`Self::poll_events`].
    pub fn inject_event(&self, event: PlatformHotkeyEvent) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.events.push(event);
    }

    /// Injects a physical key press through the internal [`HotkeyMatcher`].
    pub fn inject_key_down(&self, key: PlatformHotkeyKey) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.on_key_down(key);
        state.events.extend(events);
    }

    /// Injects a physical key release through the internal [`HotkeyMatcher`].
    pub fn inject_key_up(&self, key: PlatformHotkeyKey) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.on_key_up(key);
        state.events.extend(events);
    }

    /// Injects a physical modifier press through the internal [`HotkeyMatcher`].
    pub fn inject_modifier_down(&self, modifier: ModifierKey) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.on_modifier_down(modifier);
        state.events.extend(events);
    }

    /// Injects a physical modifier release through the internal [`HotkeyMatcher`].
    pub fn inject_modifier_up(&self, modifier: ModifierKey) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.on_modifier_up(modifier);
        state.events.extend(events);
    }

    /// Triggers a failsafe reset on the internal [`HotkeyMatcher`].
    pub fn failsafe_reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.failsafe_reset();
        state.events.extend(events);
    }

    /// Overrides the reported backend status and emits [`PlatformHotkeyEvent::StatusChanged`].
    pub fn set_status(&self, status: PlatformHotkeyBackendStatus) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.status = status.clone();
        state
            .events
            .push(PlatformHotkeyEvent::StatusChanged(status));
    }

    #[must_use]
    pub fn config(&self) -> PlatformHotkeysConfig {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .matcher
            .config()
            .clone()
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .matcher
            .is_paused()
    }

    #[must_use]
    pub fn configure_calls(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .configure_calls
    }

    #[must_use]
    pub fn permission_requests(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .permission_requests
    }
}

impl GlobalHotkeyBackend for HeadlessHotkeyBackend {
    fn update_config(&mut self, cfg: PlatformHotkeysConfig) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let bound_actions = cfg.bound_actions();
        let events = state.matcher.update_config(cfg);
        state.events.extend(events);

        if let PlatformHotkeyBackendStatus::Active { backend, .. } = &state.status {
            let new_status = PlatformHotkeyBackendStatus::Active {
                backend: backend.clone(),
                bound_actions,
            };
            if new_status != state.status {
                state.status = new_status.clone();
                state
                    .events
                    .push(PlatformHotkeyEvent::StatusChanged(new_status));
            }
        }
    }

    fn set_paused(&mut self, paused: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = state.matcher.set_paused(paused);
        state.events.extend(events);
    }

    fn poll_events(&mut self) -> Vec<PlatformHotkeyEvent> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut state.events)
    }

    fn configure_shortcuts(&mut self, _window: Option<&WindowHost>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.configure_calls = state.configure_calls.saturating_add(1);
    }

    fn request_permission(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.permission_requests = state.permission_requests.saturating_add(1);
    }

    fn status(&self) -> PlatformHotkeyBackendStatus {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::{PlatformHotkeyAction, PlatformHotkeyBinding, PlatformModifierSet};

    #[test]
    fn headless_hotkey_backend_injects_events_and_updates_config() {
        let handle = HeadlessHotkeyBackend::default();
        let mut backend: Box<dyn GlobalHotkeyBackend> = Box::new(handle.clone());

        assert_eq!(
            backend.status(),
            PlatformHotkeyBackendStatus::Active {
                backend: "headless".to_string(),
                bound_actions: Vec::new(),
            }
        );

        let cfg = PlatformHotkeysConfig {
            push_to_talk: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyV,
                modifiers: PlatformModifierSet::default(),
            }),
            toggle_mute: Some(PlatformHotkeyBinding {
                key: PlatformHotkeyKey::KeyM,
                modifiers: PlatformModifierSet {
                    ctrl: true,
                    ..PlatformModifierSet::default()
                },
            }),
            toggle_deafen: None,
        };
        backend.update_config(cfg.clone());
        assert_eq!(handle.config(), cfg);

        let expected_status = PlatformHotkeyBackendStatus::Active {
            backend: "headless".to_string(),
            bound_actions: vec![
                PlatformHotkeyAction::PushToTalk,
                PlatformHotkeyAction::ToggleMute,
            ],
        };
        assert_eq!(backend.status(), expected_status);
        assert!(
            backend
                .status()
                .handles_action(PlatformHotkeyAction::PushToTalk)
        );
        assert!(
            !backend
                .status()
                .handles_action(PlatformHotkeyAction::ToggleDeafen)
        );
        assert_eq!(
            backend.poll_events(),
            vec![PlatformHotkeyEvent::StatusChanged(expected_status)]
        );

        // Matcher-driven injection through cloned handle works while backend is boxed.
        handle.inject_key_down(PlatformHotkeyKey::KeyV);
        assert_eq!(
            backend.poll_events(),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::PushToTalk
            )]
        );

        // Pausing while PTT is active emits ForcePttRelease.
        backend.set_paused(true);
        assert!(handle.is_paused());
        assert_eq!(
            backend.poll_events(),
            vec![PlatformHotkeyEvent::ForcePttRelease]
        );
        backend.set_paused(false);
        assert!(!handle.is_paused());

        // Direct event injection and auxiliary trait methods.
        handle.inject_event(PlatformHotkeyEvent::Pressed(
            PlatformHotkeyAction::ToggleDeafen,
        ));
        assert_eq!(
            backend.poll_events(),
            vec![PlatformHotkeyEvent::Pressed(
                PlatformHotkeyAction::ToggleDeafen
            )]
        );
        assert!(backend.poll_events().is_empty());

        backend.configure_shortcuts(None);
        backend.request_permission();
        assert_eq!(handle.configure_calls(), 1);
        assert_eq!(handle.permission_requests(), 1);
    }
}
