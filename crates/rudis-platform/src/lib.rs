//! Cross-platform desktop OS abstraction for Rudis.

pub mod desktop_request;
pub mod dirs;
#[cfg(target_os = "macos")]
mod macos;
pub mod notify;
pub mod process;
pub mod secret_store;
pub mod sound;
pub mod tray;
pub mod updater;
mod updater_os;
#[cfg(feature = "window")]
pub mod window_host;
#[cfg(windows)]
mod windows;

pub use desktop_request::{
    ExternalRequest, ExternalRequestLog, ExternalRequestSink, external_requests_intercepted,
    open_path, open_url, pick_file, pick_file_with_filter, pick_files, pick_folder, reveal_path,
    save_file, save_file_with_filter,
};
pub use dirs::{
    APP_DIR_NAME, AppPaths, app_paths, app_paths_for_root, app_root_override, cache_dir,
    config_dir, data_dir, set_app_root_override, state_dir, user_cache_root, user_home_dir,
};
pub use process::{
    ManagedChild, ProcessOutputStream, ProcessTree, StreamedOutput, command_for_executable,
    configure_background_command, resolve_executable, run_command_output,
    run_command_output_cancelable, run_command_stdout_with, run_command_stdout_with_cancelable,
    run_command_streaming_cancelable, spawn_detached, spawn_detached_with_stdin,
};
pub use secret_store::{
    delete_system_user_secret, load_system_user_secret, store_system_user_secret,
};
#[cfg(feature = "window")]
pub use window_host::{HeadlessWindow, WindowHost};

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const PATH_RECORD_PREFIX: &str = "rudis-path-v1:";
const DPAPI_RECORD_PREFIX: &[u8] = b"rudis-dpapi-v1:";
const KEYCHAIN_RECORD_PREFIX: &[u8] = b"rudis-keychain-v1:";
const SECRET_SERVICE_RECORD_PREFIX: &[u8] = b"rudis-secret-service-v1:";
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const CLIPBOARD_RETRY_COUNT: usize = 5;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(8);
const REAPER_POLL_INTERVAL: Duration = Duration::from_millis(50);

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_operation_id() -> String {
    let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{counter}", std::process::id())
}

/// Configures glibc malloc arena and trim thresholds on Linux to keep RSS low.
pub fn configure_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::mallopt(libc::M_ARENA_MAX, 2);
        let _ = libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
        let _ = libc::mallopt(libc::M_TRIM_THRESHOLD, 256 * 1024);
    }
}

/// Releases free heap pages back to the OS on glibc Linux.
pub fn trim_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::malloc_trim(0);
    }
}

/// Resident memory of the current process in KiB, when available.
pub fn current_process_memory_kb() -> Option<usize> {
    #[cfg(windows)]
    {
        windows::current_process_memory_kb()
    }
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status.lines().find_map(|line| {
            let rest = line.strip_prefix("VmRSS:")?;
            rest.split_whitespace().next()?.parse::<usize>().ok()
        })
    }
    #[cfg(target_os = "macos")]
    {
        macos::current_process_memory_kb()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadlessPolicy {
    pub allow_writes: bool,
}

static HEADLESS_POLICY: OnceLock<HeadlessPolicy> = OnceLock::new();

/// Set once before spawning worker threads in headless mode.
pub fn set_headless(policy: HeadlessPolicy) {
    let _ = HEADLESS_POLICY.set(policy);
}

pub fn headless_policy() -> Option<HeadlessPolicy> {
    HEADLESS_POLICY.get().copied()
}

pub fn is_headless() -> bool {
    headless_policy().is_some()
}

pub(crate) fn spawn_named<T, F>(name: impl Into<String>, task: F) -> io::Result<JoinHandle<T>>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    std::thread::Builder::new().name(name.into()).spawn(task)
}

#[cfg(windows)]
pub(crate) fn with_com_apartment<T>(action: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let result = action();
    if hr >= 0 {
        unsafe { CoUninitialize() };
    }
    result
}

fn join_finished_workers(pending: &mut Vec<JoinHandle<()>>) {
    let (finished, running): (Vec<_>, Vec<_>) = std::mem::take(pending)
        .into_iter()
        .partition(JoinHandle::is_finished);
    for worker in finished {
        let _ = worker.join();
    }
    *pending = running;
}

