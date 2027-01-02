//! Platform bridges connecting `rudis-core` traits to `rudis-platform`, `winit`, and `rudis-rtc`.
//!
//! All disk I/O, secret sealing, notifications, and media engine operations happen on
//! `rudis-core`'s background worker thread rather than the `winit` UI thread.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

use rudis_core::CoreRuntime;
use rudis_core::traits::{
    FrameSink, MediaEngine, NotificationSink, PartFileStorage, SecretStore, SecretStoreError,
    StateStorage, StorageError, StoredFileEntry, UiVideoFrame, UiWaker,
};
use rudis_core::ui_contract::AttachmentLoadState;
use rudis_platform::notify::DesktopNotifier;
use rudis_platform::sound::SoundPlayer;
use rudis_ui::FilePickMode;
use uuid::Uuid;
use winit::event_loop::EventLoopProxy;

const SECRET_PURPOSE_PREFIX: &str = "rudis.secret.";
const DPAPI_RECORD_PREFIX: &[u8] = b"rudis-dpapi-v1:";
const KEYCHAIN_RECORD_PREFIX: &[u8] = b"rudis-keychain-v1:";
const SECRET_SERVICE_RECORD_PREFIX: &[u8] = b"rudis-secret-service-v1:";

/// Custom events delivered from background workers to the `winit` event loop.
#[derive(Debug)]
pub enum DesktopUserEvent {
    CoreWake,
    TrayWake,
    UnreadBadge(u32),
    ClipboardText(String),
    FilePicked {
        expected_user_id: Option<Uuid>,
        target_chat_id: Option<Uuid>,
        mode: FilePickMode,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    AvatarPicked {
        expected_user_id: Option<Uuid>,
        filename: String,
        bytes: Vec<u8>,
    },
    AvatarPickFailed {
        expected_user_id: Option<Uuid>,
        message: String,
    },
    SaveFileChosen {
        attachment_id: Uuid,
        user_id: Option<Uuid>,
        dest_path: PathBuf,
    },
    RestartForUpdate(rudis_platform::updater::PreparedUpdate),
    Shutdown,
}

/// Runs a native file dialog on the main thread when required by the platform (macOS),
/// and always runs the post-selection work (such as disk I/O) on a background thread.
pub fn dispatch_dialog_then_background<T, D, F>(
    requires_main_thread: bool,
    thread_name: &'static str,
    run_dialog: D,
    on_selected: F,
) where
    T: Send + 'static,
    D: FnOnce() -> Option<T> + Send + 'static,
    F: FnOnce(T) + Send + 'static,
{
    if requires_main_thread {
        if let Some(selected) = run_dialog() {
            let _ = thread::Builder::new()
                .name(thread_name.to_string())
                .spawn(move || on_selected(selected));
        }
    } else {
        let _ = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                if let Some(selected) = run_dialog() {
                    on_selected(selected);
                }
            });
    }
}

/// Pending user-initiated attachment save awaiting download completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAttachmentSave {
    pub user_id: Option<Uuid>,
    pub dest_path: PathBuf,
    pub saw_loading: bool,
}

/// Outcome of registering a user-chosen save destination against current attachment state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveRegistrationOutcome {
    /// Attachment is already cached locally; copy immediately without re-downloading.
    CopyNow {
        rel_path: String,
        dest_path: PathBuf,
    },
    /// Attachment is not ready yet; request a download from core.
    NeedDownload,
}

pub fn register_pending_save(
    pending_saves: &mut HashMap<Uuid, PendingAttachmentSave>,
    attachment_id: Uuid,
    user_id: Option<Uuid>,
    dest_path: PathBuf,
    current_state: Option<&AttachmentLoadState>,
) -> SaveRegistrationOutcome {
    if let Some(AttachmentLoadState::Ready {
        local_path: Some(rel_path),
    }) = current_state
    {
        pending_saves.remove(&attachment_id);
        return SaveRegistrationOutcome::CopyNow {
            rel_path: rel_path.clone(),
            dest_path,
        };
    }

    pending_saves.insert(
        attachment_id,
        PendingAttachmentSave {
            user_id,
            dest_path,
            saw_loading: false,
        },
    );
    SaveRegistrationOutcome::NeedDownload
}

