//! Mobile navigation stack and overlay layers (`ScreenStack`).
//!
//! Manages:
//! - Screen stack (`Auth`, `Chats`, `Chat(Uuid)`, `Call`, `Settings`, `MediaViewer`).
//! - Overlay stack (`Scrim`, `BottomSheet` with a 400 ms anti-accidental-dismiss
//!   deadzone, `ContextMenu`, and passive `Toast`).
//! - System `Back` dispatch: pops interactive overlays first, then screens,
//!   and only signals `ExitApp` at the root screen.

use uuid::Uuid;

/// Deadzone after opening a `BottomSheet` during which accidental scrim taps
/// or stray releases do not dismiss the sheet (400 ms).
pub const BOTTOM_SHEET_DEADZONE_NS: u64 = 400_000_000;

/// Primary screens in the O1 mobile navigation hierarchy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScreenId {
    Auth,
    Chats,
    Chat(Uuid),
    Call,
    Settings,
    MediaViewer,
}

/// Semantic kind of an open mobile `BottomSheet`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BottomSheetKind {
    NewChatOrGroup,
    ChatMembersAndSearch,
    ChatAttachPicker,
    CallMore,
    AudioOutputPicker,
    GifEmojiPicker,
}

/// Overlay layer stacked above the active screen.
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayKind {
    Scrim {
        dismissible: bool,
    },
    BottomSheet {
        kind: BottomSheetKind,
        opened_at_ns: u64,
        drag_offset_px: f32,
    },
    ContextMenu {
        anchor_x_px: f32,
        anchor_y_px: f32,
        target_id: Uuid,
    },
    Toast {
        message: String,
        expires_at_ns: u64,
    },
}

impl OverlayKind {
    /// Returns `true` for overlays that capture back navigation and input.
    /// Passive toasts return `false`.
    #[must_use]
    pub const fn is_interactive(&self) -> bool {
        !matches!(self, Self::Toast { .. })
    }
}

/// Identified overlay entry on [`ScreenStack`].
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayLayer {
    pub id: u64,
    pub kind: OverlayKind,
}

/// Outcome of handling the Android system `Back` button/gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackResult {
    DismissedOverlay,
    PoppedScreen(ScreenId),
    ExitApp,
}

/// Navigation stack of screens plus overlay layers.
#[derive(Clone, Debug)]
pub struct ScreenStack {
    screens: Vec<ScreenId>,
    overlays: Vec<OverlayLayer>,
    next_overlay_id: u64,
}

impl Default for ScreenStack {
    fn default() -> Self {
        Self::new(ScreenId::Auth)
    }
}

impl ScreenStack {
    #[must_use]
    pub fn new(root: ScreenId) -> Self {
        Self {
            screens: vec![root],
            overlays: Vec::new(),
            next_overlay_id: 1,
        }
    }

    #[must_use]
    pub fn current_screen(&self) -> ScreenId {
        self.screens.last().copied().unwrap_or(ScreenId::Auth)
    }

    #[must_use]
    pub fn screens(&self) -> &[ScreenId] {
        &self.screens
    }

    #[must_use]
    pub fn overlays(&self) -> &[OverlayLayer] {
        &self.overlays
    }

    pub fn push_screen(&mut self, screen: ScreenId) {
        if self.current_screen() != screen {
            self.screens.push(screen);
        }
    }

    pub fn pop_screen(&mut self) -> Option<ScreenId> {
        if self.screens.len() > 1 {
            self.screens.pop()
        } else {
            None
        }
    }

    /// Replaces the entire screen stack with `root` and clears all interactive overlays.
    pub fn replace_root(&mut self, root: ScreenId) {
        self.screens.clear();
        self.screens.push(root);
        self.overlays.retain(|o| !o.kind.is_interactive());
    }

    /// Retains only screens matching `predicate`, deduplicating adjacent screens
    /// and falling back to `fallback` if the stack would become empty.
    /// Does not modify overlays.
    pub fn retain_screens(
        &mut self,
        mut predicate: impl FnMut(ScreenId) -> bool,
        fallback: ScreenId,
    ) {
        self.screens.retain(|&s| predicate(s));
        self.screens.dedup();
        if self.screens.is_empty() {
            self.screens.push(fallback);
        }
    }