pub(crate) fn reap_unit_thread(worker: JoinHandle<()>) {
    static REAPER: OnceLock<std::sync::mpsc::SyncSender<JoinHandle<()>>> = OnceLock::new();
    let sender = REAPER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<JoinHandle<()>>(32);
        let _ = spawn_named("rudis-thread-reaper", move || {
            let mut pending = Vec::new();
            loop {
                let received = if pending.is_empty() {
                    rx.recv()
                        .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
                } else {
                    rx.recv_timeout(REAPER_POLL_INTERVAL)
                };
                match received {
                    Ok(worker) => pending.push(worker),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                join_finished_workers(&mut pending);
            }
        });
        tx
    });
    if let Err(error) = sender.try_send(worker) {
        match error {
            std::sync::mpsc::TrySendError::Full(worker)
            | std::sync::mpsc::TrySendError::Disconnected(worker) => {
                if worker.is_finished() {
                    let _ = worker.join();
                } else {
                    drop(worker);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformKind {
    Linux,
    Windows,
    Macos,
    Other,
}

pub const CURRENT_PLATFORM: PlatformKind = if cfg!(target_os = "linux") {
    PlatformKind::Linux
} else if cfg!(target_os = "windows") {
    PlatformKind::Windows
} else if cfg!(target_os = "macos") {
    PlatformKind::Macos
} else {
    PlatformKind::Other
};

pub const DEFAULT_ACCENT_COLOR: [f32; 4] = [114.0 / 255.0, 89.0 / 255.0, 175.0 / 255.0, 1.0];

pub fn system_accent_color() -> Option<[f32; 4]> {
    #[cfg(windows)]
    {
        windows::system_accent_color()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[inline(always)]
pub fn finish_present() {
    #[cfg(windows)]
    windows::finish_present();
}

pub fn initialize_gui_application() {
    #[cfg(windows)]
    windows::initialize_gui_application();
}

/// Native file dialogs on macOS must execute on the main thread.
pub const fn native_dialog_requires_main_thread() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(feature = "window")]
pub fn primary_shortcut_modifier(modifiers: winit::keyboard::ModifiersState) -> bool {
    primary_shortcut_for_platform(
        CURRENT_PLATFORM,
        modifiers.control_key(),
        modifiers.alt_key(),
        modifiers.super_key(),
    )
}

#[cfg(feature = "window")]
pub fn word_navigation_modifier(modifiers: winit::keyboard::ModifiersState) -> bool {
    word_modifier_for_platform(
        CURRENT_PLATFORM,
        modifiers.control_key(),
        modifiers.alt_key(),
    )
}

#[cfg(feature = "window")]
pub fn terminal_control_modifier(modifiers: winit::keyboard::ModifiersState) -> bool {
    terminal_modifiers_for_platform(
        CURRENT_PLATFORM,
        modifiers.control_key(),
        modifiers.alt_key(),
    )
    .0
}

#[cfg(feature = "window")]
pub fn terminal_alt_modifier(modifiers: winit::keyboard::ModifiersState) -> bool {
    terminal_modifiers_for_platform(
        CURRENT_PLATFORM,
        modifiers.control_key(),
        modifiers.alt_key(),
    )
    .1
}

#[cfg(feature = "window")]
pub fn text_input_modifiers_allowed(modifiers: winit::keyboard::ModifiersState) -> bool {
    text_input_modifiers_allowed_for_platform(
        CURRENT_PLATFORM,
        modifiers.control_key(),
        modifiers.alt_key(),
        modifiers.super_key(),
    )
}

pub fn primary_modifier_for_platform(
    platform: PlatformKind,
    control: bool,
    super_key: bool,
) -> bool {
    if platform == PlatformKind::Macos {
        super_key
    } else {
        control
    }
}

pub fn primary_shortcut_for_platform(
    platform: PlatformKind,
    control: bool,
    alt: bool,
    super_key: bool,
) -> bool {
    // Windows reports AltGr as Ctrl+Alt; do not consume it as an app shortcut.
    if platform == PlatformKind::Windows && control && alt {
        return false;
    }
    primary_modifier_for_platform(platform, control, super_key)
}

pub fn word_modifier_for_platform(platform: PlatformKind, control: bool, alt: bool) -> bool {
    match platform {
        PlatformKind::Macos => alt,
        PlatformKind::Windows => control && !alt,
        PlatformKind::Linux | PlatformKind::Other => control,
    }
}

pub fn terminal_modifiers_for_platform(
    platform: PlatformKind,
    control: bool,
    alt: bool,
) -> (bool, bool) {
    if platform == PlatformKind::Windows && control && alt {
        (false, false)
    } else {
        (control, alt)
    }
}

pub fn text_input_modifiers_allowed_for_platform(
    platform: PlatformKind,
    control: bool,
    alt: bool,
    super_key: bool,
) -> bool {
    match platform {
        PlatformKind::Windows => !super_key && (control == alt),
        PlatformKind::Macos => !control && !super_key,
        PlatformKind::Linux | PlatformKind::Other => !control && !alt && !super_key,
    }
}

#[cfg(feature = "window")]
pub fn apply_window_attributes(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    #[cfg(target_os = "linux")]
    {
        use winit::platform::wayland::WindowAttributesExtWayland;
        attributes.with_name("rudis", "rudis")
    }
    #[cfg(not(target_os = "linux"))]
    {
        attributes
    }
}

/// Highest refresh rate among connected monitors, in Hz. Main thread only;
/// creates a temporary window-less `EventLoop`, so do not call in a windowed
/// process that already runs an event loop.
#[cfg(all(feature = "window", target_os = "linux"))]
pub fn probe_display_refresh_hz() -> Option<f64> {
    use winit::event_loop::{ActiveEventLoop, EventLoop};

    struct Probe(Option<f64>);
    impl winit::application::ApplicationHandler for Probe {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            self.0 = event_loop
                .available_monitors()
                .filter_map(|monitor| monitor.refresh_rate_millihertz())
                .filter(|&millihertz| millihertz > 0)
                .max()
                .map(|millihertz| f64::from(millihertz) / 1000.0);
            event_loop.exit();
        }
        fn window_event(
            &mut self,
            _event_loop: &ActiveEventLoop,
            _window_id: winit::window::WindowId,
            _event: winit::event::WindowEvent,
        ) {
        }
    }

    static REFRESH_HZ: OnceLock<Option<f64>> = OnceLock::new();
    *REFRESH_HZ.get_or_init(|| {
        let event_loop = EventLoop::builder().build().ok()?;
        let mut probe = Probe(None);
        event_loop.run_app(&mut probe).ok()?;
        probe.0
    })
}

#[derive(Clone, Debug, Eq)]
pub struct PathKey(Vec<u8>);

impl PathKey {
    pub fn new(path: &Path) -> Self {
        Self::for_platform(path, CURRENT_PLATFORM)
    }

    pub fn for_platform(path: &Path, platform: PlatformKind) -> Self {
        Self(normalized_path_bytes(path, platform))
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

impl PartialEq for PathKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Hash for PathKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

pub fn paths_equal(left: &Path, right: &Path) -> bool {
    PathKey::new(left) == PathKey::new(right)
}

pub fn path_is_within(path: &Path, root: &Path) -> bool {
    path_is_within_for_platform(path, root, CURRENT_PLATFORM)
}

pub fn path_is_within_for_platform(path: &Path, root: &Path, platform: PlatformKind) -> bool {
    #[cfg(windows)]
    if platform == PlatformKind::Windows {
        return windows::path_is_within(path, root);
    }

    let path = PathKey::for_platform(path, platform);
    let root = PathKey::for_platform(root, platform);
    if path == root {
        return true;
    }
    let separator = if platform == PlatformKind::Windows {
        b'\\'
    } else {
        b'/'
    };
    let root_bytes = root.as_bytes();
    path.as_bytes().starts_with(root_bytes)
        && (root_bytes.last() == Some(&separator)
            || path.as_bytes().get(root_bytes.len()) == Some(&separator))
}

pub fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Some(relative.to_path_buf());
    }

    #[cfg(windows)]
    {
        windows::relative_to(path, root)
    }

    #[cfg(not(windows))]
    {
        if !path_is_within(path, root) {
            return None;
        }

        let path_normalized = normalized_path_bytes(path, CURRENT_PLATFORM);
        let root_normalized = normalized_path_bytes(root, CURRENT_PLATFORM);
        let suffix = path_normalized.get(root_normalized.len()..)?;
        let suffix = suffix
            .iter()
            .position(|byte| !matches!(*byte, b'/' | b'\\'))
            .map(|start| &suffix[start..])
            .unwrap_or_default();
        normalized_bytes_to_path(suffix)
    }
}

pub fn is_absolute(path: &Path) -> bool {
    path.is_absolute()
}

pub fn canonicalize_or_absolutize(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        #[cfg(windows)]
        return windows::without_extended_prefix(&path);
        #[cfg(target_os = "macos")]
        return macos_visible_path(&path);
        #[cfg(not(any(windows, target_os = "macos")))]
        return path;
    }
    if is_absolute(path) {
        #[cfg(windows)]
        return windows::without_extended_prefix(path);
        #[cfg(not(windows))]
        return path.to_path_buf();
    }
    std::env::current_dir().unwrap_or_default().join(path)
}

pub fn dedup_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut unique = Vec::new();
    for path in paths {
        if seen.insert(PathKey::new(&path)) {
            unique.push(path);
        }
    }
    unique
}

fn normalized_path_bytes(path: &Path, platform: PlatformKind) -> Vec<u8> {
    if platform == PlatformKind::Windows {
        #[cfg(windows)]
        {
            return windows::normalized_path_bytes(path);
        }
        #[cfg(not(windows))]
        return normalize_windows_path(&path.to_string_lossy()).into_bytes();
    }

    #[cfg(unix)]
    if platform == CURRENT_PLATFORM {
        use std::os::unix::ffi::OsStrExt;
        let normalized = normalize_unix_path_bytes(path.as_os_str().as_bytes());
        return if platform == PlatformKind::Macos {
            normalize_macos_alias_bytes(&normalized)
        } else {
            normalized
        };
    }

    let normalized = normalize_unix_path_bytes(path.to_string_lossy().as_bytes());
    if platform == PlatformKind::Macos {
        normalize_macos_alias_bytes(&normalized)
    } else {
        normalized
    }
}

#[cfg(unix)]
fn normalized_bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(all(not(unix), not(windows)))]
fn normalized_bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    Some(PathBuf::from(String::from_utf8(bytes.to_vec()).ok()?))
}