pub fn collect_completed_attachment_saves(
    pending_saves: &mut HashMap<Uuid, PendingAttachmentSave>,
    current_user_id: Option<Uuid>,
    attachment_states: &HashMap<Uuid, AttachmentLoadState>,
) -> Vec<(Uuid, String, PathBuf)> {
    if pending_saves.is_empty() {
        return Vec::new();
    }
    pending_saves
        .retain(|_, pending| current_user_id.is_some() && pending.user_id == current_user_id);
    if pending_saves.is_empty() {
        return Vec::new();
    }
    let mut ready_to_copy = Vec::new();
    let mut failed_ids = Vec::new();
    for (&attachment_id, pending) in pending_saves.iter_mut() {
        match attachment_states.get(&attachment_id) {
            Some(AttachmentLoadState::Loading { .. }) => {
                pending.saw_loading = true;
            }
            Some(AttachmentLoadState::Ready {
                local_path: Some(rel_path),
            }) => {
                ready_to_copy.push((attachment_id, rel_path.clone(), pending.dest_path.clone()));
            }
            Some(AttachmentLoadState::Failed(_)) if pending.saw_loading => {
                failed_ids.push(attachment_id);
            }
            _ => {}
        }
    }
    for id in failed_ids {
        pending_saves.remove(&id);
    }
    for (attachment_id, _, _) in &ready_to_copy {
        pending_saves.remove(attachment_id);
    }
    ready_to_copy
}

/// File-backed [`StateStorage`] rooted in `rudis_platform::app_paths().state`.
///
/// Every write uses [`rudis_platform::atomic_write`] and every relative path is validated
/// against traversal and platform filename rules.
#[derive(Clone, Debug)]
pub struct PlatformStateStorage {
    root: PathBuf,
}

impl PlatformStateStorage {
    /// Creates storage rooted at `rudis_platform::app_paths().state`.
    pub fn from_app_paths() -> Self {
        Self::new(rudis_platform::app_paths().state)
    }

    /// Creates storage rooted at an explicit directory (primarily for tests).
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Returns the root directory used by this storage instance.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn ensure_no_symlink_at(path: &Path, rel: &str) -> Result<(), StorageError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if rudis_platform::metadata_is_link(&meta) => {
                Err(StorageError::InvalidPath(format!(
                    "refusing to access symlink in storage path '{rel}': {}",
                    path.display()
                )))
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn resolve_rel(&self, rel: &str, allow_empty: bool) -> Result<(String, PathBuf), StorageError> {
        if rel.contains('\\') || rel.contains('\0') {
            return Err(StorageError::InvalidPath(rel.to_string()));
        }
        if rel.starts_with('/') || Path::new(rel).is_absolute() {
            return Err(StorageError::InvalidPath(rel.to_string()));
        }

        let trimmed = rel.trim_end_matches('/');
        if trimmed.is_empty() {
            if allow_empty {
                Self::ensure_no_symlink_at(&self.root, rel)?;
                return Ok((String::new(), self.root.clone()));
            }
            return Err(StorageError::InvalidPath("empty storage path".to_string()));
        }

        Self::ensure_no_symlink_at(&self.root, rel)?;
        let mut normalized_parts = Vec::new();
        let mut full = self.root.clone();
        for segment in trimmed.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains(':')
                || rudis_platform::validate_child_name(segment).is_err()
            {
                return Err(StorageError::InvalidPath(rel.to_string()));
            }
            normalized_parts.push(segment);
            full.push(segment);
            Self::ensure_no_symlink_at(&full, rel)?;
        }

        if !rudis_platform::path_is_within(&full, &self.root) {
            return Err(StorageError::InvalidPath(rel.to_string()));
        }

        Ok((normalized_parts.join("/"), full))
    }

    fn collect_files_recursive(
        &self,
        dir: &Path,
        rel_prefix: &str,
        out: &mut Vec<StoredFileEntry>,
    ) -> Result<(), StorageError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(StorageError::Io(err.to_string())),
        };

        for entry_res in entries {
            let entry = entry_res.map_err(|err| StorageError::Io(err.to_string()))?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(StorageError::Io(err.to_string())),
            };
            if rudis_platform::metadata_is_link(&meta) {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str == ".parts" {
                continue;
            }
            let rel_path = if rel_prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{rel_prefix}/{name_str}")
            };

            if meta.is_dir() {
                self.collect_files_recursive(&path, &rel_path, out)?;
            } else if meta.is_file() {
                let modified_unix_ms = meta
                    .modified()
                    .ok()
                    .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
                    .map(|dur| dur.as_millis().min(u64::MAX as u128) as u64)
                    .unwrap_or(0);
                out.push(StoredFileEntry {
                    rel_path,
                    size_bytes: meta.len(),
                    modified_unix_ms,
                });
            }
        }
        Ok(())
    }
}

impl StateStorage for PlatformStateStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let (_, path) = self.resolve_rel(rel_path, false)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let (_, path) = self.resolve_rel(rel_path, false)?;
        rudis_platform::atomic_write(&path, bytes).map_err(|err| StorageError::Io(err.to_string()))
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let (_, path) = self.resolve_rel(rel_path, false)?;
        match rudis_platform::remove_path_entry(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let (rel_prefix, dir) = self.resolve_rel(rel_dir, true)?;
        let mut out = Vec::new();
        self.collect_files_recursive(&dir, &rel_prefix, &mut out)?;
        out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let (_, dir) = self.resolve_rel(rel_dir, false)?;
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }
}

