//! Cross-platform desktop notifications with headless capture.
//!
//! Uses `notify-rust` on desktop sessions and captures notifications in an
//! in-memory buffer when running in headless mode so tests never touch the OS
//! notification daemon.

use std::io;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};

const NOTIFY_QUEUE_CAPACITY: usize = 16;
const NOTIFY_WORKER_NAME: &str = "rudis-notify";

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

#[derive(Clone, Debug, PartialEq, Eq)]
struct NotificationRequest {
    app_name: String,
    title: String,
    body: String,
}

struct NotificationDispatcher {
    sender: SyncSender<NotificationRequest>,
}

impl NotificationDispatcher {
    fn spawn_with<F>(capacity: usize, mut handler: F) -> io::Result<Self>
    where
        F: FnMut(NotificationRequest) + Send + 'static,
    {
        let (sender, receiver) = mpsc::sync_channel::<NotificationRequest>(capacity);
        std::thread::Builder::new()
            .name(NOTIFY_WORKER_NAME.to_string())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    handler(request);
                }
            })?;
        Ok(Self { sender })
    }

    fn enqueue(&self, request: NotificationRequest) -> io::Result<()> {
        match self.sender.try_send(request) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                eprintln!("rudis-notify: notification queue full, dropping notification");
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "desktop notification queue is full",
                ))
            }
            Err(TrySendError::Disconnected(_)) => {
                eprintln!("rudis-notify: notification worker disconnected");
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "desktop notification worker stopped",
                ))
            }
        }
    }
}

fn show_system_notification(request: &NotificationRequest) -> io::Result<()> {
    let mut notification = notify_rust::Notification::new();
    notification
        .appname(&request.app_name)
        .summary(&request.title)
        .body(&request.body);
    #[cfg(windows)]
    notification.app_id(crate::windows::WINDOWS_APP_USER_MODEL_ID);
    notification
        .show()
        .map(|_| ())
        .map_err(|error| io::Error::other(error.to_string()))
}

fn system_dispatcher() -> io::Result<&'static NotificationDispatcher> {
    static DISPATCHER: OnceLock<Option<NotificationDispatcher>> = OnceLock::new();
    let dispatcher = DISPATCHER.get_or_init(|| {
        match NotificationDispatcher::spawn_with(NOTIFY_QUEUE_CAPACITY, |request| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                show_system_notification(&request)
            }));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!("rudis-notify: failed to show desktop notification: {error}");
                }
                Err(_) => {
                    eprintln!("rudis-notify: panic while showing desktop notification");
                }
            }
        }) {
            Ok(dispatcher) => Some(dispatcher),
            Err(error) => {
                eprintln!("rudis-notify: failed to spawn notification worker: {error}");
                None
            }
        }
    });

    dispatcher
        .as_ref()
        .ok_or_else(|| io::Error::other("desktop notification worker failed to start"))
}

