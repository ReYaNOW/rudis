//! Requests that leave the app for the desktop: native file pickers, the file
//! manager, and the browser. Headless intercepts every one of them and records
//! it in the owning [`ExternalRequestLog`] instead of touching the desktop.

#[cfg(target_os = "macos")]
use crate::macos;
#[cfg(windows)]
use crate::process;
use crate::{HeadlessPolicy, headless_policy, reap_unit_thread, spawn_named};
use std::collections::VecDeque;
#[cfg(windows)]
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
#[cfg(any(
    windows,
    all(unix, not(target_os = "macos"), not(target_os = "android"))
))]
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalRequest {
    PickFile,
    PickFiles,
    PickFolder,
    SaveFile,
    OpenUrl(String),
    RevealPath(PathBuf),
    OpenPath(PathBuf),
}

/// Sending half of one [`ExternalRequestLog`]; cloned into picker worker threads.
#[derive(Clone)]
pub struct ExternalRequestSink {
    sender: std::sync::mpsc::Sender<ExternalRequest>,
    picker_answers: Arc<Mutex<VecDeque<Vec<PathBuf>>>>,
    /// Set for a headless session: its requests never reach the desktop, even
    /// in unit tests where the process-wide headless policy is not installed.
    intercept: bool,
}

/// Requests an app instance would have sent to the desktop, recorded in
/// headless mode only. One per instance so parallel sessions stay isolated.
pub struct ExternalRequestLog {
    sink: ExternalRequestSink,
    rx: std::sync::mpsc::Receiver<ExternalRequest>,
    last: Option<ExternalRequest>,
}

impl Default for ExternalRequestLog {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ExternalRequestLog {
    /// `intercept`: record every request instead of touching the desktop.
    pub fn new(intercept: bool) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let picker_answers = Arc::new(Mutex::new(VecDeque::new()));
        Self {
            sink: ExternalRequestSink {
                sender: tx,
                picker_answers,
                intercept,
            },
            rx,
            last: None,
        }
    }

    pub fn sink(&self) -> &ExternalRequestSink {
        &self.sink
    }

    /// Queues the paths returned by the next intercepted native picker call.
    pub fn queue_picker_answer(&self, paths: Vec<PathBuf>) {
        if let Ok(mut answers) = self.sink.picker_answers.lock() {
            answers.push_back(paths);
        }
    }

    /// Returns the last intercepted request and clears it.
    pub fn take(&mut self) -> Option<ExternalRequest> {
        while let Ok(request) = self.rx.try_recv() {
            self.last = Some(request);
        }
        self.last.take()
    }
}

pub(crate) fn take_picker_answer(sink: &ExternalRequestSink) -> Option<Vec<PathBuf>> {
    sink.picker_answers.lock().ok()?.pop_front()
}

fn take_picker_path(sink: &ExternalRequestSink) -> Option<PathBuf> {
    take_picker_answer(sink)?.into_iter().next()
}

/// `true` when the caller must not touch the desktop: headless records the
/// request instead of opening a picker, browser, or file manager.
pub(crate) fn intercept_external(
    policy: Option<HeadlessPolicy>,
    sink: &ExternalRequestSink,
    request: ExternalRequest,
) -> bool {
    if policy.is_none() && !sink.intercept {
        return false;
    }
    let _ = sink.sender.send(request);
    true
}

/// `true` when this sink's requests are recorded instead of reaching the desktop.
pub fn external_requests_intercepted(sink: &ExternalRequestSink) -> bool {
    headless_policy().is_some() || sink.intercept
}

pub fn pick_file(requests: &ExternalRequestSink, title: &str) -> Option<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::PickFile) {
        return take_picker_path(requests);
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new().set_title(title).pick_file()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = title;
        None
    }
}

pub fn pick_file_with_filter(
    requests: &ExternalRequestSink,
    title: &str,
    filter_name: &str,
    extensions: &[&str],
) -> Option<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::PickFile) {
        return take_picker_path(requests);
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new()
            .set_title(title)
            .add_filter(filter_name, extensions)
            .pick_file()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (title, filter_name, extensions);
        None
    }
}