impl PlatformStateStorage {
    fn resolve_part_paths(&self, key: &str) -> Result<(PathBuf, PathBuf), StorageError> {
        if key.is_empty()
            || key == "."
            || key == ".."
            || key.contains('/')
            || key.contains('\\')
            || key.contains('\0')
            || key.contains(':')
            || rudis_platform::validate_child_name(key).is_err()
        {
            return Err(StorageError::InvalidPath(key.to_string()));
        }
        Self::ensure_no_symlink_at(&self.root, ".parts")?;
        let parts_dir = self.root.join(".parts");
        Self::ensure_no_symlink_at(&parts_dir, ".parts")?;
        let part_path = parts_dir.join(format!("{key}.part"));
        let meta_path = parts_dir.join(format!("{key}.meta"));
        Self::ensure_no_symlink_at(&part_path, key)?;
        Self::ensure_no_symlink_at(&meta_path, key)?;
        Ok((part_path, meta_path))
    }
}

impl PartFileStorage for PlatformStateStorage {
    fn file_len(&self, key: &str) -> Result<u64, StorageError> {
        let (part_path, _) = self.resolve_part_paths(key)?;
        match fs::metadata(&part_path) {
            Ok(meta) => Ok(meta.len()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn append_chunk(&self, key: &str, chunk: &[u8]) -> Result<u64, StorageError> {
        let (part_path, _) = self.resolve_part_paths(key)?;
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_path)
            .map_err(|err| StorageError::Io(err.to_string()))?;
        file.write_all(chunk)
            .map_err(|err| StorageError::Io(err.to_string()))?;
        file.flush()
            .map_err(|err| StorageError::Io(err.to_string()))?;
        let len = file
            .metadata()
            .map_err(|err| StorageError::Io(err.to_string()))?
            .len();
        Ok(len)
    }

    fn truncate(&self, key: &str, len: u64) -> Result<(), StorageError> {
        let (part_path, _) = self.resolve_part_paths(key)?;
        match OpenOptions::new().write(true).open(&part_path) {
            Ok(file) => file
                .set_len(len)
                .map_err(|err| StorageError::Io(err.to_string())),
            Err(err) if err.kind() == io::ErrorKind::NotFound && len == 0 => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn read_chunk(&self, key: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let (part_path, _) = self.resolve_part_paths(key)?;
        let mut file = match fs::File::open(&part_path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(StorageError::Io(err.to_string())),
        };
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| StorageError::Io(err.to_string()))?;
        file.read(buf)
            .map_err(|err| StorageError::Io(err.to_string()))
    }

    fn commit_atomic(&self, key: &str, dest_rel_path: &str) -> Result<(), StorageError> {
        let (part_path, meta_path) = self.resolve_part_paths(key)?;
        let (_, dest_path) = self.resolve_rel(dest_rel_path, false)?;
        {
            let file = OpenOptions::new()
                .write(true)
                .open(&part_path)
                .map_err(|err| StorageError::Io(err.to_string()))?;
            file.sync_all()
                .map_err(|err| StorageError::Io(err.to_string()))?;
        }
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        rudis_platform::replace_file_with_retry(&part_path, &dest_path)
            .map_err(|err| StorageError::Io(err.to_string()))?;
        let _ = rudis_platform::remove_path_entry(&meta_path);
        Ok(())
    }

    fn delete_part(&self, key: &str) -> Result<(), StorageError> {
        let (part_path, meta_path) = self.resolve_part_paths(key)?;
        for path in [part_path, meta_path] {
            match rudis_platform::remove_path_entry(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StorageError::Io(err.to_string())),
            }
        }
        Ok(())
    }

    fn read_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let (_, meta_path) = self.resolve_part_paths(key)?;
        match fs::read(&meta_path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn write_meta(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let (_, meta_path) = self.resolve_part_paths(key)?;
        rudis_platform::atomic_write(&meta_path, bytes)
            .map_err(|err| StorageError::Io(err.to_string()))
    }
}

/// Internal sealing backend so [`PlatformSecretStore`] can be verified in headless unit tests
/// without touching the host OS keyring.
trait SecretBackend: Send + Sync + 'static {
    fn seal(&self, bytes: &[u8], purpose: &str) -> io::Result<Vec<u8>>;
    fn open(&self, record: &[u8], purpose: &str) -> io::Result<Vec<u8>>;
    fn delete(&self, purpose: &str) -> io::Result<()>;
}

struct SystemSecretBackend;

impl SecretBackend for SystemSecretBackend {
    fn seal(&self, bytes: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
        rudis_platform::seal_user_secret(bytes, purpose)
    }

    fn open(&self, record: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
        rudis_platform::open_user_secret(record, purpose)
    }

    fn delete(&self, purpose: &str) -> io::Result<()> {
        rudis_platform::delete_system_user_secret(purpose)
    }
}

/// [`SecretStore`] backed by `rudis-platform`'s native secret sealing (`seal_user_secret` /
/// `open_user_secret` / `delete_system_user_secret`) and owner-only blob persistence via
/// `atomic_write_secret` under `app_paths().state`.
pub struct PlatformSecretStore {
    secrets_dir: PathBuf,
    backend: Arc<dyn SecretBackend>,
}

impl PlatformSecretStore {
    /// Creates a secret store storing sealed blobs in `app_paths().state/secrets`.
    pub fn from_app_paths() -> Self {
        Self::in_state_dir(rudis_platform::app_paths().state)
    }

    /// Creates a secret store storing sealed blobs under `<state_dir>/secrets`.
    pub fn in_state_dir(state_dir: PathBuf) -> Self {
        Self {
            secrets_dir: state_dir.join("secrets"),
            backend: Arc::new(SystemSecretBackend),
        }
    }

    #[cfg(test)]
    fn with_backend(state_dir: PathBuf, backend: Arc<dyn SecretBackend>) -> Self {
        Self {
            secrets_dir: state_dir.join("secrets"),
            backend,
        }
    }

    fn ensure_no_symlink_at(path: &Path, key: &str) -> Result<(), SecretStoreError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if rudis_platform::metadata_is_link(&meta) => {
                Err(SecretStoreError::Io(format!(
                    "refusing to access symlink for secret '{key}': {}",
                    path.display()
                )))
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SecretStoreError::Io(err.to_string())),
        }
    }

