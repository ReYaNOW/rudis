//! Android file storage (`StateStorage`) and Keystore-backed secret storage (`SecretStore`).

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use rudis_core::{
    PartFileStorage, SecretStore, SecretStoreError, StateStorage, StorageError, StoredFileEntry,
};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
const TEMP_FILE_PREFIX: &str = ".rudis-tmp.";

/// Platform bridge implemented in Kotlin (`KeystoreBridge.kt`) using Android Keystore AES-256-GCM.
pub trait KeystoreBridge: Send + Sync + 'static {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError>;
    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError>;
    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError>;
}

/// Classifies a Java/JNI Android Keystore error string into a [`SecretStoreError`].
#[must_use]
pub fn classify_keystore_exception(detail: String) -> SecretStoreError {
    if detail.contains("AEADBadTagException")
        || detail.contains("KeyPermanentlyInvalidatedException")
        || detail.contains("UnrecoverableKeyException")
        || detail.contains("UnrecoverableEntryException")
        || detail.contains("InvalidKeyException")
        || detail.contains("Corrupted")
    {
        SecretStoreError::Corrupted(detail)
    } else if detail.contains("KeyStoreException") || detail.contains("Unavailable") {
        SecretStoreError::Unavailable(detail)
    } else {
        SecretStoreError::Io(detail)
    }
}

/// Atomic filesystem-backed [`StateStorage`] rooted in Android's private `filesDir`.
#[derive(Clone, Debug)]
pub struct AndroidStateStorage {
    root: PathBuf,
}

impl AndroidStateStorage {
    /// Creates a new storage rooted at `root`.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Returns the storage root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve_rel(&self, rel: &str, allow_empty: bool) -> Result<(String, PathBuf), StorageError> {
        if rel.contains('\0') || rel.contains('\\') || rel.starts_with('/') {
            return Err(StorageError::InvalidPath(rel.to_string()));
        }

        let trimmed = rel.trim_end_matches('/');
        if trimmed.is_empty() {
            if allow_empty {
                return Ok((String::new(), self.root.clone()));
            }
            return Err(StorageError::InvalidPath("empty storage path".to_string()));
        }

        let mut normalized_parts = Vec::new();
        let mut full = self.root.clone();
        for segment in trimmed.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains(':')
                || segment.chars().any(char::is_control)
            {
                return Err(StorageError::InvalidPath(rel.to_string()));
            }
            normalized_parts.push(segment);
            full.push(segment);
        }

        if !full.starts_with(&self.root) {
            return Err(StorageError::InvalidPath(rel.to_string()));
        }

        Ok((normalized_parts.join("/"), full))
    }

    fn collect_files_recursive(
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
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with(TEMP_FILE_PREFIX) || name_str == ".parts" {
                continue;
            }
            let rel_path = if rel_prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{rel_prefix}/{name_str}")
            };

            if meta.is_dir() {
                Self::collect_files_recursive(&path, &rel_path, out)?;
            } else if meta.is_file() {
                let modified_unix_ms = meta
                    .modified()
                    .ok()
                    .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
                    .map(|dur| dur.as_millis().min(u128::from(u64::MAX)) as u64)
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

fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let parent = dest
        .parent()
        .ok_or_else(|| StorageError::InvalidPath(dest.display().to_string()))?;
    fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{TEMP_FILE_PREFIX}{}.{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io(err.to_string()));
    }

    #[cfg(windows)]
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io(err.to_string()));
    }

    Ok(())
}

impl StateStorage for AndroidStateStorage {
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
        atomic_write_file(&path, bytes)
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let (_, path) = self.resolve_rel(rel_path, false)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let (rel_prefix, dir) = self.resolve_rel(rel_dir, true)?;
        let mut out = Vec::new();
        Self::collect_files_recursive(&dir, &rel_prefix, &mut out)?;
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

    fn resolve_path(&self, rel_path: &str) -> Option<PathBuf> {
        self.resolve_rel(rel_path, false).ok().map(|(_, path)| path)
    }