fn normalize_macos_alias_bytes(path: &[u8]) -> Vec<u8> {
    const ALIASES: [(&[u8], &[u8]); 3] = [
        (b"/private/var", b"/var"),
        (b"/private/tmp", b"/tmp"),
        (b"/private/etc", b"/etc"),
    ];
    for (private, visible) in ALIASES {
        if path == private {
            return visible.to_vec();
        }
        if path.starts_with(private) && path.get(private.len()) == Some(&b'/') {
            let mut normalized = Vec::with_capacity(path.len() - b"/private".len());
            normalized.extend_from_slice(visible);
            normalized.extend_from_slice(&path[private.len()..]);
            return normalized;
        }
    }
    path.to_vec()
}

#[cfg(target_os = "macos")]
fn macos_visible_path(path: &Path) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    PathBuf::from(OsString::from_vec(normalize_macos_alias_bytes(
        path.as_os_str().as_bytes(),
    )))
}

fn normalize_unix_path_bytes(raw: &[u8]) -> Vec<u8> {
    let absolute = raw.first() == Some(&b'/');
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in raw.split(|byte| *byte == b'/') {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." {
            if parts.last().is_some_and(|last| *last != b"..") {
                parts.pop();
            } else if !absolute {
                parts.push(part);
            }
            continue;
        }
        parts.push(part);
    }

    let mut out = Vec::with_capacity(raw.len());
    if absolute {
        out.push(b'/');
    }
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if out.is_empty() && absolute {
        out.push(b'/');
    }
    out
}