    fn key_purpose_and_path(&self, key: &str) -> Result<(String, PathBuf), SecretStoreError> {
        if key.is_empty()
            || key.len() > 128
            || key == "."
            || key == ".."
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(SecretStoreError::Io(format!("invalid secret key: '{key}'")));
        }
        let purpose = format!("{SECRET_PURPOSE_PREFIX}{key}");
        let path = self.secrets_dir.join(format!("{key}.sealed"));
        Self::ensure_no_symlink_at(&self.secrets_dir, key)?;
        Self::ensure_no_symlink_at(&path, key)?;
        Ok((purpose, path))
    }
}

fn is_recognized_sealed_blob(blob: &[u8]) -> bool {
    if blob == SECRET_SERVICE_RECORD_PREFIX || blob == KEYCHAIN_RECORD_PREFIX {
        return true;
    }
    if let Some(hex_body) = blob.strip_prefix(DPAPI_RECORD_PREFIX) {
        return !hex_body.is_empty()
            && hex_body.len().is_multiple_of(2)
            && hex_body.iter().all(u8::is_ascii_hexdigit);
    }
    false
}

fn map_secret_io_error(err: io::Error) -> SecretStoreError {
    if err.kind() == io::ErrorKind::Unsupported {
        SecretStoreError::Unavailable(err.to_string())
    } else {
        SecretStoreError::Io(err.to_string())
    }
}

impl SecretStore for PlatformSecretStore {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError> {
        let (purpose, path) = self.key_purpose_and_path(key)?;
        let sealed = self
            .backend
            .seal(bytes, &purpose)
            .map_err(map_secret_io_error)?;
        if !is_recognized_sealed_blob(&sealed) {
            return Err(SecretStoreError::Io(
                "secret backend produced unrecognized sealed record".to_string(),
            ));
        }
        rudis_platform::atomic_write_secret(&path, &sealed).map_err(map_secret_io_error)
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        let (purpose, path) = self.key_purpose_and_path(key)?;
        let blob = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(map_secret_io_error(err)),
        };
        if !is_recognized_sealed_blob(&blob) {
            return Err(SecretStoreError::Io(format!(
                "corrupted sealed secret blob for key '{key}'"
            )));
        }
        self.backend
            .open(&blob, &purpose)
            .map(Some)
            .map_err(map_secret_io_error)
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
        let (purpose, path) = self.key_purpose_and_path(key)?;
        let file_res = match rudis_platform::remove_path_entry(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
        let sys_res = self.backend.delete(&purpose);

        file_res.map_err(map_secret_io_error)?;
        sys_res.map_err(map_secret_io_error)?;
        Ok(())
    }
}

/// [`NotificationSink`] bridged to [`DesktopNotifier`], [`SoundPlayer`], and optional UI badge
/// updates via [`EventLoopProxy`].
pub struct PlatformNotificationSink {
    notifier: DesktopNotifier,
    sound: SoundPlayer,
    badge_proxy: Option<EventLoopProxy<DesktopUserEvent>>,
    last_unread_badge: AtomicU32,
}