    fn exists_file(&self, rel_path: &str) -> bool {
        self.resolve_rel(rel_path, false)
            .ok()
            .is_some_and(|(_, path)| path.is_file())
    }
}

impl AndroidStateStorage {
    fn resolve_part_paths(&self, key: &str) -> Result<(PathBuf, PathBuf), StorageError> {
        if key.is_empty()
            || key == "."
            || key == ".."
            || key.contains('/')
            || key.contains('\\')
            || key.contains('\0')
            || key.contains(':')
            || key.chars().any(char::is_control)
        {
            return Err(StorageError::InvalidPath(key.to_string()));
        }
        let parts_dir = self.root.join(".parts");
        let part_path = parts_dir.join(format!("{key}.part"));
        let meta_path = parts_dir.join(format!("{key}.meta"));
        if !part_path.starts_with(&parts_dir) || !meta_path.starts_with(&parts_dir) {
            return Err(StorageError::InvalidPath(key.to_string()));
        }
        Ok((part_path, meta_path))
    }
}

impl PartFileStorage for AndroidStateStorage {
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
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        {
            let file =
                fs::File::open(&part_path).map_err(|err| StorageError::Io(err.to_string()))?;
            file.sync_all()
                .map_err(|err| StorageError::Io(err.to_string()))?;
        }
        #[cfg(windows)]
        if dest_path.exists() {
            let _ = fs::remove_file(&dest_path);
        }
        fs::rename(&part_path, &dest_path).map_err(|err| StorageError::Io(err.to_string()))?;
        let _ = fs::remove_file(&meta_path);
        Ok(())
    }

    fn delete_part(&self, key: &str) -> Result<(), StorageError> {
        let (part_path, meta_path) = self.resolve_part_paths(key)?;
        for path in [part_path, meta_path] {
            match fs::remove_file(&path) {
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
        atomic_write_file(&meta_path, bytes)
    }
}

/// [`SecretStore`] delegating encrypted secret storage to [`KeystoreBridge`].
pub struct AndroidSecretStore {
    bridge: Arc<dyn KeystoreBridge>,
}

impl AndroidSecretStore {
    #[must_use]
    pub fn new(bridge: Arc<dyn KeystoreBridge>) -> Self {
        Self { bridge }
    }
}

impl SecretStore for AndroidSecretStore {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError> {
        if key.trim().is_empty() {
            return Err(SecretStoreError::Io("empty secret key".to_string()));
        }
        self.bridge.save_secret(key, bytes)
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        if key.trim().is_empty() {
            return Err(SecretStoreError::Io("empty secret key".to_string()));
        }
        match self.bridge.load_secret(key) {
            Ok(val) => Ok(val),
            Err(SecretStoreError::Corrupted(reason)) => {
                let _ = self.bridge.delete_secret(key);
                Err(SecretStoreError::Corrupted(reason))
            }
            Err(err) => Err(err),
        }
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
        if key.trim().is_empty() {
            return Err(SecretStoreError::Io("empty secret key".to_string()));
        }
        self.bridge.delete_secret(key)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use uuid::Uuid;

    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("rudis-android-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MockKeystore {
        corrupted: bool,
        deleted_keys: Mutex<Vec<String>>,
    }

    impl KeystoreBridge for MockKeystore {
        fn save_secret(&self, _key: &str, _bytes: &[u8]) -> Result<(), SecretStoreError> {
            Ok(())
        }

        fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
            if self.corrupted {
                Err(SecretStoreError::Corrupted(
                    "AEADBadTagException".to_string(),
                ))
            } else {
                Ok(Some(b"secret-payload".to_vec()))
            }
        }

        fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
            self.deleted_keys
                .lock()
                .expect("lock")
                .push(key.to_string());
            Ok(())
        }
    }

    #[test]
    fn test_android_state_storage_atomic_write_and_resolve_path() {
        let dir = TempDirGuard::new("storage");
        let storage = AndroidStateStorage::new(dir.0.clone());

        // Missing file returns Ok(None) and exists_file == false.
        assert_eq!(
            storage.read_file("missing.json").expect("read missing"),
            None
        );
        assert!(!storage.exists_file("missing.json"));

        // Atomic write + read + resolve_path + exists_file.
        storage
            .write_file("attachments/cache/item.bin", b"hello-v1")
            .expect("write v1");
        assert!(storage.exists_file("attachments/cache/item.bin"));
        assert_eq!(
            storage
                .read_file("attachments/cache/item.bin")
                .expect("read v1"),
            Some(b"hello-v1".to_vec())
        );
        let resolved = storage
            .resolve_path("attachments/cache/item.bin")
            .expect("resolve path");
        assert_eq!(
            resolved,
            dir.0.join("attachments").join("cache").join("item.bin")
        );

        // Overwrite atomically leaves no stray temp files.
        storage
            .write_file("attachments/cache/item.bin", b"hello-v2-longer")
            .expect("write v2");
        assert_eq!(
            storage
                .read_file("attachments/cache/item.bin")
                .expect("read v2"),
            Some(b"hello-v2-longer".to_vec())
        );
        let listed = storage.list_files("attachments").expect("list files");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].rel_path, "attachments/cache/item.bin");
        assert_eq!(listed[0].size_bytes, b"hello-v2-longer".len() as u64);

        // Path traversal rejected.
        assert!(matches!(
            storage.write_file("../escape.txt", b"bad"),
            Err(StorageError::InvalidPath(_))
        ));
        assert_eq!(storage.resolve_path("../escape.txt"), None);
        assert_eq!(storage.resolve_path("/abs/path"), None);

        // Reading a directory returns Io error (corrupted/unreadable target).
        assert!(matches!(
            storage.read_file("attachments/cache"),
            Err(StorageError::Io(_))
        ));

        // Corrupted JSON file bytes are still returned raw to caller; delete + remove_dir_all clean up.
        storage
            .write_file("settings.json", b"{corrupted-json")
            .expect("write corrupted json");
        let raw = storage
            .read_file("settings.json")
            .expect("read corrupted")
            .expect("some");
        assert!(serde_json::from_slice::<serde_json::Value>(&raw).is_err());

        storage.delete_file("settings.json").expect("delete");
        assert_eq!(
            storage.read_file("settings.json").expect("read deleted"),
            None
        );
        storage
            .remove_dir_all("attachments")
            .expect("remove dir all");
        assert!(
            storage
                .list_files("attachments")
                .expect("list empty")
                .is_empty()
        );

        // AndroidSecretStore propagates Corrupted and cleans up the key.
        let mock_ks = Arc::new(MockKeystore {
            corrupted: true,
            deleted_keys: Mutex::new(Vec::new()),
        });
        let secret_store = AndroidSecretStore::new(mock_ks.clone());
        assert!(matches!(
            secret_store.load_secret("session"),
            Err(SecretStoreError::Corrupted(_))
        ));
        assert_eq!(
            mock_ks.deleted_keys.lock().expect("lock").as_slice(),
            &["session".to_string()]
        );
    }

    #[test]
    fn test_classify_keystore_exception_maps_corrupted_unavailable_and_io() {
        for detail in [
            "javax.crypto.AEADBadTagException: bad tag",
            "android.security.keystore.KeyPermanentlyInvalidatedException: key invalidated",
            "java.security.UnrecoverableKeyException: key unrecoverable",
            "java.security.UnrecoverableEntryException: entry unrecoverable",
            "java.security.InvalidKeyException: invalid key",
            "Corrupted ciphertext",
        ] {
            assert!(
                matches!(
                    classify_keystore_exception(detail.to_string()),
                    SecretStoreError::Corrupted(_)
                ),
                "expected Corrupted for: {detail}"
            );
        }

        for detail in [
            "java.security.KeyStoreException: keystore unavailable",
            "Unavailable",
        ] {
            assert!(
                matches!(
                    classify_keystore_exception(detail.to_string()),
                    SecretStoreError::Unavailable(_)
                ),
                "expected Unavailable for: {detail}"
            );
        }

        assert!(matches!(
            classify_keystore_exception("java.io.IOException: disk full".to_string()),
            SecretStoreError::Io(_)
        ));
    }
}