#[cfg(not(windows))]
fn normalize_windows_path(raw: &str) -> String {
    let mut path = raw.replace('/', "\\");
    if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        path = format!("\\\\{rest}");
    } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
        path = rest.to_string();
    } else if let Some(rest) = path.strip_prefix("\\??\\") {
        path = rest.to_string();
    }
    path = path.to_lowercase();

    let (prefix, rest, rooted, min_parts) = if let Some(rest) = path.strip_prefix("\\\\") {
        ("\\\\".to_string(), rest, true, 2usize)
    } else if path.as_bytes().get(1) == Some(&b':') {
        let prefix = path[..2].to_string();
        let rest = &path[2..];
        let rooted = rest.starts_with('\\');
        (prefix, rest.trim_start_matches('\\'), rooted, 0usize)
    } else if let Some(rest) = path.strip_prefix('\\') {
        ("\\".to_string(), rest, true, 0usize)
    } else {
        (String::new(), path.as_str(), false, 0usize)
    };

    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if parts.len() > min_parts && parts.last().is_some_and(|last| *last != "..") {
                parts.pop();
            } else if !rooted {
                parts.push(part);
            }
            continue;
        }
        parts.push(part);
    }

    let mut out = prefix;
    if rooted && !out.ends_with('\\') {
        out.push('\\');
    }
    for part in parts {
        if (!out.is_empty() && !out.ends_with('\\') && !out.ends_with(':'))
            || (out.ends_with(':') && rooted)
        {
            out.push('\\');
        }
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('.');
    }
    out
}