impl PlatformNotificationSink {
    /// Creates a live desktop notification sink forwarding unread badge counts to `proxy`.
    pub fn new(proxy: EventLoopProxy<DesktopUserEvent>) -> Self {
        Self {
            notifier: DesktopNotifier::new("Rudis"),
            sound: SoundPlayer::new(),
            badge_proxy: Some(proxy),
            last_unread_badge: AtomicU32::new(0),
        }
    }

    /// Creates a headless notification sink that captures notifications in memory and opens no
    /// OS audio device.
    #[cfg(test)]
    pub fn headless() -> Self {
        Self {
            notifier: DesktopNotifier::headless("Rudis"),
            sound: SoundPlayer::headless(),
            badge_proxy: None,
            last_unread_badge: AtomicU32::new(0),
        }
    }

    #[cfg(test)]
    pub fn notifier(&self) -> &DesktopNotifier {
        &self.notifier
    }

    #[cfg(test)]
    pub fn sound(&self) -> &SoundPlayer {
        &self.sound
    }

    #[cfg(test)]
    pub fn last_unread_badge(&self) -> u32 {
        self.last_unread_badge.load(Ordering::SeqCst)
    }
}

impl NotificationSink for PlatformNotificationSink {
    fn notify_message(&self, _chat_id: Uuid, title: &str, body: &str) {
        let _ = self.notifier.notify(title, body);
    }

    fn start_ringtone(&self, _call_id: Uuid, caller_name: &str) {
        let _ = self.sound.start_ringtone();
        let body = if caller_name.trim().is_empty() {
            "Входящий звонок".to_string()
        } else {
            format!("Звонит {caller_name}")
        };
        let _ = self.notifier.notify("Входящий звонок", &body);
    }

    fn stop_ringtone(&self) {
        self.sound.stop_ringtone();
    }

    fn play_message_sound(&self) {
        self.sound.play_message_sound();
    }

    fn play_mute_sound(&self) {
        self.sound.play_mute_sound();
    }

    fn play_unmute_sound(&self) {
        self.sound.play_unmute_sound();
    }

    fn play_deafen_sound(&self) {
        self.sound.play_deafen_sound();
    }

    fn play_undeafen_sound(&self) {
        self.sound.play_undeafen_sound();
    }

    fn play_call_join_sound(&self) {
        self.sound.play_call_join_sound();
    }

    fn play_call_leave_sound(&self) {
        self.sound.play_call_leave_sound();
    }

    fn set_unread_badge(&self, count: u32) {
        self.last_unread_badge.store(count, Ordering::SeqCst);
        if let Some(proxy) = &self.badge_proxy {
            let _ = proxy.send_event(DesktopUserEvent::UnreadBadge(count));
        }
    }
}

/// [`UiWaker`] implementation waking the `winit` event loop via [`EventLoopProxy`].
pub struct EventLoopUiWaker {
    proxy: EventLoopProxy<DesktopUserEvent>,
}

impl EventLoopUiWaker {
    pub fn new(proxy: EventLoopProxy<DesktopUserEvent>) -> Self {
        Self { proxy }
    }
}

impl UiWaker for EventLoopUiWaker {
    fn wake(&self) {
        let _ = self.proxy.send_event(DesktopUserEvent::CoreWake);
    }
}

/// Constructs the dormant [`MediaEngine`] for the desktop host.
///
/// With the `rtc` feature enabled (default), returns [`rudis_rtc::LiveKitMediaEngine`] which
/// stays completely dormant until `join_room` spawns `rudis-media-worker` (Fallback O2).
/// Without `rtc` (`--no-default-features`), returns [`rudis_core::MockMediaEngine`].
#[cfg(feature = "rtc")]
pub fn create_media_engine() -> Arc<dyn MediaEngine> {
    Arc::new(rudis_rtc::LiveKitMediaEngine::new())
}

/// Constructs the mock [`MediaEngine`] when built with `--no-default-features`.
#[cfg(not(feature = "rtc"))]
pub fn create_media_engine() -> Arc<dyn MediaEngine> {
    Arc::new(rudis_core::MockMediaEngine::new())
}