pub fn pick_files(requests: &ExternalRequestSink, title: &str) -> Vec<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::PickFiles) {
        return take_picker_answer(requests).unwrap_or_default();
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new()
            .set_title(title)
            .pick_files()
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = title;
        Vec::new()
    }
}

pub fn pick_folder(requests: &ExternalRequestSink, title: &str) -> Option<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::PickFolder) {
        return take_picker_path(requests);
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new().set_title(title).pick_folder()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = title;
        None
    }
}

pub fn save_file(requests: &ExternalRequestSink, title: &str, file_name: &str) -> Option<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::SaveFile) {
        return take_picker_path(requests);
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(file_name)
            .save_file()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (title, file_name);
        None
    }
}

pub fn save_file_with_filter(
    requests: &ExternalRequestSink,
    title: &str,
    file_name: &str,
    filter_name: &str,
    extensions: &[&str],
) -> Option<PathBuf> {
    if intercept_external(headless_policy(), requests, ExternalRequest::SaveFile) {
        return take_picker_path(requests);
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(file_name)
            .add_filter(filter_name, extensions)
            .save_file()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (title, file_name, filter_name, extensions);
        None
    }
}

pub fn reveal_path(requests: &ExternalRequestSink, path: &Path) -> io::Result<()> {
    if intercept_external(
        headless_policy(),
        requests,
        ExternalRequest::RevealPath(path.to_path_buf()),
    ) {
        return Ok(());
    }
    spawn_reveal_path(path, false).and_then(reap_child)
}

fn spawn_reveal_path(path: &Path, always_select: bool) -> io::Result<Child> {
    let _ = always_select;
    #[cfg(windows)]
    {
        let mut command = Command::new("explorer.exe");
        if path.is_dir() {
            command.arg(path);
        } else {
            command.arg("/select,").arg(path);
        }
        process::configure_background_command(&mut command);
        command.spawn()
    }
    #[cfg(target_os = "macos")]
    {
        macos::reveal_path(path, always_select)
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        xdg_open_command()?.arg(target).spawn()
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(unix, not(target_os = "macos"), not(target_os = "android"))
    )))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "revealing files is not supported on this platform",
        ))
    }
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn xdg_open_command() -> io::Result<Command> {
    xdg_open_from(crate::resolve_executable(std::ffi::OsStr::new("xdg-open")))
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn xdg_open_from(program: Option<PathBuf>) -> io::Result<Command> {
    program
        .map(Command::new)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "xdg-open was not found on PATH"))
}

/// Opens `path` with the platform's default handler.
pub fn open_path(requests: &ExternalRequestSink, path: &Path) -> io::Result<()> {
    if intercept_external(
        headless_policy(),
        requests,
        ExternalRequest::OpenPath(path.to_path_buf()),
    ) {
        return Ok(());
    }
    match spawn_open_path(path)? {
        Some(child) => reap_child(child),
        None => Ok(()),
    }
}

fn spawn_open_path(path: &Path) -> io::Result<Option<Child>> {
    #[cfg(windows)]
    {
        shell_execute_open(path.as_os_str())?;
        Ok(None)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_path(path).map(Some)
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        xdg_open_command()?.arg(path).spawn().map(Some)
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(unix, not(target_os = "macos"), not(target_os = "android"))
    )))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "opening files is not supported on this platform",
        ))
    }
}

#[cfg(windows)]
fn shell_execute_open(target: &OsStr) -> io::Result<()> {
    use crate::with_com_apartment;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation = OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let target = target
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = with_com_apartment(|| unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    });
    if result as isize > 32 {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "ShellExecuteW failed with code {}",
        result as isize
    )))
}

fn reap_child(mut child: Child) -> io::Result<()> {
    let worker = spawn_named("rudis-open-path-wait", move || {
        let _ = child.wait();
    })?;
    reap_unit_thread(worker);
    Ok(())
}