pub fn encode_persisted_path(path: &Path) -> String {
    encode_persisted_path_for_platform(path, CURRENT_PLATFORM)
}

pub fn encode_persisted_path_for_platform(path: &Path, platform: PlatformKind) -> String {
    let (kind, bytes) = if platform == PlatformKind::Windows {
        ("w", path_to_utf16_bytes(path))
    } else {
        ("u", path_to_unix_bytes(path))
    };
    format!("{PATH_RECORD_PREFIX}{kind}:{}", hex_encode(&bytes))
}

pub fn decode_persisted_path(record: &str) -> Option<PathBuf> {
    let Some(encoded) = record.strip_prefix(PATH_RECORD_PREFIX) else {
        return Some(PathBuf::from(record));
    };
    let (kind, encoded) = encoded.split_once(':')?;
    let bytes = hex_decode(encoded)?;
    match kind {
        "w" => utf16_bytes_to_path(&bytes),
        "u" => unix_bytes_to_path(&bytes),
        _ => None,
    }
}

fn path_to_utf16_bytes(path: &Path) -> Vec<u8> {
    #[cfg(windows)]
    let words: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().collect()
    };
    #[cfg(not(windows))]
    let words: Vec<u16> = path.to_string_lossy().encode_utf16().collect();

    let mut bytes = Vec::with_capacity(words.len() * 2);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes
}

fn utf16_bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let words = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_wide(&words)))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(String::from_utf16(&words).ok()?))
    }
}

fn path_to_unix_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

fn unix_bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes.to_vec())))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8(bytes.to_vec()).ok()?))
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(encoded: &str) -> Option<Vec<u8>> {
    if !encoded.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(encoded.len() / 2);
    let bytes = encoded.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        out.push((hex_digit(pair[0])? << 4) | hex_digit(pair[1])?);
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Protects `bytes` using the OS native secret backend:
/// - Windows: DPAPI (`rudis-dpapi-v1:<hex>`).
/// - macOS: Keychain (`com.rudis.Rudis`, returns marker `rudis-keychain-v1:`).
/// - Linux: Secret Service via `secret-tool` (returns marker `rudis-secret-service-v1:`).
pub fn seal_user_secret(bytes: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
    seal_user_secret_for(headless_policy(), bytes, purpose)
}

pub(crate) fn seal_user_secret_for(
    headless: Option<HeadlessPolicy>,
    bytes: &[u8],
    purpose: &str,
) -> io::Result<Vec<u8>> {
    secret_store::validate_purpose(purpose)?;
    if headless.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "user secret sealing is disabled in headless mode",
        ));
    }

    #[cfg(windows)]
    {
        let protected = windows::protect_user_secret(bytes, purpose)?;
        let mut record = Vec::with_capacity(DPAPI_RECORD_PREFIX.len() + protected.len() * 2);
        record.extend_from_slice(DPAPI_RECORD_PREFIX);
        record.extend_from_slice(hex_encode(&protected).as_bytes());
        Ok(record)
    }
    #[cfg(target_os = "macos")]
    {
        macos::store_keychain_secret(purpose, bytes)?;
        Ok(KEYCHAIN_RECORD_PREFIX.to_vec())
    }
    #[cfg(target_os = "linux")]
    {
        secret_store::store_secret_for(headless, purpose, bytes)?;
        Ok(SECRET_SERVICE_RECORD_PREFIX.to_vec())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = bytes;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform does not provide native user secret sealing",
        ))
    }
}

