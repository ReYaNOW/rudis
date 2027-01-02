use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rudis_core::traits::{
    CountingUiWaker, InMemorySecretStore, MediaEngine, MockMediaEngine, NoopNotificationSink,
    StateStorage, StorageError, VoiceMode,
};
use rudis_core::ui_contract::CoreCommand;
use rudis_core::{
    AttachmentCache, CoreRuntime, CoreRuntimeConfig, TelemetryCollector,
    telemetry_queue_storage_path,
};
use rudis_proto::TelemetryEventKind;
use uuid::Uuid;

use super::PlatformStateStorage;

/// Minimal valid 1x1 transparent GIF89a image (43 bytes).
const MINIMAL_GIF89A: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
];

/// RAII temporary directory guard that cleans up on drop even if a test panics.
struct TempDirGuard {
    base: PathBuf,
    root: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "rudis-desktop-disk-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&base).unwrap();
        Self {
            root: base.clone(),
            base,
        }
    }

    fn with_subdir(tag: &str, subdir: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "rudis-desktop-disk-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let root = base.join(subdir);
        fs::create_dir_all(&root).unwrap();
        Self { base, root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn spawn_test_runtime(storage: Arc<PlatformStateStorage>) -> (CoreRuntime, Arc<MockMediaEngine>) {
    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        storage as Arc<dyn StateStorage>,
        Arc::new(InMemorySecretStore::new()),
        Arc::clone(&media) as Arc<dyn MediaEngine>,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime on PlatformStateStorage");
    (runtime, media)
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn join_rel_path(root: &Path, rel_path: &str) -> PathBuf {
    let mut full = root.to_path_buf();
    for segment in rel_path.split('/') {
        full.push(segment);
    }
    full
}

#[test]
fn core_runtime_persists_and_restores_settings_on_real_disk_with_unicode_path() {
    let dir = TempDirGuard::with_subdir("unicode-rt", "Rudis Тест Пробелы 🚀");
    let root = dir.path().to_path_buf();
    let storage = Arc::new(PlatformStateStorage::new(root.clone()));

    let (runtime, _media) = spawn_test_runtime(Arc::clone(&storage));
    assert!(runtime.send_command(CoreCommand::SetMicGain(1.4)));
    assert!(runtime.send_command(CoreCommand::SetMasterOutputVolume(0.75)));
    assert!(
        runtime.send_command(CoreCommand::SetVoiceMode(VoiceMode::PushToTalk {
            active: false
        },))
    );

    let settings_file = root.join("settings.json");
    let persisted = wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        let snap_ready = (snap.settings.mic_gain - 1.4).abs() < 1e-5
            && (snap.settings.master_output_volume - 0.75).abs() < 1e-5
            && snap.settings.voice_mode == VoiceMode::PushToTalk { active: false };
        if !snap_ready || !settings_file.is_file() {
            return false;
        }
        storage
            .read_file("settings.json")
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .is_some_and(|text| text.contains("push_to_talk"))
    });
    assert!(
        persisted,
        "timed out waiting for settings.json persistence in unicode directory"
    );

    // Tear down first runtime and restart a fresh instance against the same directory.
    drop(runtime);

    let restarted_storage = Arc::new(PlatformStateStorage::new(root));
    let (restarted, restarted_media) = spawn_test_runtime(restarted_storage);
    let snap = restarted.snapshot();
    assert!((snap.settings.mic_gain - 1.4).abs() < 1e-5);
    assert!((snap.settings.master_output_volume - 0.75).abs() < 1e-5);
    assert_eq!(
        snap.settings.voice_mode,
        VoiceMode::PushToTalk { active: false }
    );

    let msnap = restarted_media.snapshot();
    assert!((msnap.input_gain - 1.4).abs() < 1e-5);
    assert!((msnap.master_output_volume - 0.75).abs() < 1e-5);
    assert_eq!(msnap.voice_mode, VoiceMode::PushToTalk { active: false });
}

#[test]
fn core_runtime_recovers_with_defaults_from_corrupted_settings_json() {
    let dir = TempDirGuard::new("corrupt-settings");
    let root = dir.path().to_path_buf();
    let storage = Arc::new(PlatformStateStorage::new(root.clone()));

    storage
        .write_file("settings.json", br#"{"theme":"#)
        .expect("write truncated settings.json");
    assert_eq!(
        storage.read_file("settings.json").unwrap().as_deref(),
        Some(br#"{"theme":"#.as_slice())
    );

    let clean_dir = TempDirGuard::new("clean-settings-baseline");
    let (clean_runtime, _clean_media) = spawn_test_runtime(Arc::new(PlatformStateStorage::new(
        clean_dir.path().to_path_buf(),
    )));
    let expected_defaults = clean_runtime.snapshot().settings.clone();
    drop(clean_runtime);

    let (runtime, _media) = spawn_test_runtime(Arc::clone(&storage));
    assert_eq!(runtime.snapshot().settings, expected_defaults);

    // Subsequent valid setting update overwrites the corrupted file and survives restart.
    assert!(runtime.send_command(CoreCommand::SetMicGain(1.25)));
    let recovered = wait_until(Duration::from_secs(5), || {
        (runtime.snapshot().settings.mic_gain - 1.25).abs() < 1e-5
            && storage
                .read_file("settings.json")
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .is_some_and(|text| text.contains("1.25"))
    });
    assert!(
        recovered,
        "timed out waiting for recovered settings.json write"
    );
    drop(runtime);

    let (restarted, _media) = spawn_test_runtime(Arc::new(PlatformStateStorage::new(root)));
    assert!((restarted.snapshot().settings.mic_gain - 1.25).abs() < 1e-5);
}

#[test]
fn attachment_cache_real_disk_restart_corrupted_empty_and_lru_eviction() {
    let dir = TempDirGuard::new("att-cache");
    let root = dir.path().to_path_buf();
    let storage = Arc::new(PlatformStateStorage::new(root.clone()));
    let server_url = "https://rudis.example.test";
    let user_id = Uuid::new_v4();
    let att_a = Uuid::new_v4();

    // 1. Write real GIF89a bytes and verify cache hit across a fresh AttachmentCache instance.
    let cache1 = AttachmentCache::new(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        server_url,
        user_id,
    );
    let rel_path = cache1.put(att_a, MINIMAL_GIF89A).expect("put gif");
    let disk_path = join_rel_path(&root, &rel_path);
    assert!(disk_path.is_file());

    let cache2 = AttachmentCache::new(
        Arc::new(PlatformStateStorage::new(root.clone())),
        server_url,
        user_id,
    );
    assert_eq!(
        cache2.get(att_a).expect("get after restart").as_deref(),
        Some(MINIMAL_GIF89A)
    );

    // 2. Externally deleted file returns Ok(None); externally truncated/0-byte file is treated
    // as corrupt, removed from disk, and reported as a cache miss (self-healing).
    fs::remove_file(&disk_path).expect("remove cached file externally");
    assert_eq!(cache2.get(att_a).expect("get deleted file"), None);

    storage
        .write_file(&rel_path, &[])
        .expect("write empty file to cache path");
    assert!(disk_path.is_file());
    assert_eq!(cache2.get(att_a).expect("get empty file"), None);
    assert!(
        !disk_path.exists(),
        "corrupt 0-byte cache file should be removed on get"
    );

    cache2.clear().expect("clear cache");
    assert_eq!(cache2.total_bytes().expect("total bytes after clear"), 0);

    // 3. Small budget triggers deterministic LRU eviction on real disk.
    let small_cache = AttachmentCache::with_budget_bytes(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        server_url,
        user_id,
        100,
    );
    let att_1 = Uuid::new_v4();
    let att_2 = Uuid::new_v4();
    let att_3 = Uuid::new_v4();
    let payload_1 = vec![0x11u8; 45];
    let payload_2 = vec![0x22u8; 45];
    let payload_3 = vec![0x33u8; 45];

    small_cache.put(att_1, &payload_1).expect("put att_1");
    small_cache.put(att_2, &payload_2).expect("put att_2");
    assert_eq!(small_cache.total_bytes().unwrap(), 90);

    // Touch att_1 so att_2 becomes the least-recently-used entry.
    assert_eq!(
        small_cache.get(att_1).unwrap().as_deref(),
        Some(payload_1.as_slice())
    );

    // Inserting att_3 pushes total to 135 > 100, evicting att_2 while keeping att_1 and att_3.
    small_cache.put(att_3, &payload_3).expect("put att_3");
    assert_eq!(small_cache.get(att_2).unwrap(), None);
    assert_eq!(
        small_cache.get(att_1).unwrap().as_deref(),
        Some(payload_1.as_slice())
    );
    assert_eq!(
        small_cache.get(att_3).unwrap().as_deref(),
        Some(payload_3.as_slice())
    );
    assert!(small_cache.total_bytes().unwrap() <= 100);
}

#[test]
fn telemetry_collector_real_disk_persistence_ttl_and_corrupted_json() {
    let dir = TempDirGuard::new("telemetry");
    let storage = PlatformStateStorage::new(dir.path().to_path_buf());
    let server_url = "https://rudis.example.test";
    let user_id = Uuid::new_v4();
    let queue_path = telemetry_queue_storage_path(server_url, user_id);

    // 1. Save fresh events to real disk and load them into a new collector instance.
    let mut collector1 = TelemetryCollector::new(true);
    collector1.record_message_e2e(42);
    collector1.record_error(TelemetryEventKind::WsError, "ws_timeout");
    collector1.save_persisted_for(&storage, server_url, user_id);

    let saved_raw = storage
        .read_file(&queue_path)
        .expect("read persisted telemetry")
        .expect("telemetry file must exist on disk");
    let saved_json = String::from_utf8(saved_raw).expect("valid utf-8 telemetry json");
    assert!(saved_json.starts_with('[') && saved_json.ends_with(']'));

    let mut collector2 = TelemetryCollector::new(true);
    collector2.load_persisted_for(&storage, server_url, user_id);
    assert_eq!(collector2.len(), 2);
    let (_, batch) = collector2.take_batch().expect("loaded batch");
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].kind, TelemetryEventKind::MessageE2e);
    assert_eq!(batch[0].message_e2e_ms, Some(42));
    assert_eq!(batch[1].kind, TelemetryEventKind::WsError);
    assert_eq!(batch[1].error_code.as_deref(), Some("ws_timeout"));

    // 2. Inject an expired event (beyond TELEMETRY_EVENT_TTL_DAYS) and verify TTL filtering.
    let expired_event =
        r#"{"kind":"message_e2e","occurred_at":"2020-01-01T00:00:00Z","message_e2e_ms":99}"#;
    let mixed_json = format!("[{expired_event},{}", &saved_json[1..]);
    storage
        .write_file(&queue_path, mixed_json.as_bytes())
        .expect("write mixed fresh + expired telemetry");

    let mut collector3 = TelemetryCollector::new(true);
    collector3.load_persisted_for(&storage, server_url, user_id);
    assert_eq!(collector3.len(), 2);
    let (_, filtered_batch) = collector3.take_batch().expect("filtered batch");
    assert!(
        filtered_batch
            .iter()
            .all(|ev| ev.message_e2e_ms != Some(99)),
        "expired telemetry event must be filtered out on load"
    );

    // File with only expired events loads 0 events and removes the stale file from disk.
    let only_expired = format!("[{expired_event}]");
    storage
        .write_file(&queue_path, only_expired.as_bytes())
        .expect("write only-expired telemetry");
    let mut collector_expired = TelemetryCollector::new(true);
    collector_expired.load_persisted_for(&storage, server_url, user_id);
    assert!(collector_expired.is_empty());
    assert_eq!(storage.read_file(&queue_path).unwrap(), None);

    // 3. Corrupted JSON on disk does not panic and deletes the broken queue file.
    storage
        .write_file(&queue_path, br#"[{"kind":"message_e2e""#)
        .expect("write corrupted telemetry json");
    let mut collector4 = TelemetryCollector::new(true);
    collector4.load_persisted_for(&storage, server_url, user_id);
    assert!(collector4.is_empty());
    assert_eq!(storage.read_file(&queue_path).unwrap(), None);
}

#[test]
fn platform_state_storage_concurrent_writes_from_two_instances() {
    const ITERS: usize = 16;

    let dir = TempDirGuard::new("concurrent");
    let root = dir.path().to_path_buf();
    let storage_a = PlatformStateStorage::new(root.clone());
    let storage_b = PlatformStateStorage::new(root);
    let barrier = Arc::new(Barrier::new(2));

    let b1 = Arc::clone(&barrier);
    let s_a = storage_a.clone();
    let t_a = thread::spawn(move || {
        b1.wait();
        for seq in 0..ITERS {
            let distinct = format!("worker-a/item-{seq:02}.json");
            let payload = format!(r#"{{"writer":"a","seq":{seq}}}"#);
            s_a.write_file(&distinct, payload.as_bytes())
                .expect("worker-a distinct write");
            s_a.write_file("settings.json", payload.as_bytes())
                .expect("worker-a shared settings write");
        }
    });

    let b2 = Arc::clone(&barrier);
    let s_b = storage_b.clone();
    let t_b = thread::spawn(move || {
        b2.wait();
        for seq in 0..ITERS {
            let distinct = format!("worker-b/item-{seq:02}.json");
            let payload = format!(r#"{{"writer":"b","seq":{seq}}}"#);
            s_b.write_file(&distinct, payload.as_bytes())
                .expect("worker-b distinct write");
            s_b.write_file("settings.json", payload.as_bytes())
                .expect("worker-b shared settings write");
        }
    });

    t_a.join().expect("worker-a thread");
    t_b.join().expect("worker-b thread");

    // Shared settings.json must be intact (one exact payload, no torn or interleaved bytes).
    let raw = storage_a
        .read_file("settings.json")
        .expect("read shared settings.json")
        .expect("settings.json must exist");
    let text = String::from_utf8(raw).expect("settings.json utf-8");
    let valid_payload = (0..ITERS).any(|seq| {
        text == format!(r#"{{"writer":"a","seq":{seq}}}"#)
            || text == format!(r#"{{"writer":"b","seq":{seq}}}"#)
    });
    assert!(
        valid_payload,
        "shared settings.json was corrupted under concurrent writes: {text:?}"
    );

    // Both distinct namespaces and root listing must be complete with no leftover temp files.
    let list_a = storage_a.list_files("worker-a").expect("list worker-a");
    let list_b = storage_b.list_files("worker-b").expect("list worker-b");
    assert_eq!(list_a.len(), ITERS);
    assert_eq!(list_b.len(), ITERS);
    for (seq, (entry_a, entry_b)) in list_a.iter().zip(list_b.iter()).enumerate() {
        assert_eq!(entry_a.rel_path, format!("worker-a/item-{seq:02}.json"));
        assert_eq!(entry_b.rel_path, format!("worker-b/item-{seq:02}.json"));
    }

    let all_files = storage_a.list_files("").expect("list root");
    assert_eq!(all_files.len(), ITERS * 2 + 1);
    assert!(all_files.iter().any(|e| e.rel_path == "settings.json"));
    assert!(
        all_files
            .iter()
            .all(|e| !e.rel_path.contains(".rudis-save-") && !e.rel_path.ends_with(".tmp")),
        "atomic_write must not leave temporary sibling files behind"
    );
}

fn try_symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("create file symlink");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                // Windows without Developer Mode / SeCreateSymbolicLinkPrivilege denies
                // symlink creation; skip only the symlink assertion in that environment.
                eprintln!("skipping file symlink assertion on Windows without privilege: {err}");
                false
            }
            Err(err) => panic!("create file symlink failed: {err}"),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("create directory symlink");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                // Windows without Developer Mode / SeCreateSymbolicLinkPrivilege denies
                // symlink creation; skip only the symlink assertion in that environment.
                eprintln!(
                    "skipping directory symlink assertion on Windows without privilege: {err}"
                );
                false
            }
            Err(err) => panic!("create directory symlink failed: {err}"),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

#[test]
fn platform_state_storage_rejects_symlink_file_and_dir_escape() {
    let dir = TempDirGuard::new("symlink-storage");
    let root = dir.path().join("storage");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).expect("create storage root");
    fs::create_dir_all(&outside).expect("create outside dir");

    let victim = outside.join("victim.txt");
    let original = b"outside-storage-secret";
    fs::write(&victim, original).expect("seed outside victim file");

    let storage = PlatformStateStorage::new(root.clone());

    // 1. Symlink file inside storage root pointing outside.
    let file_link = root.join("escape.txt");
    if try_symlink_file(&victim, &file_link) {
        assert!(matches!(
            storage.read_file("escape.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.write_file("escape.txt", b"overwritten"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.delete_file("escape.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.remove_dir_all("escape.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert_eq!(
            fs::read(&victim).expect("outside victim must remain intact"),
            original
        );
        assert!(
            fs::symlink_metadata(&file_link).is_ok(),
            "rejected symlink entry must not be deleted"
        );
    }

    // 2. Symlink directory inside storage root pointing outside.
    let dir_link = root.join("linked_dir");
    if try_symlink_dir(&outside, &dir_link) {
        assert!(matches!(
            storage.read_file("linked_dir/victim.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.write_file("linked_dir/victim.txt", b"pwned"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.write_file("linked_dir/new_file.txt", b"pwned"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.delete_file("linked_dir/victim.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.list_files("linked_dir"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.remove_dir_all("linked_dir"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.remove_dir_all("linked_dir/nested"),
            Err(StorageError::InvalidPath(_))
        ));
        assert_eq!(
            fs::read(&victim).expect("outside victim must remain intact after dir symlink"),
            original
        );
        assert!(
            !outside.join("new_file.txt").exists(),
            "file must not be created inside outside dir via symlink"
        );
    }

    // 3. Symlinked storage root directory itself.
    let root_link = dir.path().join("storage_link");
    if try_symlink_dir(&outside, &root_link) {
        let linked_storage = PlatformStateStorage::new(root_link);
        assert!(matches!(
            linked_storage.read_file("victim.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            linked_storage.write_file("victim.txt", b"pwned"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            linked_storage.list_files(""),
            Err(StorageError::InvalidPath(_))
        ));
        assert_eq!(
            fs::read(&victim).expect("outside victim must remain intact after root symlink"),
            original
        );
    }
}

#[test]
fn attachment_cache_rejects_symlink_file_and_dir_escape() {
    let dir = TempDirGuard::new("symlink-att-cache");
    let root = dir.path().join("storage");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).expect("create storage root");
    fs::create_dir_all(&outside).expect("create outside dir");

    let victim = outside.join("victim.gif");
    let original = b"outside-cache-victim";
    fs::write(&victim, original).expect("seed outside victim file");

    let storage = Arc::new(PlatformStateStorage::new(root.clone()));
    let cache = AttachmentCache::new(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        "https://rudis.example.test",
        Uuid::new_v4(),
    );

    // 1. Replace a cached attachment file with a symlink pointing outside.
    let att_file = Uuid::new_v4();
    let rel_path = cache.rel_path_for(att_file);
    let disk_path = join_rel_path(&root, &rel_path);
    if let Some(parent) = disk_path.parent() {
        fs::create_dir_all(parent).expect("create attachment cache parent dir");
    }
    if try_symlink_file(&victim, &disk_path) {
        assert!(matches!(
            cache.get(att_file),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            cache.put(att_file, MINIMAL_GIF89A),
            Err(StorageError::InvalidPath(_))
        ));
        assert_eq!(
            fs::read(&victim).expect("outside victim must remain intact after cache file symlink"),
            original
        );
    }

    // 2. Replace the entire cache scope directory with a symlink pointing outside.
    let scope_disk = join_rel_path(&root, cache.scope_dir());
    let _ = fs::remove_dir_all(&scope_disk);
    if let Some(parent) = scope_disk.parent() {
        fs::create_dir_all(parent).expect("create cache scope parent dir");
    }
    if try_symlink_dir(&outside, &scope_disk) {
        let att_dir = Uuid::new_v4();
        assert!(matches!(
            cache.get(att_dir),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(
            cache.put(att_dir, MINIMAL_GIF89A),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(matches!(cache.clear(), Err(StorageError::InvalidPath(_))));
        assert_eq!(
            fs::read(&victim).expect("outside victim must remain intact after cache dir symlink"),
            original
        );
    }
}
