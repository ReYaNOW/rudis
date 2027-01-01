use super::*;

#[test]
fn macos_private_aliases_share_path_identity() {
    for (private, visible) in [
        ("/private/var/folders/demo", "/var/folders/demo"),
        ("/private/tmp/demo", "/tmp/demo"),
        ("/private/etc/hosts", "/etc/hosts"),
    ] {
        assert_eq!(
            PathKey::for_platform(Path::new(private), PlatformKind::Macos),
            PathKey::for_platform(Path::new(visible), PlatformKind::Macos)
        );
    }
    assert!(path_is_within_for_platform(
        Path::new("/private/var/folders/demo/file.rs"),
        Path::new("/var/folders/demo"),
        PlatformKind::Macos,
    ));
}

#[test]
fn windows_path_keys_handle_drive_unc_case_and_extended_prefixes() {
    let key = |path: &str| PathKey::for_platform(Path::new(path), PlatformKind::Windows);
    assert_eq!(
        key(r"C:\Work\Rudis\src\main.rs"),
        key(r"c:/work/rudis/src/MAIN.rs")
    );
    assert_eq!(
        key(r"\\?\C:\Work\Rudis\src\.\main.rs"),
        key(r"c:\work\rudis\src\main.rs")
    );
    assert_eq!(
        key(r"\\?\UNC\Server\Share\Project\file.rs"),
        key(r"\\server\share\project\FILE.rs")
    );
    assert_ne!(key(r"C:\Work\one"), key(r"C:\Work\one-more"));
    assert_eq!(key(r"C:\ПРОЕКТ\ФАЙЛ.rs"), key(r"c:\проект\файл.RS"));
}

#[test]
fn containment_checks_component_boundaries_on_all_platforms() {
    assert!(path_is_within_for_platform(
        Path::new("/work/project/src/main.rs"),
        Path::new("/work/project"),
        PlatformKind::Linux,
    ));
    assert!(!path_is_within_for_platform(
        Path::new("/work/project-old/main.rs"),
        Path::new("/work/project"),
        PlatformKind::Linux,
    ));
    assert!(path_is_within_for_platform(
        Path::new(r"C:\WORK\Project\src\main.rs"),
        Path::new(r"c:\work\project"),
        PlatformKind::Windows,
    ));
    assert!(!path_is_within_for_platform(
        Path::new(r"C:\work\project-old\main.rs"),
        Path::new(r"C:\work\project"),
        PlatformKind::Windows,
    ));
}

#[test]
fn persisted_paths_roundtrip_and_legacy_lines_still_load() {
    let unix = PathBuf::from("/tmp/проект/file with spaces.txt");
    let encoded = encode_persisted_path_for_platform(&unix, PlatformKind::Linux);
    assert!(encoded.starts_with(PATH_RECORD_PREFIX));
    assert_eq!(decode_persisted_path(&encoded), Some(unix));

    let windows = PathBuf::from(r"C:\Users\Reyan\Проект\file with spaces.txt");
    let encoded = encode_persisted_path_for_platform(&windows, PlatformKind::Windows);
    assert_eq!(decode_persisted_path(&encoded), Some(windows));
    assert_eq!(
        decode_persisted_path("/legacy/path.rs"),
        Some(PathBuf::from("/legacy/path.rs"))
    );
    assert_eq!(decode_persisted_path("rudis-path-v1:u:xyz"), None);
}

#[cfg(unix)]
#[test]
fn unix_persisted_paths_and_relative_paths_preserve_non_utf8_bytes() {
    use std::os::unix::ffi::OsStringExt;

    let root = PathBuf::from(OsString::from_vec(b"/tmp/rudis-\xff".to_vec()));
    let path = root.join(OsString::from_vec(b"child\n\xfe.rs".to_vec()));
    let encoded = encode_persisted_path(&path);
    assert_eq!(decode_persisted_path(&encoded), Some(path.clone()));
    assert_eq!(
        relative_to(&path, &root),
        Some(PathBuf::from(OsString::from_vec(
            b"child\n\xfe.rs".to_vec()
        )))
    );
}

