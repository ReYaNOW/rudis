//! Cross-platform system tray integration with graceful degradation.
//!
//! Uses `tray-icon` (`ksni` on Linux without GTK3; native backends on Windows
//! and macOS). In headless mode or when the desktop environment has no status
//! notifier / tray host, [`TrayHandle`] degrades cleanly to an inactive no-op
//! handle without errors or panics.

use std::sync::{Arc, Mutex, mpsc};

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
    wake_rx: Option<mpsc::Receiver<TrayCommand>>,
    has_custom_handlers: bool,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.has_custom_handlers {
            MenuEvent::set_event_handler(None);
            TrayIconEvent::set_event_handler(Option::<fn(TrayIconEvent)>::None);
        }
    }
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

    /// Creates a system tray icon that delivers [`TrayCommand`]s via an internal
    /// channel and invokes `on_wake` whenever a command arrives.
    ///
    /// Degrades cleanly to an inactive handle in headless mode or when the
    /// platform tray service is unavailable.
    pub fn new_with_wake<F>(tooltip: impl Into<String>, on_wake: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::new_with_headless_and_wake(crate::is_headless(), tooltip, on_wake)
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
                wake_rx: None,
                has_custom_handlers: false,
            };
        }

        let icon = try_build_tray_icon(&base_tooltip, &show_id, &quit_id);
        Self {
            icon,
            show_id,
            quit_id,
            base_tooltip,
            wake_rx: None,
            has_custom_handlers: false,
        }
    }

    /// Creates a wake-enabled tray handle honoring an explicit headless override
    /// in addition to the process-wide headless policy.
    pub fn new_with_headless_and_wake<F>(
        headless: bool,
        tooltip: impl Into<String>,
        on_wake: F,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let base_tooltip = tooltip.into();
        let show_id = MenuId::new(SHOW_ITEM_ID);
        let quit_id = MenuId::new(QUIT_ITEM_ID);

        if headless || crate::is_headless() {
            return Self {
                icon: None,
                show_id,
                quit_id,
                base_tooltip,
                wake_rx: None,
                has_custom_handlers: false,
            };
        }

        let icon = try_build_tray_icon(&base_tooltip, &show_id, &quit_id);
        if icon.is_none() {
            return Self {
                icon: None,
                show_id,
                quit_id,
                base_tooltip,
                wake_rx: None,
                has_custom_handlers: false,
            };
        }

        let (rx, menu_handler, icon_handler) =
            build_wake_handlers(show_id.clone(), quit_id.clone(), Arc::new(on_wake));
        MenuEvent::set_event_handler(Some(Arc::new(menu_handler)));
        TrayIconEvent::set_event_handler(Some(icon_handler));

        Self {
            icon,
            show_id,
            quit_id,
            base_tooltip,
            wake_rx: Some(rx),
            has_custom_handlers: true,
        }
    }

    /// Returns `true` when a live OS tray icon is attached.
    pub fn is_active(&self) -> bool {
        self.icon.is_some()
    }

    /// Polls for the next pending tray command, if any.
    pub fn poll_command(&self) -> Option<TrayCommand> {
        if let Some(rx) = &self.wake_rx {
            return rx.try_recv().ok();
        }
        self.icon.as_ref()?;
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if let Some(cmd) = map_menu_event(&event, &self.show_id, &self.quit_id) {
                return Some(cmd);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let Some(cmd) = map_tray_icon_event(&event) {
                return Some(cmd);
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

fn map_menu_event(event: &MenuEvent, show_id: &MenuId, quit_id: &MenuId) -> Option<TrayCommand> {
    if event.id == *show_id {
        Some(TrayCommand::ShowWindow)
    } else if event.id == *quit_id {
        Some(TrayCommand::Quit)
    } else {
        None
    }
}

fn map_tray_icon_event(event: &TrayIconEvent) -> Option<TrayCommand> {
    if is_activate_event(event) {
        Some(TrayCommand::ShowWindow)
    } else {
        None
    }
}

fn dispatch_tray_command(
    tx: &Mutex<mpsc::Sender<TrayCommand>>,
    on_wake: &(dyn Fn() + Send + Sync),
    cmd: TrayCommand,
) {
    let sent = tx
        .lock()
        .ok()
        .is_some_and(|sender| sender.send(cmd).is_ok());
    if sent {
        on_wake();
    }
}

fn build_wake_handlers(
    show_id: MenuId,
    quit_id: MenuId,
    on_wake: Arc<dyn Fn() + Send + Sync>,
) -> (
    mpsc::Receiver<TrayCommand>,
    impl Fn(MenuEvent) + Send + Sync + 'static,
    impl Fn(TrayIconEvent) + Send + Sync + 'static,
) {
    let (tx, rx) = mpsc::channel::<TrayCommand>();
    let menu_tx = Arc::new(Mutex::new(tx));
    let icon_tx = Arc::clone(&menu_tx);
    let menu_wake = Arc::clone(&on_wake);
    let icon_wake = on_wake;

    let menu_handler = move |event: MenuEvent| {
        if let Some(cmd) = map_menu_event(&event, &show_id, &quit_id) {
            dispatch_tray_command(&menu_tx, menu_wake.as_ref(), cmd);
        }
    };
    let icon_handler = move |event: TrayIconEvent| {
        if let Some(cmd) = map_tray_icon_event(&event) {
            dispatch_tray_command(&icon_tx, icon_wake.as_ref(), cmd);
        }
    };
    (rx, menu_handler, icon_handler)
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[test]
    fn headless_tray_with_wake_is_inactive_and_never_wakes() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let tray = TrayHandle::new_with_headless_and_wake(true, "Rudis", move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!tray.is_active());
        assert_eq!(tray.poll_command(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn wake_handlers_deliver_commands_and_invoke_wake() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let show_id = MenuId::new(SHOW_ITEM_ID);
        let quit_id = MenuId::new(QUIT_ITEM_ID);
        let (rx, menu_handler, icon_handler) = build_wake_handlers(
            show_id.clone(),
            quit_id.clone(),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let tray = TrayHandle {
            icon: None,
            show_id: show_id.clone(),
            quit_id: quit_id.clone(),
            base_tooltip: "Rudis".to_string(),
            wake_rx: Some(rx),
            has_custom_handlers: false,
        };

        menu_handler(MenuEvent {
            id: show_id.clone(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(tray.poll_command(), Some(TrayCommand::ShowWindow));

        menu_handler(MenuEvent {
            id: quit_id.clone(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(tray.poll_command(), Some(TrayCommand::Quit));

        menu_handler(MenuEvent {
            id: MenuId::new("rudis.tray.unknown"),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(tray.poll_command(), None);

        icon_handler(TrayIconEvent::Click {
            id: tray_icon::TrayIconId::new("rudis"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            activation_token: None,
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(tray.poll_command(), Some(TrayCommand::ShowWindow));

        icon_handler(TrayIconEvent::Click {
            id: tray_icon::TrayIconId::new("rudis"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
            activation_token: None,
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(tray.poll_command(), None);
    }
}