fn send_system_notification(app_name: &str, title: &str, body: &str) -> io::Result<()> {
    system_dispatcher()?.enqueue(NotificationRequest {
        app_name: app_name.to_string(),
        title: title.to_string(),
        body: body.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::ThreadId;
    use std::time::Duration;

    struct DeliveredNotification {
        thread_id: ThreadId,
        thread_name: Option<String>,
        request: NotificationRequest,
    }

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

    #[test]
    fn dispatcher_runs_on_dedicated_os_thread_without_blocking_caller() {
        let caller_id = std::thread::current().id();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (delivered_tx, delivered_rx) = mpsc::channel();

        let mut first = true;
        let dispatcher =
            NotificationDispatcher::spawn_with(NOTIFY_QUEUE_CAPACITY, move |request| {
                if first {
                    first = false;
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }
                let current = std::thread::current();
                let _ = delivered_tx.send(DeliveredNotification {
                    thread_id: current.id(),
                    thread_name: current.name().map(str::to_string),
                    request,
                });
            })
            .unwrap();

        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: "First".to_string(),
                body: "Blocking IPC".to_string(),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: "Second".to_string(),
                body: "Queued while worker busy".to_string(),
            })
            .unwrap();

        release_tx.send(()).unwrap();

        let first_delivered = delivered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let second_delivered = delivered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_ne!(first_delivered.thread_id, caller_id);
        assert_eq!(first_delivered.thread_id, second_delivered.thread_id);
        assert_eq!(
            first_delivered.thread_name.as_deref(),
            Some(NOTIFY_WORKER_NAME)
        );
        assert_eq!(first_delivered.request.title, "First");
        assert_eq!(second_delivered.request.title, "Second");
    }

    #[test]
    fn dispatcher_returns_would_block_when_queue_is_full() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (delivered_tx, delivered_rx) = mpsc::channel();

        let mut first = true;
        let dispatcher = NotificationDispatcher::spawn_with(2, move |request| {
            if first {
                first = false;
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }
            let _ = delivered_tx.send(request.title);
        })
        .unwrap();

        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: "0".to_string(),
                body: String::new(),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: "1".to_string(),
                body: String::new(),
            })
            .unwrap();
        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: "2".to_string(),
                body: String::new(),
            })
            .unwrap();

        let overflow = dispatcher.enqueue(NotificationRequest {
            app_name: "Rudis".to_string(),
            title: "3".to_string(),
            body: String::new(),
        });
        assert_eq!(
            overflow.unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "full queue should return WouldBlock without panicking"
        );

        release_tx.send(()).unwrap();

        let delivered: Vec<String> = (0..3)
            .map(|_| delivered_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .collect();
        assert_eq!(delivered, vec!["0", "1", "2"]);
    }

    #[test]
    fn dispatcher_and_headless_notifier_accept_empty_title_and_body() {
        let notifier = DesktopNotifier::headless("Rudis");
        notifier.notify("", "").unwrap();
        assert_eq!(
            notifier.take_captured(),
            vec![CapturedNotification {
                title: String::new(),
                body: String::new(),
            }]
        );

        let (delivered_tx, delivered_rx) = mpsc::channel();
        let dispatcher =
            NotificationDispatcher::spawn_with(NOTIFY_QUEUE_CAPACITY, move |request| {
                let _ = delivered_tx.send(request);
            })
            .unwrap();

        dispatcher
            .enqueue(NotificationRequest {
                app_name: "Rudis".to_string(),
                title: String::new(),
                body: String::new(),
            })
            .unwrap();

        let delivered = delivered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(delivered.title, "");
        assert_eq!(delivered.body, "");
    }

    #[cfg(all(target_os = "linux", feature = "window"))]
    const ISOLATED_NOTIFY_CHILD_ENV: &str = "RUDIS_NOTIFY_ISOLATED_CHILD";

    #[cfg(all(target_os = "linux", feature = "window"))]
    fn run_in_isolated_notify_child_if_parent(test_name: &str) -> bool {
        if std::env::var(ISOLATED_NOTIFY_CHILD_ENV).as_deref() == Ok("1") {
            return false;
        }

        let current_exe = std::env::current_exe().expect("resolve current test binary path");
        let mut command = std::process::Command::new(current_exe);
        command
            .args(["--exact", test_name, "--nocapture"])
            .env(ISOLATED_NOTIFY_CHILD_ENV, "1")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-rudis-test-dbus",
            )
            .env("XDG_RUNTIME_DIR", "/nonexistent-rudis-test-xdg");

        let output = crate::process::run_command_output(&mut command, Duration::from_secs(30))
            .expect("spawn isolated notify test child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated notify child for `{test_name}` failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        true
    }

    #[cfg(all(target_os = "linux", feature = "window"))]
    #[test]
    fn notify_from_tokio_runtimes_does_not_panic() {
        if run_in_isolated_notify_child_if_parent(
            "notify::tests::notify_from_tokio_runtimes_does_not_panic",
        ) {
            return;
        }

        let current_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        current_rt.block_on(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());

            let tokio_thread = std::thread::current().id();
            let (checked_tx, checked_rx) = mpsc::channel();
            let dispatcher =
                NotificationDispatcher::spawn_with(NOTIFY_QUEUE_CAPACITY, move |_request| {
                    let worker_thread = std::thread::current().id();
                    let in_tokio = tokio::runtime::Handle::try_current().is_ok();
                    let _ = checked_tx.send((worker_thread, in_tokio));
                })
                .unwrap();

            dispatcher
                .enqueue(NotificationRequest {
                    app_name: "Rudis".to_string(),
                    title: "Tokio".to_string(),
                    body: "current_thread".to_string(),
                })
                .unwrap();
            let (worker_thread, worker_in_tokio) =
                checked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_ne!(worker_thread, tokio_thread);
            assert!(!worker_in_tokio);

            let notifier = DesktopNotifier::new("Rudis");
            notifier.notify("Rudis", "Tokio current_thread").unwrap();
        });

        let multi_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        multi_rt.block_on(async {
            tokio::spawn(async {
                assert!(tokio::runtime::Handle::try_current().is_ok());
                let notifier = DesktopNotifier::new("Rudis");
                notifier.notify("Rudis", "Tokio multi_thread").unwrap();
                notifier.notify("", "").unwrap();
            })
            .await
            .unwrap();
        });
    }
}