#[test]
fn atomic_write_replaces_content_and_leaves_no_temp_file() {
    let root = std::env::temp_dir().join(format!("rudis-platform-atomic-{}", next_operation_id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("document.txt");
    fs::write(&path, b"old").unwrap();
    atomic_write(&path, b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let nested = root.join("diagnostics/pending_crash_test.json");
    atomic_write_secret(&nested, b"{}").unwrap();
    assert_eq!(fs::read(&nested).unwrap(), b"{}");

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn atomic_secret_write_uses_0600_inside_0700_dir() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("rudis-platform-secret-{}", next_operation_id()));
    let secret_dir = root.join("secrets");
    let path = secret_dir.join("auth.bin");
    atomic_write_secret(&path, b"secret").unwrap();
    assert_eq!(
        fs::metadata(&secret_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&path).unwrap(), b"secret");
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_existing_permissions_and_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "rudis-platform-atomic-mode-{}",
        next_operation_id()
    ));
    fs::create_dir_all(&root).unwrap();
    let target = root.join("state.txt");
    let link = root.join("state.link");
    fs::write(&target, b"old").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    atomic_write(&link, b"new").unwrap();

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn secret_sealing_handles_migration_headless_and_cross_platform_markers() {
    let payload = br#"{"token":"secret"}"#;
    assert_eq!(open_user_secret(payload, "rudis:auth").unwrap(), payload);

    let headless = Some(HeadlessPolicy { allow_writes: true });
    assert_eq!(
        seal_user_secret_for(headless, payload, "rudis:auth")
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        seal_user_secret_for(None, payload, "").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    #[cfg(not(windows))]
    assert_eq!(
        open_user_secret(b"rudis-dpapi-v1:aabb", "rudis:auth")
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        open_user_secret(KEYCHAIN_RECORD_PREFIX, "rudis:auth")
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        open_user_secret(SECRET_SERVICE_RECORD_PREFIX, "rudis:auth")
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn shortcut_modifiers_and_altgr_follow_platform_conventions() {
    assert!(primary_shortcut_for_platform(
        PlatformKind::Windows,
        true,
        false,
        false
    ));
    assert!(!primary_shortcut_for_platform(
        PlatformKind::Windows,
        true,
        true,
        false
    ));
    assert!(primary_shortcut_for_platform(
        PlatformKind::Macos,
        false,
        false,
        true
    ));
    assert!(!primary_shortcut_for_platform(
        PlatformKind::Macos,
        true,
        false,
        false
    ));
    assert!(word_modifier_for_platform(
        PlatformKind::Windows,
        true,
        false
    ));
    assert!(!word_modifier_for_platform(
        PlatformKind::Windows,
        true,
        true
    ));
    assert!(word_modifier_for_platform(PlatformKind::Macos, false, true));

    assert_eq!(
        terminal_modifiers_for_platform(PlatformKind::Windows, true, true),
        (false, false)
    );
    assert_eq!(
        terminal_modifiers_for_platform(PlatformKind::Linux, true, true),
        (true, true)
    );
    assert!(text_input_modifiers_allowed_for_platform(
        PlatformKind::Windows,
        true,
        true,
        false
    ));
    assert!(!text_input_modifiers_allowed_for_platform(
        PlatformKind::Windows,
        true,
        false,
        false
    ));
    assert!(text_input_modifiers_allowed_for_platform(
        PlatformKind::Macos,
        false,
        true,
        false
    ));
}

#[test]
fn windows_name_validation_covers_reserved_and_trailing_names() {
    for invalid in [
        "CON",
        "con.txt",
        "AUX.log",
        "COM1",
        "LPT9.md",
        "trailing.",
        "trailing ",
        "bad:name",
        "bad?name",
    ] {
        assert!(validate_child_name_for_platform(invalid, PlatformKind::Windows).is_err());
    }
    for valid in ["console.txt", "COM10", "LPT0", "normal name.rs"] {
        assert!(validate_child_name_for_platform(valid, PlatformKind::Windows).is_ok());
    }
    assert!(validate_child_name_for_platform("bad:name", PlatformKind::Linux).is_ok());
}

#[test]
fn in_memory_clipboard_roundtrips_text() {
    let mut clipboard = Clipboard::in_memory();
    assert!(clipboard.is_in_memory());
    assert_eq!(
        clipboard.get_text().unwrap_err(),
        ClipboardError::ContentNotAvailable
    );
    clipboard.set_text("hello rudis".to_string()).unwrap();
    assert_eq!(clipboard.in_memory_text(), Some("hello rudis"));
    assert_eq!(clipboard.get_text().unwrap(), "hello rudis");
    assert!(clipboard.get_file_list().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_arboard_file_list_removes_only_trailing_uri_list_cr() {
    let mut paths = [
        PathBuf::from("/tmp/a.txt\r"),
        PathBuf::from("/tmp/foo\rbar"),
        PathBuf::from("/tmp/foo "),
    ];
    normalize_linux_arboard_file_list(&mut paths);
    assert_eq!(
        paths,
        [
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/foo\rbar"),
            PathBuf::from("/tmp/foo "),
        ]
    );
}

#[test]
fn reaper_joins_finished_worker_queued_after_a_hung_one() {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let hung = spawn_named("rudis-test-hung-worker", move || {
        let _ = release_rx.recv();
    })
    .unwrap();
    let finished = spawn_named("rudis-test-finished-worker", || {}).unwrap();
    while !finished.is_finished() {
        std::thread::yield_now();
    }

    let mut pending = vec![hung, finished];
    join_finished_workers(&mut pending);

    assert_eq!(pending.len(), 1);
    assert!(!pending[0].is_finished());
    release_tx.send(()).unwrap();
    pending.pop().unwrap().join().unwrap();
}
