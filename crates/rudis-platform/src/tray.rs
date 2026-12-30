//! Cross-platform system tray integration with graceful degradation.
//!
//! Uses `tray-icon` (`ksni` on Linux without GTK3; native backends on Windows
//! and macOS). In headless mode or when the desktop environment has no status
//! notifier / tray host, [`TrayHandle`] degrades cleanly to an inactive no-op
//! handle without errors or panics.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const SHOW_ITEM_ID: &str = "rudis.tray.show";
const QUIT_ITEM_ID: &str = "rudis.tray.quit";
const SHOW_ITEM_LABEL: &str = "Открыть Rudis";
const QUIT_ITEM_LABEL: &str = "Выйти";
const DEFAULT_ICON_SIZE: u32 = 16;

/// Commands triggered from the system tray icon or its context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    Quit,
}

/// Handle to the native system tray icon.
///
/// Must be created after the UI event loop has started. When running headless
/// or when the host environment does not support a system tray, the handle
/// stays inactive (`is_active() == false`) and all methods are safe no-ops.
pub struct TrayHandle {
    icon: Option<TrayIcon>,
    show_id: MenuId,
    quit_id: MenuId,
    base_tooltip: String,
}

impl TrayHandle {
    /// Creates a system tray icon with the standard Rudis menu
    /// ("Открыть Rudis" / "Выйти").
    ///
    /// Degrades cleanly to an inactive handle in headless mode or when the
    /// platform tray service is unavailable.
    pub fn new(tooltip: impl Into<String>) -> Self {
        Self::new_with_headless(crate::is_headless(), tooltip)
    }

    /// Creates an explicitly headless (inactive) tray handle that never touches
    /// the desktop or D-Bus.
    pub fn headless(tooltip: impl Into<String>) -> Self {
        Self::new_with_headless(true, tooltip)
    }

    /// Creates a tray handle honoring an explicit headless override in addition
    /// to the process-wide headless policy.
    pub fn new_with_headless(headless: bool, tooltip: impl Into<String>) -> Self {
        let base_tooltip = tooltip.into();
        let show_id = MenuId::new(SHOW_ITEM_ID);
        let quit_id = MenuId::new(QUIT_ITEM_ID);

        if headless || crate::is_headless() {
            return Self {
                icon: None,
                show_id,
                quit_id,
                base_tooltip,
            };
        }

        let icon = try_build_tray_icon(&base_tooltip, &show_id, &quit_id);
        Self {
            icon,
            show_id,
            quit_id,
            base_tooltip,
        }
    }

    /// Returns `true` when a live OS tray icon is attached.
    pub fn is_active(&self) -> bool {
        self.icon.is_some()
    }

    /// Polls for the next pending tray command, if any.
    pub fn poll_command(&self) -> Option<TrayCommand> {
        self.icon.as_ref()?;
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.show_id {
                return Some(TrayCommand::ShowWindow);
            }
            if event.id == self.quit_id {
                return Some(TrayCommand::Quit);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if is_activate_event(&event) {
                return Some(TrayCommand::ShowWindow);
            }
        }
        None
    }

    /// Updates the tray tooltip text when active.
    pub fn set_tooltip(&self, tooltip: &str) {
        if let Some(icon) = &self.icon {
            let _ = icon.set_tooltip(Some(tooltip));
        }
    }

    /// Reflects an unread message counter in the tray tooltip when active.
    pub fn set_unread_badge(&self, count: u32) {
        if self.icon.is_none() {
            return;
        }
        if count == 0 {
            self.set_tooltip(&self.base_tooltip);
        } else {
            let label = format!("{} ({count})", self.base_tooltip);
            self.set_tooltip(&label);
        }
    }
}

fn is_activate_event(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

fn try_build_tray_icon(tooltip: &str, show_id: &MenuId, quit_id: &MenuId) -> Option<TrayIcon> {
    let icon = build_default_icon()?;
    let menu = Menu::new();
    let show_item = MenuItem::with_id(show_id.clone(), SHOW_ITEM_LABEL, true, None);
    let quit_item = MenuItem::with_id(quit_id.clone(), QUIT_ITEM_LABEL, true, None);
    menu.append(&show_item).ok()?;
    menu.append(&quit_item).ok()?;

    TrayIconBuilder::new()
        .with_tooltip(tooltip)
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .ok()
}

fn build_default_icon() -> Option<Icon> {
    let size = DEFAULT_ICON_SIZE as usize;
    let mut rgba = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let border = x == 0 || y == 0 || x + 1 == size || y + 1 == size;
            if border {
                rgba.extend_from_slice(&[0x1E, 0x22, 0x2A, 0xFF]);
            } else {
                rgba.extend_from_slice(&[0x58, 0x65, 0xF2, 0xFF]);
            }
        }
    }
    Icon::from_rgba(rgba, DEFAULT_ICON_SIZE, DEFAULT_ICON_SIZE).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_icon_builds_valid_rgba() {
        assert!(build_default_icon().is_some());
    }

    #[test]
    fn headless_tray_is_inactive_and_noop() {
        let tray = TrayHandle::headless("Rudis");
        assert!(!tray.is_active());
        assert_eq!(tray.poll_command(), None);
        tray.set_tooltip("Rudis");
        tray.set_unread_badge(3);
        tray.set_unread_badge(0);
    }
}