/// Polls pending video frames into `sink` and returns the start [`Instant`]
/// when at least one frame was delivered on this tick.
pub(crate) fn poll_video_frames_timed(
    core: &CoreRuntime,
    sink: &mut dyn FrameSink,
) -> Option<Instant> {
    struct CountingSink<'a> {
        inner: &'a mut dyn FrameSink,
        count: usize,
    }
    impl FrameSink for CountingSink<'_> {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.count = self.count.saturating_add(1);
            self.inner.on_frame(frame);
        }
    }

    let started_at = Instant::now();
    let mut counting = CountingSink {
        inner: sink,
        count: 0,
    };
    core.poll_video_frames(&mut counting);
    (counting.count > 0).then_some(started_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rudis-desktop-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[derive(Default)]
    struct FakeSecretBackend {
        entries: Mutex<HashMap<String, Vec<u8>>>,
        deleted_purposes: Mutex<Vec<String>>,
    }

    impl SecretBackend for FakeSecretBackend {
        fn seal(&self, bytes: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
            self.entries
                .lock()
                .unwrap()
                .insert(purpose.to_string(), bytes.to_vec());
            Ok(SECRET_SERVICE_RECORD_PREFIX.to_vec())
        }

        fn open(&self, record: &[u8], purpose: &str) -> io::Result<Vec<u8>> {
            if record != SECRET_SERVICE_RECORD_PREFIX {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected record marker",
                ));
            }
            self.entries
                .lock()
                .unwrap()
                .get(purpose)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing system secret"))
        }

        fn delete(&self, purpose: &str) -> io::Result<()> {
            self.entries.lock().unwrap().remove(purpose);
            self.deleted_purposes
                .lock()
                .unwrap()
                .push(purpose.to_string());
            Ok(())
        }
    }

    #[test]
    fn state_storage_crud_list_remove_and_rejects_traversal_or_missing() {
        let root = temp_test_dir("state-storage");
        let storage = PlatformStateStorage::new(root.clone());

        // Reading or removing nonexistent paths succeeds cleanly.
        assert_eq!(storage.read_file("missing.json").unwrap(), None);
        storage.delete_file("missing.json").unwrap();
        storage.remove_dir_all("cache/does-not-exist").unwrap();
        assert!(
            storage
                .list_files("cache/does-not-exist")
                .unwrap()
                .is_empty()
        );

        // Path traversal and absolute paths are rejected.
        for bad in [
            "",
            "../escape.txt",
            "cache/../../escape.txt",
            "/etc/passwd",
            "cache\\nested.bin",
            "cache/./file.bin",
            "C:/Windows/win.ini",
        ] {
            assert!(
                matches!(storage.read_file(bad), Err(StorageError::InvalidPath(_))),
                "read_file should reject {bad:?}"
            );
            assert!(
                matches!(
                    storage.write_file(bad, b"x"),
                    Err(StorageError::InvalidPath(_))
                ),
                "write_file should reject {bad:?}"
            );
            assert!(
                matches!(
                    storage.remove_dir_all(bad),
                    Err(StorageError::InvalidPath(_))
                ),
                "remove_dir_all should reject {bad:?}"
            );
        }

        // Write, read, list, delete, and remove_dir_all work as expected.
        storage
            .write_file("settings.json", br#"{"ok":true}"#)
            .unwrap();
        storage.write_file("cache/scope-a/a.bin", b"hello").unwrap();
        storage
            .write_file("cache/scope-a/sub/b.bin", b"world!")
            .unwrap();
        storage.write_file("cache/scope-b/c.bin", b"keep").unwrap();

        assert_eq!(
            storage.read_file("settings.json").unwrap(),
            Some(br#"{"ok":true}"#.to_vec())
        );

        let scope_a = storage.list_files("cache/scope-a").unwrap();
        assert_eq!(scope_a.len(), 2);
        assert_eq!(scope_a[0].rel_path, "cache/scope-a/a.bin");
        assert_eq!(scope_a[0].size_bytes, 5);
        assert_eq!(scope_a[1].rel_path, "cache/scope-a/sub/b.bin");
        assert_eq!(scope_a[1].size_bytes, 6);

        storage.remove_dir_all("cache/scope-a").unwrap();
        assert!(storage.list_files("cache/scope-a").unwrap().is_empty());
        assert_eq!(storage.list_files("cache/scope-b").unwrap().len(), 1);

        storage.delete_file("settings.json").unwrap();
        assert_eq!(storage.read_file("settings.json").unwrap(), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn part_file_storage_commit_atomic_overwrites_existing_and_preserves_on_missing_part() {
        let root = temp_test_dir("part-commit-atomic");
        let storage = PlatformStateStorage::new(root.clone());
        let dest_rel = "cache/attachments/sample.bin";

        // 1. Initial multi-chunk commit creates destination and cleans up part + meta files.
        assert_eq!(storage.append_chunk("dl-1", b"hello ").unwrap(), 6);
        assert_eq!(storage.append_chunk("dl-1", b"world").unwrap(), 11);
        storage.write_meta("dl-1", br#"{"etag":"v1"}"#).unwrap();
        storage.commit_atomic("dl-1", dest_rel).unwrap();

        assert_eq!(
            storage.read_file(dest_rel).unwrap(),
            Some(b"hello world".to_vec())
        );
        assert_eq!(storage.file_len("dl-1").unwrap(), 0);
        assert_eq!(storage.read_meta("dl-1").unwrap(), None);

        // 2. Committing a new part over an existing destination atomically replaces it.
        assert_eq!(storage.append_chunk("dl-2", b"replaced-v2").unwrap(), 11);
        storage.write_meta("dl-2", br#"{"etag":"v2"}"#).unwrap();
        storage.commit_atomic("dl-2", dest_rel).unwrap();

        assert_eq!(
            storage.read_file(dest_rel).unwrap(),
            Some(b"replaced-v2".to_vec())
        );
        assert_eq!(storage.file_len("dl-2").unwrap(), 0);
        assert_eq!(storage.read_meta("dl-2").unwrap(), None);

        // 3. Missing part file returns an I/O error without disturbing the existing destination.
        assert!(matches!(
            storage.commit_atomic("missing-part", dest_rel),
            Err(StorageError::Io(_))
        ));
        assert_eq!(
            storage.read_file(dest_rel).unwrap(),
            Some(b"replaced-v2".to_vec())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn secret_store_deletes_file_and_system_entry_and_rejects_corrupted_blob() {
        let state_dir = temp_test_dir("secret-store");
        let backend = Arc::new(FakeSecretBackend::default());
        let store = PlatformSecretStore::with_backend(state_dir.clone(), backend.clone());

        let key = "session_tokens";
        let expected_purpose = format!("{SECRET_PURPOSE_PREFIX}{key}");
        let blob_path = state_dir.join("secrets").join(format!("{key}.sealed"));

        // Save writes sealed blob to state/secrets and records entry in system backend.
        store.save_secret(key, b"refresh-token-value").unwrap();
        assert!(blob_path.is_file());
        assert_eq!(
            store.load_secret(key).unwrap(),
            Some(b"refresh-token-value".to_vec())
        );

        // Delete removes BOTH the blob file AND the system record via delete_system_user_secret.
        store.delete_secret(key).unwrap();
        assert!(!blob_path.exists());
        assert!(
            backend
                .deleted_purposes
                .lock()
                .unwrap()
                .contains(&expected_purpose)
        );
        assert!(
            !backend
                .entries
                .lock()
                .unwrap()
                .contains_key(&expected_purpose)
        );
        assert_eq!(store.load_secret(key).unwrap(), None);

        // Corrupted blob on disk returns an error and does not panic.
        rudis_platform::atomic_write_secret(&blob_path, b"corrupted-garbage-not-sealed").unwrap();
        assert!(matches!(
            store.load_secret(key),
            Err(SecretStoreError::Io(_))
        ));

        // Truncated DPAPI hex record also returns an error without panicking.
        rudis_platform::atomic_write_secret(&blob_path, b"rudis-dpapi-v1:zz").unwrap();
        assert!(matches!(
            store.load_secret(key),
            Err(SecretStoreError::Io(_))
        ));

        // Invalid keys are rejected cleanly.
        assert!(store.save_secret("../evil", b"x").is_err());
        assert!(store.load_secret("").is_err());

        let _ = fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn notification_sink_headless_captures_messages_ringtone_and_badge() {
        let sink = PlatformNotificationSink::headless();
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();

        sink.notify_message(chat_id, "Alice", "Привет!");
        sink.play_message_sound();
        sink.play_mute_sound();
        sink.play_unmute_sound();
        sink.play_deafen_sound();
        sink.play_undeafen_sound();
        sink.play_call_join_sound();
        sink.play_call_leave_sound();
        sink.start_ringtone(call_id, "Bob");
        assert!(sink.sound().is_ringtone_active());

        sink.stop_ringtone();
        assert!(!sink.sound().is_ringtone_active());

        sink.set_unread_badge(7);
        assert_eq!(sink.last_unread_badge(), 7);
        sink.set_unread_badge(0);
        assert_eq!(sink.last_unread_badge(), 0);

        let captured = sink.notifier().take_captured();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].title, "Alice");
        assert_eq!(captured[0].body, "Привет!");
        assert_eq!(captured[1].title, "Входящий звонок");
        assert_eq!(captured[1].body, "Звонит Bob");
    }

    #[test]
    fn media_engine_factory_constructs_dormant_engine() {
        struct CountingSink(usize);
        impl rudis_core::traits::FrameSink for CountingSink {
            fn on_frame(&mut self, _frame: &rudis_core::traits::UiVideoFrame) {
                self.0 += 1;
            }
        }

        let engine = create_media_engine();
        let _rx = engine.subscribe_events();
        let mut sink = CountingSink(0);
        engine.poll_video_frames(&mut sink);
        assert_eq!(sink.0, 0);
    }

    #[test]
    fn native_dialog_routing_respects_main_thread_policy() {
        use std::sync::mpsc;
        use std::time::Duration;

        let main_thread_id = thread::current().id();

        // Main-thread dialog policy (macOS): dialog runs on caller thread, follow-up on worker thread.
        let (tx_main, rx_main) = mpsc::channel();
        let (tx_bg, rx_bg) = mpsc::channel();
        dispatch_dialog_then_background(
            true,
            "test-dialog-main",
            move || {
                let _ = tx_main.send(thread::current().id());
                Some(PathBuf::from("/tmp/picked.png"))
            },
            move |path| {
                let _ = tx_bg.send((thread::current().id(), path));
            },
        );
        assert_eq!(
            rx_main.recv_timeout(Duration::from_secs(2)).unwrap(),
            main_thread_id
        );
        let (bg_tid, picked_path) = rx_bg.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(bg_tid, main_thread_id);
        assert_eq!(picked_path, PathBuf::from("/tmp/picked.png"));

        // Background dialog policy (Linux/Windows): both dialog and follow-up run off the main thread.
        let (tx_both, rx_both) = mpsc::channel();
        dispatch_dialog_then_background(
            false,
            "test-dialog-bg",
            move || Some(thread::current().id()),
            move |dialog_tid| {
                let _ = tx_both.send((dialog_tid, thread::current().id()));
            },
        );
        let (dialog_tid, work_tid) = rx_both.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(dialog_tid, main_thread_id);
        assert_ne!(work_tid, main_thread_id);
    }

    #[test]
    fn pending_save_survives_stale_failed_until_loading_and_handles_ready_immediately() {
        let mut pending = HashMap::new();
        let user_id = Some(Uuid::new_v4());
        let att_retry = Uuid::new_v4();
        let dest_retry = PathBuf::from("/tmp/retry.bin");

        // 1. Stale Failed -> SaveFileChosen -> intermediate stale Failed snapshot -> Loading -> Ready.
        let stale_failed = AttachmentLoadState::Failed("old network error".to_string());
        assert_eq!(
            register_pending_save(
                &mut pending,
                att_retry,
                user_id,
                dest_retry.clone(),
                Some(&stale_failed)
            ),
            SaveRegistrationOutcome::NeedDownload
        );
        assert_eq!(pending.get(&att_retry).map(|p| p.saw_loading), Some(false));

        let mut states = HashMap::new();
        states.insert(att_retry, stale_failed);
        assert!(collect_completed_attachment_saves(&mut pending, user_id, &states).is_empty());
        assert!(
            pending.contains_key(&att_retry),
            "stale Failed before Loading must not discard pending save"
        );

        states.insert(
            att_retry,
            AttachmentLoadState::Loading {
                progress_pct: Some(50),
            },
        );
        assert!(collect_completed_attachment_saves(&mut pending, user_id, &states).is_empty());
        assert_eq!(pending.get(&att_retry).map(|p| p.saw_loading), Some(true));

        states.insert(
            att_retry,
            AttachmentLoadState::Ready {
                local_path: Some("attachments/retry.bin".to_string()),
            },
        );
        let ready = collect_completed_attachment_saves(&mut pending, user_id, &states);
        assert_eq!(
            ready,
            vec![(att_retry, "attachments/retry.bin".to_string(), dest_retry)]
        );
        assert!(!pending.contains_key(&att_retry));

        // 2. Fresh Failed after Loading clears the pending save.
        let att_fail = Uuid::new_v4();
        assert_eq!(
            register_pending_save(
                &mut pending,
                att_fail,
                user_id,
                PathBuf::from("/tmp/fail.bin"),
                None
            ),
            SaveRegistrationOutcome::NeedDownload
        );
        states.insert(
            att_fail,
            AttachmentLoadState::Loading { progress_pct: None },
        );
        assert!(collect_completed_attachment_saves(&mut pending, user_id, &states).is_empty());
        states.insert(
            att_fail,
            AttachmentLoadState::Failed("fresh download error".to_string()),
        );
        assert!(collect_completed_attachment_saves(&mut pending, user_id, &states).is_empty());
        assert!(!pending.contains_key(&att_fail));

        // 3. Already Ready at SaveFileChosen copies immediately without queueing a download.
        let att_cached = Uuid::new_v4();
        let dest_cached = PathBuf::from("/tmp/cached.bin");
        let cached_state = AttachmentLoadState::Ready {
            local_path: Some("attachments/cached.bin".to_string()),
        };
        assert_eq!(
            register_pending_save(
                &mut pending,
                att_cached,
                user_id,
                dest_cached.clone(),
                Some(&cached_state)
            ),
            SaveRegistrationOutcome::CopyNow {
                rel_path: "attachments/cached.bin".to_string(),
                dest_path: dest_cached,
            }
        );
        assert!(!pending.contains_key(&att_cached));
    }
}

#[cfg(test)]
#[path = "platform_bridges_disk_tests.rs"]
mod disk_tests;