pub fn open_url(requests: &ExternalRequestSink, url: &str) -> io::Result<()> {
    let parsed =
        url::Url::parse(url).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only http and https URLs may be opened",
        ));
    }
    if intercept_external(
        headless_policy(),
        requests,
        ExternalRequest::OpenUrl(parsed.as_str().to_string()),
    ) {
        return Ok(());
    }

    #[cfg(windows)]
    {
        shell_execute_open(OsStr::new(parsed.as_str()))
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_url(parsed.as_str())
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        xdg_open_command()?
            .arg(parsed.as_str())
            .spawn()
            .and_then(reap_child)
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(unix, not(target_os = "macos"), not(target_os = "android"))
    )))]
    {
        let _ = parsed;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "opening URLs is not supported on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_opener_rejects_non_http_schemes_before_spawning() {
        let mut log = ExternalRequestLog::new(true);
        for url in [
            "file:///tmp/secret",
            "smb://host/share",
            "ms-msdt:foo",
            "javascript:alert(1)",
            "mailto:user@example.com",
            "",
            "not a url",
        ] {
            assert_eq!(
                open_url(log.sink(), url).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(log.take(), None);
        }
    }

    #[test]
    fn headless_policy_intercept_external_records_per_log() {
        let mut log = ExternalRequestLog::default();
        let mut other = ExternalRequestLog::default();
        assert!(!intercept_external(
            None,
            log.sink(),
            ExternalRequest::PickFile
        ));
        assert_eq!(log.take(), None);

        let policy = Some(HeadlessPolicy {
            allow_writes: false,
        });
        let url = ExternalRequest::OpenUrl("https://example.com".to_string());
        assert!(intercept_external(
            policy,
            log.sink(),
            ExternalRequest::PickFile
        ));
        let worker_sink = log.sink().clone();
        let worker_url = url.clone();
        std::thread::spawn(move || intercept_external(policy, &worker_sink, worker_url))
            .join()
            .unwrap();
        assert_eq!(other.take(), None);
        assert_eq!(log.take(), Some(url));
        assert_eq!(log.take(), None);
    }

    #[test]
    fn intercepted_log_resolves_queued_picker_answers_without_desktop() {
        let mut log = ExternalRequestLog::new(true);
        let first = PathBuf::from("/tmp/first.png");
        let second = PathBuf::from("/tmp/save.png");
        log.queue_picker_answer(vec![first.clone()]);
        log.queue_picker_answer(vec![second.clone()]);

        assert!(external_requests_intercepted(log.sink()));
        assert_eq!(pick_file(log.sink(), "Pick"), Some(first));
        assert_eq!(log.take(), Some(ExternalRequest::PickFile));
        assert_eq!(save_file(log.sink(), "Save", "out.png"), Some(second));
        assert_eq!(log.take(), Some(ExternalRequest::SaveFile));
        assert_eq!(pick_file(log.sink(), "Empty"), None);
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn missing_xdg_open_is_not_found_error() {
        let error = xdg_open_from(None).expect_err("missing opener must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn reveal_path_intercepted_records_request_and_returns_ok() {
        let mut log = ExternalRequestLog::new(true);
        let path = PathBuf::from("/tmp/rudis-reveal-test.txt");
        assert!(reveal_path(log.sink(), &path).is_ok());
        assert_eq!(log.take(), Some(ExternalRequest::RevealPath(path)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reap_child_reaps_exited_process_without_zombie() {
        let program = crate::resolve_executable(std::ffi::OsStr::new("true"))
            .expect("true must exist on PATH");
        let child = Command::new(program).spawn().expect("spawn true");
        let pid = child.id();
        reap_child(child).expect("reap_child must succeed");

        let stat_path = format!("/proc/{pid}/stat");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match std::fs::read_to_string(&stat_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                _ if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(stat) => panic!("child pid {pid} was not reaped in time: {stat}"),
                Err(error) => panic!("unexpected error reading {stat_path}: {error}"),
            }
        }
    }
}