    pub fn push_overlay(&mut self, kind: OverlayKind) -> u64 {
        let id = self.next_overlay_id;
        self.next_overlay_id = self.next_overlay_id.saturating_add(1);
        self.overlays.push(OverlayLayer { id, kind });
        id
    }

    pub fn open_bottom_sheet(&mut self, kind: BottomSheetKind, now_ns: u64) -> u64 {
        self.push_overlay(OverlayKind::BottomSheet {
            kind,
            opened_at_ns: now_ns,
            drag_offset_px: 0.0,
        })
    }

    pub fn show_toast(&mut self, message: impl Into<String>, now_ns: u64, duration_ns: u64) -> u64 {
        self.overlays
            .retain(|o| !matches!(o.kind, OverlayKind::Toast { .. }));
        self.push_overlay(OverlayKind::Toast {
            message: message.into(),
            expires_at_ns: now_ns.saturating_add(duration_ns),
        })
    }

    #[must_use]
    pub fn top_interactive_overlay(&self) -> Option<&OverlayLayer> {
        self.overlays.iter().rev().find(|o| o.kind.is_interactive())
    }

    #[must_use]
    pub fn has_interactive_overlay(&self) -> bool {
        self.top_interactive_overlay().is_some()
    }

    /// Handles a tap on the scrim behind the topmost interactive overlay.
    ///
    /// Returns `true` if an overlay was dismissed. For a `BottomSheet`, taps
    /// within [`BOTTOM_SHEET_DEADZONE_NS`] (400 ms) of opening are ignored.
    pub fn try_dismiss_scrim_tap(&mut self, now_ns: u64) -> bool {
        let Some(idx) = self.overlays.iter().rposition(|o| o.kind.is_interactive()) else {
            return false;
        };
        let can_dismiss = match &self.overlays[idx].kind {
            OverlayKind::Scrim { dismissible } => *dismissible,
            OverlayKind::BottomSheet { opened_at_ns, .. } => {
                now_ns.saturating_sub(*opened_at_ns) >= BOTTOM_SHEET_DEADZONE_NS
            }
            OverlayKind::ContextMenu { .. } => true,
            OverlayKind::Toast { .. } => false,
        };
        if can_dismiss {
            self.overlays.remove(idx);
            true
        } else {
            false
        }
    }

    /// Updates the drag offset (in physical px) of the topmost `BottomSheet`.
    pub fn update_sheet_drag(&mut self, offset_px: f32) {
        if !offset_px.is_finite() {
            return;
        }
        if let Some(layer) = self
            .overlays
            .iter_mut()
            .rev()
            .find(|o| matches!(o.kind, OverlayKind::BottomSheet { .. }))
            && let OverlayKind::BottomSheet { drag_offset_px, .. } = &mut layer.kind
        {
            *drag_offset_px = offset_px.max(0.0).round();
        }
    }

    /// Resets any in-flight `drag_offset_px` on active `BottomSheet` overlays
    /// (e.g. when the application moves to the background).
    pub fn reset_sheet_drag(&mut self) {
        for layer in &mut self.overlays {
            if let OverlayKind::BottomSheet { drag_offset_px, .. } = &mut layer.kind {
                *drag_offset_px = 0.0;
            }
        }
    }

    /// Completes a `BottomSheet` drag gesture. Respects the 400 ms deadzone
    /// when `close == true`, snapping back to `0.0` if blocked or `close == false`.
    pub fn release_sheet_drag(&mut self, close: bool, now_ns: u64) -> bool {
        let Some(idx) = self
            .overlays
            .iter()
            .rposition(|o| matches!(o.kind, OverlayKind::BottomSheet { .. }))
        else {
            return false;
        };
        if let OverlayKind::BottomSheet {
            opened_at_ns,
            drag_offset_px,
            ..
        } = &mut self.overlays[idx].kind
        {
            let past_deadzone = now_ns.saturating_sub(*opened_at_ns) >= BOTTOM_SHEET_DEADZONE_NS;
            if close && past_deadzone {
                self.overlays.remove(idx);
                return true;
            }
            *drag_offset_px = 0.0;
        }
        false
    }