/// Opens a record produced by [`seal_user_secret`]. Plaintext records without a
/// known prefix are returned as-is to support migration from unsealed storage.
pub fn open_user_secret(record: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
    open_user_secret_for(headless_policy(), record, purpose)
}

pub(crate) fn open_user_secret_for(
    headless: Option<HeadlessPolicy>,
    record: &[u8],
    purpose: &str,
) -> io::Result<Vec<u8>> {
    if record == SECRET_SERVICE_RECORD_PREFIX {
        secret_store::validate_purpose(purpose)?;
        #[cfg(target_os = "linux")]
        {
            return secret_store::load_secret_for(headless, purpose)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Linux Secret Service record was not found",
                )
            });
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = headless;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux Secret Service record cannot be opened on this platform",
            ));
        }
    }
    if record == KEYCHAIN_RECORD_PREFIX {
        secret_store::validate_purpose(purpose)?;
        #[cfg(target_os = "macos")]
        {
            if headless.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "macOS Keychain access is disabled in headless mode",
                ));
            }
            return macos::load_keychain_secret(purpose);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = headless;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "macOS Keychain record cannot be opened on this platform",
            ));
        }
    }
    let Some(encoded) = record.strip_prefix(DPAPI_RECORD_PREFIX) else {
        return Ok(record.to_vec());
    };
    secret_store::validate_purpose(purpose)?;
    let encoded = std::str::from_utf8(encoded)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let protected = hex_decode(encoded)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid DPAPI record"))?;
    #[cfg(windows)]
    {
        if headless.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows DPAPI access is disabled in headless mode",
            ));
        }
        windows::unprotect_user_secret(&protected, purpose)
    }
    #[cfg(not(windows))]
    {
        let _ = (headless, protected);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows DPAPI record cannot be opened on this platform",
        ))
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_impl(path, bytes, false)
}

/// Atomically writes secret bytes with owner-only permissions (`0600` inside a
/// `0700` parent directory on Unix).
pub fn atomic_write_secret(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_impl(path, bytes, true)
}

