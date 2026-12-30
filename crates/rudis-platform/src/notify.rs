//! Cross-platform desktop notifications with headless capture.
//!
//! Uses `notify-rust` on desktop sessions and captures notifications in an
//! in-memory buffer when running in headless mode so tests never touch the OS
//! notification daemon.

use std::io;
use std::sync::{Arc, Mutex};

/// A notification recorded instead of being dispatched to the OS daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedNotification {
    pub title: String,
    pub body: String,
}

/// Dispatches native desktop notifications or captures them in headless mode.
#[derive(Clone, Debug)]
pub struct DesktopNotifier {
    app_name: String,
    intercept: bool,
    captured: Arc<Mutex<Vec<CapturedNotification>>>,
}

impl Default for DesktopNotifier {
    fn default() -> Self {
        Self::new("Rudis")
    }
}

impl DesktopNotifier {
    /// Creates a notifier that sends to the OS daemon unless the process is in
    /// headless mode (`rudis_platform::is_headless()`).
    pub fn new(app_name: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            intercept: false,
            captured: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a notifier that always captures notifications in memory without
    /// touching the OS notification daemon.
    pub fn headless(app_name: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            intercept: true,
            captured: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns `true` when notifications are captured instead of sent to the OS.
    pub fn is_intercepted(&self) -> bool {
        self.intercept || crate::is_headless()
    }

    /// Sends a desktop notification or records it in the headless capture log.
    pub fn notify(&self, title: &str, body: &str) -> io::Result<()> {
        if self.is_intercepted() {
            if let Ok(mut log) = self.captured.lock() {
                log.push(CapturedNotification {
                    title: title.to_string(),
                    body: body.to_string(),
                });
            }
            return Ok(());
        }

        send_system_notification(&self.app_name, title, body)
    }

    /// Returns a snapshot of captured notifications without clearing them.
    pub fn captured(&self) -> Vec<CapturedNotification> {
        self.captured
            .lock()
            .map(|log| log.clone())
            .unwrap_or_default()
    }

    /// Returns all captured notifications and clears the internal buffer.
    pub fn take_captured(&self) -> Vec<CapturedNotification> {
        self.captured
            .lock()
            .map(|mut log| std::mem::take(&mut *log))
            .unwrap_or_default()
    }
}

fn send_system_notification(app_name: &str, title: &str, body: &str) -> io::Result<()> {
    let mut notification = notify_rust::Notification::new();
    notification.summary(title).body(body);
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        notification.appname(app_name);
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = app_name;
    }
    notification
        .show()
        .map(|_| ())
        .map_err(|error| io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_notifier_records_and_drains_notifications() {
        let notifier = DesktopNotifier::headless("Rudis");
        assert!(notifier.is_intercepted());
        notifier.notify("Alice", "Hello").unwrap();
        notifier.notify("Bob", "Ping").unwrap();

        assert_eq!(notifier.captured().len(), 2);
        let taken = notifier.take_captured();
        assert_eq!(
            taken,
            vec![
                CapturedNotification {
                    title: "Alice".to_string(),
                    body: "Hello".to_string(),
                },
                CapturedNotification {
                    title: "Bob".to_string(),
                    body: "Ping".to_string(),
                },
            ]
        );
        assert!(notifier.captured().is_empty());
    }
}