    /// Handles system `Back`: pops topmost interactive overlay first, then
    /// topmost non-root screen, otherwise returns [`BackResult::ExitApp`].
    pub fn on_back(&mut self) -> BackResult {
        if let Some(idx) = self.overlays.iter().rposition(|o| o.kind.is_interactive()) {
            self.overlays.remove(idx);
            return BackResult::DismissedOverlay;
        }
        if let Some(popped) = self.pop_screen() {
            return BackResult::PoppedScreen(popped);
        }
        BackResult::ExitApp
    }

    /// Removes expired toasts and returns `true` if any were removed.
    pub fn expire_toasts(&mut self, now_ns: u64) -> bool {
        let before = self.overlays.len();
        self.overlays.retain(|o| match o.kind {
            OverlayKind::Toast { expires_at_ns, .. } => now_ns < expires_at_ns,
            _ => true,
        });
        self.overlays.len() != before
    }

    /// Returns the soonest toast expiry timestamp (`ns`) if any toast is active.
    #[must_use]
    pub fn next_toast_expiry_ns(&self) -> Option<u64> {
        self.overlays
            .iter()
            .filter_map(|o| match o.kind {
                OverlayKind::Toast { expires_at_ns, .. } => Some(expires_at_ns),
                _ => None,
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bottom_sheet_400ms_deadzone_blocks_accidental_dismiss_and_back_pops_overlay_first() {
        let chat_id = Uuid::new_v4();
        let mut stack = ScreenStack::new(ScreenId::Chats);
        stack.push_screen(ScreenId::Chat(chat_id));

        let t0 = 1_000_000_000_u64;
        stack.open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, t0);
        stack.show_toast("Скопировано", t0, 2_000_000_000);

        // Within 400 ms deadzone (399 ms): scrim tap and drag close are blocked.
        assert!(!stack.try_dismiss_scrim_tap(t0 + 399_000_000));
        assert!(!stack.release_sheet_drag(true, t0 + 200_000_000));
        assert!(stack.has_interactive_overlay());

        // At/after 400 ms: scrim tap dismisses the bottom sheet.
        assert!(stack.try_dismiss_scrim_tap(t0 + BOTTOM_SHEET_DEADZONE_NS));
        assert!(!stack.has_interactive_overlay());

        // Back pops interactive overlay before screen (ignoring passive toast).
        stack.open_bottom_sheet(BottomSheetKind::NewChatOrGroup, t0 + 500_000_000);
        assert_eq!(stack.on_back(), BackResult::DismissedOverlay);
        assert_eq!(stack.current_screen(), ScreenId::Chat(chat_id));

        // Next Back pops Chat -> Chats.
        assert_eq!(
            stack.on_back(),
            BackResult::PoppedScreen(ScreenId::Chat(chat_id))
        );
        assert_eq!(stack.current_screen(), ScreenId::Chats);

        // Next Back at root signals ExitApp.
        assert_eq!(stack.on_back(), BackResult::ExitApp);
    }

    #[test]
    fn test_retain_screens_preserves_overlays_dedups_and_falls_back() {
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let mut stack = ScreenStack::new(ScreenId::Chats);
        stack.push_screen(ScreenId::Chat(chat_a));
        stack.push_screen(ScreenId::Call);
        stack.push_screen(ScreenId::Chat(chat_b));
        stack.open_bottom_sheet(BottomSheetKind::CallMore, 1_000_000);

        stack.retain_screens(|s| s != ScreenId::Chat(chat_a), ScreenId::Chats);
        assert_eq!(
            stack.screens(),
            &[ScreenId::Chats, ScreenId::Call, ScreenId::Chat(chat_b)]
        );
        assert!(stack.has_interactive_overlay());

        // Removing all screens falls back to the requested root while keeping overlays.
        stack.retain_screens(|_| false, ScreenId::Chats);
        assert_eq!(stack.screens(), &[ScreenId::Chats]);
        assert!(stack.has_interactive_overlay());

        // Deduplicates adjacent screens after pruning an intermediate screen.
        let mut dup_stack = ScreenStack::new(ScreenId::Chats);
        dup_stack.push_screen(ScreenId::Chat(chat_a));
        dup_stack.push_screen(ScreenId::Chats);
        dup_stack.retain_screens(|s| s != ScreenId::Chat(chat_a), ScreenId::Chats);
        assert_eq!(dup_stack.screens(), &[ScreenId::Chats]);
    }
}