fn atomic_write_impl(path: &Path, bytes: &[u8], secret: bool) -> io::Result<()> {
    let resolved_path = fs::symlink_metadata(path)
        .ok()
        .filter(metadata_is_link)
        .map(|_| fs::canonicalize(path))
        .transpose()?;
    let path = resolved_path.as_deref().unwrap_or(path);
    let parent = path.parent().filter(|path| !path.as_os_str().is_empty());
    if let Some(parent) = parent {
        if secret {
            ensure_secret_parent_dir(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
    }

    let preserved_permissions = if secret {
        None
    } else {
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions())
    };
    let (temp_path, mut file) = create_atomic_temp_file(path, secret)?;
    let result = (|| {
        if secret {
            set_secret_permissions(&file)?;
        }
        file.write_all(bytes)?;
        file.flush()?;
        if let Some(permissions) = preserved_permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        drop(file);
        replace_file_with_retry(&temp_path, path)?;
        sync_parent_directory(parent);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn ensure_secret_parent_dir(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(parent)
    }
}

fn set_secret_permissions(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn create_atomic_temp_file(path: &Path, secret: bool) -> io::Result<(PathBuf, File)> {
    let mut last_error = None;
    for _ in 0..64 {
        let temp_path = temporary_sibling_path(path);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret;
        match options.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate a unique atomic-save temporary file",
        )
    }))
}

fn temporary_sibling_path(path: &Path) -> PathBuf {
    let name = OsString::from(format!(".rudis-save-{}.tmp", next_operation_id()));
    path.with_file_name(name)
}

fn replace_file_with_retry(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    let attempts = if cfg!(windows) { 5 } else { 1 };
    let mut last_error = None;
    for attempt in 0..attempts {
        match replace_file(temp_path, target_path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let retry = should_retry_replace(&error);
                last_error = Some(error);
                if !retry || attempt + 1 == attempts {
                    break;
                }
                std::thread::sleep(Duration::from_millis(12 * (attempt as u64 + 1)));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("atomic file replace failed")))
}

fn should_retry_replace(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

#[cfg(windows)]
fn replace_file(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        REPLACEFILE_IGNORE_MERGE_ERRORS, REPLACEFILE_WRITE_THROUGH, ReplaceFileW,
    };

    let temp = windows_wide_path(temp_path);
    let target = windows_wide_path(target_path);
    let replaced = if path_entry_exists(target_path) {
        unsafe {
            ReplaceFileW(
                target.as_ptr(),
                temp.as_ptr(),
                std::ptr::null(),
                REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_WRITE_THROUGH,
                std::ptr::null(),
                std::ptr::null(),
            )
        }
    } else {
        0
    };
    if replaced != 0 {
        return Ok(());
    }

    let moved = unsafe {
        MoveFileExW(
            temp.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn windows_wide_path(path: &Path) -> Vec<u16> {
    windows::extended_length_path(&canonicalize_or_absolutize(path))
}

#[cfg(not(windows))]
fn replace_file(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    fs::rename(temp_path, target_path)
}

#[cfg(unix)]
fn sync_parent_directory(parent: Option<&Path>) {
    if let Some(parent) = parent
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_parent: Option<&Path>) {}

pub fn validate_child_name(name: &str) -> Result<(), &'static str> {
    validate_child_name_for_platform(name, CURRENT_PLATFORM)
}

pub fn validate_child_name_for_platform(
    name: &str,
    platform: PlatformKind,
) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("name is empty or reserved");
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err("name contains a path separator");
    }
    if platform != PlatformKind::Windows {
        return Ok(());
    }
    if name
        .chars()
        .any(|ch| ch <= '\u{1f}' || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("name contains a character forbidden by Windows");
    }
    if name.ends_with(['.', ' ']) {
        return Err("Windows names cannot end with a dot or space");
    }
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(['.', ' '])
        .to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|suffix| suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9'));
    if reserved {
        return Err("name is reserved by Windows");
    }
    Ok(())
}

pub fn is_cross_device_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(17)
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(18)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

pub fn metadata_is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_type().is_symlink()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn remove_path_entry(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata_is_link(&metadata) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
            if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                return fs::remove_dir(path);
            }
        }
        return fs::remove_file(path);
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn rename_path(source: &Path, destination: &Path) -> io::Result<()> {
    if source == destination {
        return Ok(());
    }
    if paths_equal(source, destination) {
        let parent = source.parent().unwrap_or_else(|| Path::new("."));
        let temp = (0..64)
            .map(|_| parent.join(format!(".rudis-case-rename-{}", next_operation_id())))
            .find(|candidate| !path_entry_exists(candidate))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "failed to allocate a temporary path for case-only rename",
                )
            })?;
        fs::rename(source, &temp)?;
        match fs::rename(&temp, destination) {
            Ok(()) => Ok(()),
            Err(error) => match fs::rename(&temp, source) {
                Ok(()) => Err(error),
                Err(rollback) => Err(io::Error::new(
                    error.kind(),
                    format!(
                        "{error}; failed to roll back temporary rename {} -> {}: {rollback}",
                        temp.display(),
                        source.display()
                    ),
                )),
            },
        }
    } else {
        fs::rename(source, destination)
    }
}

pub fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    let target = fs::read_link(source)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, destination)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
        let target_is_dir = fs::symlink_metadata(source)
            .map(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0)
            .or_else(|_| fs::metadata(source).map(|metadata| metadata.is_dir()))
            .unwrap_or(false);
        if target_is_dir {
            std::os::windows::fs::symlink_dir(target, destination)
        } else {
            std::os::windows::fs::symlink_file(target, destination)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symbolic links are not supported on this platform",
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardError {
    ContentNotAvailable,
    NotSupported,
    Backend(String),
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContentNotAvailable => write!(f, "clipboard content is not available"),
            Self::NotSupported => write!(f, "clipboard is not supported on this platform"),
            Self::Backend(message) => write!(f, "clipboard error: {message}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
impl From<arboard::Error> for ClipboardError {
    fn from(error: arboard::Error) -> Self {
        match error {
            arboard::Error::ContentNotAvailable => Self::ContentNotAvailable,
            arboard::Error::ClipboardNotSupported => Self::NotSupported,
            other => Self::Backend(other.to_string()),
        }
    }
}

pub struct Clipboard {
    backend: ClipboardBackend,
}

enum ClipboardBackend {
    /// System clipboard not connected yet: connecting talks to the display
    /// server, so defer it until first use instead of blocking startup.
    Deferred,
    Unavailable,
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    System(arboard::Clipboard),
    InMemory(Option<String>),
}

impl Clipboard {
    pub fn deferred_system() -> Self {
        Self {
            backend: ClipboardBackend::Deferred,
        }
    }

    pub fn in_memory() -> Self {
        Self {
            backend: ClipboardBackend::InMemory(None),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    fn system_mut(&mut self) -> Result<&mut arboard::Clipboard, ClipboardError> {
        if matches!(self.backend, ClipboardBackend::Deferred) {
            self.backend = match arboard::Clipboard::new() {
                Ok(inner) => ClipboardBackend::System(inner),
                Err(_) => ClipboardBackend::Unavailable,
            };
        }
        match &mut self.backend {
            ClipboardBackend::System(inner) => Ok(inner),
            _ => Err(ClipboardError::NotSupported),
        }
    }

    pub fn is_in_memory(&self) -> bool {
        matches!(&self.backend, ClipboardBackend::InMemory(_))
    }

    pub fn in_memory_text(&self) -> Option<&str> {
        match &self.backend {
            ClipboardBackend::InMemory(text) => text.as_deref(),
            _ => None,
        }
    }

    pub fn set_text(&mut self, text: String) -> Result<(), ClipboardError> {
        if let ClipboardBackend::InMemory(contents) = &mut self.backend {
            *contents = Some(text);
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            clipboard_retry(|| inner.set_text(text.clone()).map_err(ClipboardError::from))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            let _ = text;
            Err(ClipboardError::NotSupported)
        }
    }

    pub fn get_text(&mut self) -> Result<String, ClipboardError> {
        match &self.backend {
            ClipboardBackend::InMemory(Some(text)) => return Ok(text.clone()),
            ClipboardBackend::InMemory(None) => return Err(ClipboardError::ContentNotAvailable),
            _ => {}
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            clipboard_retry(|| inner.get_text().map_err(ClipboardError::from))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            Err(ClipboardError::NotSupported)
        }
    }

    pub fn get_file_list(&mut self) -> Result<Vec<PathBuf>, ClipboardError> {
        if matches!(self.backend, ClipboardBackend::InMemory(_)) {
            return Ok(Vec::new());
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            let paths = clipboard_retry(|| inner.get().file_list().map_err(ClipboardError::from))?;
            #[cfg(target_os = "linux")]
            let paths = {
                let mut paths = paths;
                normalize_linux_arboard_file_list(&mut paths);
                paths
            };
            Ok(paths)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            Err(ClipboardError::NotSupported)
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn normalize_linux_arboard_file_list(paths: &mut [PathBuf]) {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    // text/uri-list uses CRLF; strip a trailing transport CR before paths enter app code.
    for path in paths {
        if path.as_os_str().as_bytes().last() != Some(&b'\r') {
            continue;
        }
        let mut bytes = std::mem::take(path).into_os_string().into_vec();
        bytes.pop();
        *path = PathBuf::from(OsString::from_vec(bytes));
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn clipboard_retry<T>(
    mut action: impl FnMut() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    let attempts = if cfg!(windows) {
        CLIPBOARD_RETRY_COUNT
    } else {
        1
    };
    let mut last_error = None;
    for attempt in 0..attempts {
        match action() {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(CLIPBOARD_RETRY_DELAY);
        }
    }
    Err(last_error.unwrap_or(ClipboardError::NotSupported))
}

#[cfg(test)]
mod tests;
