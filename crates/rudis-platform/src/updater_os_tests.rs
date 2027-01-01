use super::{
    WIN32_ERROR_CANCELLED, WIN32_WAIT_OBJECT_0, WIN32_WAIT_TIMEOUT, WINDOWS_INSTALLER_TIMEOUT_MS,
    WindowsSwapPaths, build_windows_installer_params, classify_windows_installer_shell_error,
    classify_windows_installer_wait_and_exit, prepare_windows_update_in, stage_windows_installer,
    swap_macos_bundle_dirs, swap_windows_staged_files, validate_apply_installer_paths,
    validate_apply_update_paths,
};
use crate::updater::{
    PE_MACHINE_AMD64, PE_MACHINE_I386, PreparedUpdatePayload, StagedArtifactKind, TargetPlatformOs,
    UpdateError,
};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rudis-win-swap-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_swap_dir(with_old_worker: bool) -> (TempDir, PathBuf) {
    let dir = TempDir::new();
    let root = dir.path().to_path_buf();
    fs::write(root.join("rudis-desktop.exe"), b"old-main").expect("write old main");
    if with_old_worker {
        fs::write(root.join("rudis-media-worker.exe"), b"old-worker").expect("write old worker");
    }
    fs::write(root.join("rudis-desktop.exe.new"), b"new-main").expect("write new main");
    fs::write(root.join("rudis-media-worker.exe.new"), b"new-worker").expect("write new worker");
    (dir, root)
}

#[test]
fn windows_swap_retry_with_absent_worker_keeps_new_worker_in_place() {
    let (_dir, root) = setup_swap_dir(false);
    let dst_main = root.join("rudis-desktop.exe");
    let dst_worker = root.join("rudis-media-worker.exe");
    let new_main = root.join("rudis-desktop.exe.new");
    let new_worker = root.join("rudis-media-worker.exe.new");
    let bak_main = root.join("rudis-desktop.exe.bak");
    let bak_worker = root.join("rudis-media-worker.exe.bak");

    let paths = WindowsSwapPaths {
        dst_main: &dst_main,
        dst_worker: &dst_worker,
        new_main: &new_main,
        new_worker: &new_worker,
        bak_main: &bak_main,
        bak_worker: &bak_worker,
    };

    let mut fail_main_once = true;
    let result = swap_windows_staged_files(
        &paths,
        Duration::from_millis(200),
        Duration::from_millis(1),
        |from: &Path, to: &Path| {
            if from == new_main && to == dst_main && fail_main_once {
                fail_main_once = false;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated transient lock",
                ));
            }
            fs::rename(from, to)
        },
    );

    assert!(result.is_ok(), "swap should succeed on retry: {result:?}");
    assert_eq!(
        fs::read(&dst_main).expect("read new main"),
        b"new-main",
        "new main executable must be in place"
    );
    assert_eq!(
        fs::read(&dst_worker).expect("read new worker"),
        b"new-worker",
        "new worker executable must remain in place after retry"
    );
    assert!(
        !bak_worker.exists(),
        "absent old worker must not produce a backup file"
    );
    assert_eq!(
        fs::read(&bak_main).expect("read main backup"),
        b"old-main",
        "old main backup must exist"
    );
}

#[test]
fn windows_swap_rollback_with_absent_worker_removes_new_worker() {
    let (_dir, root) = setup_swap_dir(false);
    let dst_main = root.join("rudis-desktop.exe");
    let dst_worker = root.join("rudis-media-worker.exe");
    let new_main = root.join("rudis-desktop.exe.new");
    let new_worker = root.join("rudis-media-worker.exe.new");
    let bak_main = root.join("rudis-desktop.exe.bak");
    let bak_worker = root.join("rudis-media-worker.exe.bak");

    let paths = WindowsSwapPaths {
        dst_main: &dst_main,
        dst_worker: &dst_worker,
        new_main: &new_main,
        new_worker: &new_worker,
        bak_main: &bak_main,
        bak_worker: &bak_worker,
    };

    let result = swap_windows_staged_files(
        &paths,
        Duration::from_millis(5),
        Duration::from_millis(1),
        |from: &Path, to: &Path| {
            if from == new_main && to == dst_main {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated persistent lock",
                ));
            }
            fs::rename(from, to)
        },
    );

    assert!(result.is_err(), "swap should fail on persistent lock");
    assert_eq!(
        fs::read(&dst_main).expect("read restored main"),
        b"old-main",
        "old main executable must be restored"
    );
    assert!(
        !dst_worker.exists(),
        "newly placed worker must be removed on rollback when old worker was absent"
    );
    assert!(!bak_main.exists(), "main backup must be restored");
    assert!(!bak_worker.exists(), "worker backup must not exist");
    assert!(!new_main.exists(), "staged new_main must be cleaned up");
    assert!(!new_worker.exists(), "staged new_worker must be cleaned up");
}

#[test]
fn windows_swap_rollback_with_existing_worker_restores_both() {
    let (_dir, root) = setup_swap_dir(true);
    let dst_main = root.join("rudis-desktop.exe");
    let dst_worker = root.join("rudis-media-worker.exe");
    let new_main = root.join("rudis-desktop.exe.new");
    let new_worker = root.join("rudis-media-worker.exe.new");
    let bak_main = root.join("rudis-desktop.exe.bak");
    let bak_worker = root.join("rudis-media-worker.exe.bak");

    let paths = WindowsSwapPaths {
        dst_main: &dst_main,
        dst_worker: &dst_worker,
        new_main: &new_main,
        new_worker: &new_worker,
        bak_main: &bak_main,
        bak_worker: &bak_worker,
    };

    let result = swap_windows_staged_files(
        &paths,
        Duration::from_millis(5),
        Duration::from_millis(1),
        |from: &Path, to: &Path| {
            if from == new_main && to == dst_main {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated persistent lock",
                ));
            }
            fs::rename(from, to)
        },
    );

    assert!(result.is_err(), "swap should fail on persistent lock");
    assert_eq!(
        fs::read(&dst_main).expect("read restored main"),
        b"old-main"
    );
    assert_eq!(
        fs::read(&dst_worker).expect("read restored worker"),
        b"old-worker"
    );
    assert!(!bak_main.exists());
    assert!(!bak_worker.exists());
    assert!(!new_main.exists());
    assert!(!new_worker.exists());
}

fn make_pe_with_tag(machine: u16, tag: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x90 + tag.len()];
    bytes[0..2].copy_from_slice(b"MZ");
    let pe_offset: u32 = 0x80;
    bytes[0x3C..0x40].copy_from_slice(&pe_offset.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    bytes[0x90..].copy_from_slice(tag);
    bytes
}

#[test]
fn windows_installer_named_rudis_desktop_exe_does_not_collide_with_helper() {
    for archive_name in ["rudis-desktop.exe", "RUDIS-DESKTOP.EXE"] {
        let dir = TempDir::new();
        let download_dir = dir.path().join("download");
        let stage_dir = dir.path().join("stage");
        let install_dir = dir.path().join("install");
        fs::create_dir_all(&download_dir).expect("create download dir");
        fs::create_dir_all(&install_dir).expect("create install dir");

        let installer_bytes = make_pe_with_tag(PE_MACHINE_I386, b"verified-installer");
        let helper_bytes = make_pe_with_tag(PE_MACHINE_AMD64, b"current-client");
        let staged_archive = download_dir.join(archive_name);
        let current_exe = install_dir.join("rudis-desktop.exe");
        fs::write(&staged_archive, &installer_bytes).expect("write installer");
        fs::write(&current_exe, &helper_bytes).expect("write current exe");

        let payload = stage_windows_installer(
            &staged_archive,
            &stage_dir,
            &current_exe,
            &install_dir,
            TargetPlatformOs::WindowsX86_64,
        )
        .expect("stage windows installer");

        let PreparedUpdatePayload::Windows {
            helper_exe,
            args,
            stage_dir: returned_stage,
            kind,
        } = payload
        else {
            panic!("expected Windows payload");
        };

        let expected_installer = stage_dir.join("rudis-setup.exe");
        assert_eq!(kind, StagedArtifactKind::WindowsInstaller);
        assert_eq!(returned_stage, stage_dir);
        assert_eq!(helper_exe, stage_dir.join("rudis-desktop.exe"));
        assert_ne!(helper_exe, expected_installer);
        assert_eq!(
            fs::read(&expected_installer).expect("read staged installer"),
            installer_bytes,
            "staged installer must not be overwritten by helper copy for {archive_name}"
        );
        assert_eq!(
            fs::read(&helper_exe).expect("read helper exe"),
            helper_bytes,
            "helper exe must contain current client bytes for {archive_name}"
        );
        let installer_arg = args
            .windows(2)
            .find(|pair| pair[0] == OsStr::new("--installer"))
            .map(|pair| &pair[1]);
        assert_eq!(
            installer_arg.map(|arg| arg.as_os_str()),
            Some(expected_installer.as_os_str()),
            "--installer arg must point to rudis-setup.exe for {archive_name}"
        );
    }
}

fn write_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).expect("create zip archive");
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default();
    for (name, data) in entries {
        if name.ends_with('/') {
            writer
                .add_directory(*name, options)
                .expect("add zip directory");
        } else {
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
    }
    writer.finish().expect("finish zip archive");
}

#[test]
fn windows_prepare_update_zip_and_installer() {
    let dir = TempDir::new();
    let cache_dir = dir.path().join("cache");
    let install_dir = dir.path().join("install");
    fs::create_dir_all(&install_dir).expect("create install dir");

    let current_exe_bytes = make_pe_with_tag(PE_MACHINE_AMD64, b"current-win-client");
    let current_exe = install_dir.join("rudis-desktop.exe");
    fs::write(&current_exe, &current_exe_bytes).expect("write current exe");

    // 1. Portable ZipArchive (with nested top-level directory and valid PE headers).
    let run_zip_dir = cache_dir.join("updates").join("run-zip-1");
    fs::create_dir_all(&run_zip_dir).expect("create run-zip dir");
    let zip_path = run_zip_dir.join("rudis-windows-x86_64.zip");
    let new_main_bytes = make_pe_with_tag(PE_MACHINE_AMD64, b"zip-new-main");
    let new_worker_bytes = make_pe_with_tag(PE_MACHINE_AMD64, b"zip-new-worker");
    write_test_zip(
        &zip_path,
        &[
            ("rudis-v1/", b""),
            ("rudis-v1/rudis-desktop.exe", &new_main_bytes),
            ("rudis-v1/rudis-media-worker.exe", &new_worker_bytes),
        ],
    );

    let prepared_zip = prepare_windows_update_in(
        &zip_path,
        StagedArtifactKind::ZipArchive,
        "1.2.3",
        TargetPlatformOs::WindowsX86_64,
        &current_exe,
        &cache_dir,
    )
    .expect("prepare Windows zip update");

    assert_eq!(prepared_zip.version, "1.2.3");
    assert!(
        !run_zip_dir.exists(),
        "consumed run-* archive directory must be removed"
    );
    let PreparedUpdatePayload::Windows {
        helper_exe,
        args,
        stage_dir,
        kind,
    } = prepared_zip.payload
    else {
        panic!("expected Windows payload for zip archive");
    };
    assert_eq!(kind, StagedArtifactKind::ZipArchive);
    assert_eq!(helper_exe, stage_dir.join("rudis-desktop.exe"));
    assert_eq!(
        fs::read(&helper_exe).expect("read staged zip main"),
        new_main_bytes
    );
    assert_eq!(
        fs::read(stage_dir.join("rudis-media-worker.exe")).expect("read staged zip worker"),
        new_worker_bytes
    );
    assert!(args.iter().any(|arg| arg == OsStr::new("--apply-update")));
    assert!(args.iter().any(|arg| arg == OsStr::new("--wait-stdin")));
    assert!(args.iter().any(|arg| arg == OsStr::new("--relaunch")));
    validate_apply_update_paths(
        TargetPlatformOs::WindowsX86_64,
        &helper_exe,
        &cache_dir,
        &stage_dir,
        &install_dir,
    )
    .expect("prepared zip stage must pass apply-update path validation");

    // 2. WindowsInstaller (valid 32-bit Inno Setup PE .exe).
    let run_inst_dir = cache_dir.join("updates").join("run-inst-1");
    fs::create_dir_all(&run_inst_dir).expect("create run-inst dir");
    let installer_path = run_inst_dir.join("Rudis-1.2.3-setup.exe");
    let installer_bytes = make_pe_with_tag(PE_MACHINE_I386, b"inno-setup-installer");
    fs::write(&installer_path, &installer_bytes).expect("write installer exe");

    let prepared_inst = prepare_windows_update_in(
        &installer_path,
        StagedArtifactKind::WindowsInstaller,
        "1.2.3",
        TargetPlatformOs::WindowsX86_64,
        &current_exe,
        &cache_dir,
    )
    .expect("prepare Windows installer update");

    assert_eq!(prepared_inst.version, "1.2.3");
    assert!(
        !run_inst_dir.exists(),
        "consumed installer run-* directory must be removed"
    );
    let PreparedUpdatePayload::Windows {
        helper_exe: inst_helper,
        args: inst_args,
        stage_dir: inst_stage,
        kind: inst_kind,
    } = prepared_inst.payload
    else {
        panic!("expected Windows payload for installer");
    };
    let staged_setup = inst_stage.join("rudis-setup.exe");
    assert_eq!(inst_kind, StagedArtifactKind::WindowsInstaller);
    assert_eq!(inst_helper, inst_stage.join("rudis-desktop.exe"));
    assert_eq!(
        fs::read(&inst_helper).expect("read installer helper"),
        current_exe_bytes
    );
    assert_eq!(
        fs::read(&staged_setup).expect("read staged setup exe"),
        installer_bytes
    );
    assert!(
        inst_args
            .iter()
            .any(|arg| arg == OsStr::new("--apply-installer"))
    );
    assert!(
        inst_args
            .iter()
            .any(|arg| arg == OsStr::new("--wait-stdin"))
    );
    assert!(inst_args.iter().any(|arg| arg == OsStr::new("--relaunch")));
    validate_apply_installer_paths(&inst_helper, &cache_dir, &staged_setup, &install_dir)
        .expect("prepared installer stage must pass apply-installer path validation");
}

#[cfg(target_os = "windows")]
#[test]
fn windows_apply_portable_update_replaces_in_use_exe_on_ntfs() {
    use super::apply_windows_portable_update_in;
    use crate::updater::take_last_update_error_in;
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

    let dir = TempDir::new();
    let target_dir = dir.path().join("target");
    let source_dir = dir.path().join("source");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&target_dir).expect("create target dir");
    fs::create_dir_all(&source_dir).expect("create source dir");
    fs::create_dir_all(&state_dir).expect("create state dir");

    let old_main = b"old-running-desktop-exe";
    let old_worker = b"old-media-worker-exe";
    let new_main = b"new-desktop-exe-v2";
    let new_worker = b"new-media-worker-exe-v2";

    fs::write(target_dir.join("rudis-desktop.exe"), old_main).expect("write old main");
    fs::write(target_dir.join("rudis-media-worker.exe"), old_worker).expect("write old worker");
    fs::write(source_dir.join("rudis-desktop.exe"), new_main).expect("write new main");
    fs::write(source_dir.join("rudis-media-worker.exe"), new_worker).expect("write new worker");

    // Hold an open handle with FILE_SHARE_READ | FILE_SHARE_DELETE to simulate a running .exe.
    let mut in_use_handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(target_dir.join("rudis-desktop.exe"))
        .expect("open in-use desktop exe handle");

    apply_windows_portable_update_in(&source_dir, &target_dir, &state_dir, false)
        .expect("portable update must replace in-use exe on NTFS");
    assert_eq!(take_last_update_error_in(&state_dir), None);

    assert_eq!(
        fs::read(target_dir.join("rudis-desktop.exe")).expect("read updated main"),
        new_main
    );
    assert_eq!(
        fs::read(target_dir.join("rudis-media-worker.exe")).expect("read updated worker"),
        new_worker
    );

    // The previously opened handle must still remain valid and read the original bytes.
    let mut old_bytes = Vec::new();
    in_use_handle
        .read_to_end(&mut old_bytes)
        .expect("read from open handle to old exe");
    assert_eq!(old_bytes, old_main);

    drop(in_use_handle);
}

#[cfg(target_os = "windows")]
#[test]
fn windows_apply_portable_update_rolls_back_when_file_exclusively_locked() {
    use super::apply_windows_portable_update_in;
    use crate::updater::{UpdateError, take_last_update_error_in};
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TempDir::new();
    let target_dir = dir.path().join("target");
    let source_dir = dir.path().join("source");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&target_dir).expect("create target dir");
    fs::create_dir_all(&source_dir).expect("create source dir");
    fs::create_dir_all(&state_dir).expect("create state dir");

    let old_main = b"old-main-before-rollback";
    let old_worker = b"old-worker-before-rollback";
    fs::write(target_dir.join("rudis-desktop.exe"), old_main).expect("write old main");
    fs::write(target_dir.join("rudis-media-worker.exe"), old_worker).expect("write old worker");
    fs::write(source_dir.join("rudis-desktop.exe"), b"new-main").expect("write new main");
    fs::write(source_dir.join("rudis-media-worker.exe"), b"new-worker").expect("write new worker");

    // Lock rudis-media-worker.exe exclusively (share_mode(0)) so rudis-desktop.exe moves to .bak
    // first and must be rolled back on NTFS when worker rename fails with sharing violation.
    let exclusive_lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(target_dir.join("rudis-media-worker.exe"))
        .expect("acquire exclusive lock on worker exe");

    let result = apply_windows_portable_update_in(&source_dir, &target_dir, &state_dir, false);
    assert!(
        matches!(result, Err(UpdateError::HelperFailed(_))),
        "exclusive NTFS lock must fail portable update, got {result:?}"
    );
    let recorded_error = take_last_update_error_in(&state_dir);
    assert!(
        recorded_error
            .as_deref()
            .is_some_and(|msg| msg.contains("failed to swap Windows executables")),
        "rollback must record update error in isolated state_dir, got {recorded_error:?}"
    );

    drop(exclusive_lock);

    assert_eq!(
        fs::read(target_dir.join("rudis-desktop.exe")).expect("read rolled-back main"),
        old_main
    );
    assert_eq!(
        fs::read(target_dir.join("rudis-media-worker.exe")).expect("read untouched worker"),
        old_worker
    );
    for entry in fs::read_dir(&target_dir).expect("read target dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains(".new.") && !name.contains(".bak."),
            "unexpected leftover swap artifact after NTFS rollback: {name}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_app_bundle_detection_rename_access_quarantine_and_swap() {
    use super::{
        apply_macos_bundle_update_in, check_macos_bundle_rename_access,
        clear_macos_quarantine_xattrs, detect_macos_app_bundle,
    };
    use crate::updater::{
        UpdateTargetAccess, check_install_target_for_dir, take_last_update_error_in,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = TempDir::new();
    let apps_dir = dir.path().join("Applications");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");
    let app_bundle = apps_dir.join("Rudis.app");
    let new_app = apps_dir.join(".Rudis.app.new.test");

    let populate_bundle = |bundle: &Path, main_bytes: &[u8], worker_bytes: &[u8]| {
        let contents = bundle.join("Contents");
        let macos = contents.join("MacOS");
        fs::create_dir_all(&macos).expect("create bundle MacOS dir");
        fs::write(contents.join("Info.plist"), b"<plist/>").expect("write Info.plist");
        fs::write(macos.join("Rudis"), main_bytes).expect("write Rudis");
        fs::write(macos.join("rudis-media-worker"), worker_bytes)
            .expect("write rudis-media-worker");
    };

    populate_bundle(&app_bundle, b"old-macos-main", b"old-macos-worker");
    populate_bundle(&new_app, b"new-macos-main", b"new-macos-worker");

    // 1. detect_macos_app_bundle: valid bundle, symlink Info.plist, and non-.app path.
    let valid_exe = app_bundle.join("Contents/MacOS/Rudis");
    assert_eq!(
        detect_macos_app_bundle(&valid_exe),
        Ok(Some(app_bundle.clone()))
    );

    let bare_exe = apps_dir.join("Rudis");
    fs::write(&bare_exe, b"bare").expect("write bare exe");
    assert_eq!(detect_macos_app_bundle(&bare_exe), Ok(None));

    let symlink_plist_app = apps_dir.join("SymlinkPlist.app");
    fs::create_dir_all(symlink_plist_app.join("Contents/MacOS")).expect("create symlink plist app");
    std::os::unix::fs::symlink(
        app_bundle.join("Contents/Info.plist"),
        symlink_plist_app.join("Contents/Info.plist"),
    )
    .expect("symlink Info.plist");
    fs::write(symlink_plist_app.join("Contents/MacOS/Rudis"), b"bin").expect("write exe");
    assert!(matches!(
        detect_macos_app_bundle(&symlink_plist_app.join("Contents/MacOS/Rudis")),
        Err(UpdateError::PermissionDenied(_))
    ));

    // 2. Rename & writability access checks: normal writable, sticky bit (owned), missing/read-only.
    assert_eq!(
        check_macos_bundle_rename_access(&app_bundle, &apps_dir),
        UpdateTargetAccess::Writable
    );

    let sticky_dir = dir.path().join("sticky-apps");
    let sticky_bundle = sticky_dir.join("Rudis.app");
    populate_bundle(&sticky_bundle, b"sticky-main", b"sticky-worker");
    fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o1777))
        .expect("set sticky bit on parent dir");
    assert_eq!(
        check_macos_bundle_rename_access(&sticky_bundle, &sticky_dir),
        UpdateTargetAccess::Writable
    );

    let missing_parent = dir.path().join("missing-parent");
    assert!(matches!(
        check_macos_bundle_rename_access(&app_bundle, &missing_parent),
        UpdateTargetAccess::ReadOnlyRequiresElevation { .. }
    ));

    if unsafe { libc::geteuid() } != 0 {
        let ro_dir = dir.path().join("ro-apps");
        fs::create_dir_all(&ro_dir).expect("create read-only dir");
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555))
            .expect("chmod 0555 read-only dir");
        let ro_access = check_install_target_for_dir(&ro_dir);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755))
            .expect("restore 0755 for cleanup");
        assert!(matches!(
            ro_access,
            UpdateTargetAccess::ReadOnlyRequiresElevation { .. }
        ));
    }

    // 3. Quarantine xattr set -> verify present -> clear_macos_quarantine_xattrs -> verify removed.
    let xattr_targets = [
        app_bundle.clone(),
        app_bundle.join("Contents/MacOS/Rudis"),
        app_bundle.join("Contents/MacOS/rudis-media-worker"),
    ];
    for target in &xattr_targets {
        let mut set_cmd = Command::new("/usr/bin/xattr");
        set_cmd
            .args(["-w", "com.apple.quarantine", "0081;00000000;Safari;"])
            .arg(target);
        let out = crate::run_command_output(&mut set_cmd, Duration::from_secs(5))
            .expect("set com.apple.quarantine xattr");
        assert!(
            out.status.success(),
            "xattr -w failed for {}: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr)
        );

        let mut check_cmd = Command::new("/usr/bin/xattr");
        check_cmd.args(["-p", "com.apple.quarantine"]).arg(target);
        let check_out = crate::run_command_output(&mut check_cmd, Duration::from_secs(5))
            .expect("read com.apple.quarantine xattr before clear");
        assert!(
            check_out.status.success(),
            "com.apple.quarantine must exist on {} before clear",
            target.display()
        );
        assert!(
            String::from_utf8_lossy(&check_out.stdout).contains("0081;00000000;Safari;"),
            "unexpected quarantine value on {}",
            target.display()
        );
    }

    clear_macos_quarantine_xattrs(&app_bundle);

    for target in &xattr_targets {
        let mut check_cmd = Command::new("/usr/bin/xattr");
        check_cmd.args(["-p", "com.apple.quarantine"]).arg(target);
        let check_out = crate::run_command_output(&mut check_cmd, Duration::from_secs(5))
            .expect("read com.apple.quarantine xattr after clear");
        assert!(
            !check_out.status.success(),
            "com.apple.quarantine must be removed from {}",
            target.display()
        );
    }

    // 4. apply_macos_bundle_update_in swaps bundles and cleans up .bak, and rolls back on failure.
    let bak_app = apps_dir.join(format!(".Rudis.app.bak.{}", std::process::id()));
    apply_macos_bundle_update_in(&new_app, &app_bundle, &state_dir, false)
        .expect("apply_macos_bundle_update_in should swap bundles");
    assert_eq!(take_last_update_error_in(&state_dir), None);
    assert_eq!(
        fs::read(app_bundle.join("Contents/MacOS/Rudis")).expect("read swapped Rudis"),
        b"new-macos-main"
    );
    assert_eq!(
        fs::read(app_bundle.join("Contents/MacOS/rudis-media-worker"))
            .expect("read swapped worker"),
        b"new-macos-worker"
    );
    assert!(!new_app.exists(), "staged new_app must be moved into place");
    assert!(
        !bak_app.exists(),
        "backup bundle must be removed after swap"
    );

    // Rollback when source_dir is missing: target_dir is moved to .bak then restored.
    let missing_source = apps_dir.join(".Rudis.app.new.missing");
    let err = apply_macos_bundle_update_in(&missing_source, &app_bundle, &state_dir, false)
        .expect_err("missing source_dir must fail bundle swap");
    assert!(matches!(err, UpdateError::Io(_)));
    let recorded_error = take_last_update_error_in(&state_dir);
    assert!(
        recorded_error
            .as_deref()
            .is_some_and(|msg| msg.contains("failed to move new app bundle into place")),
        "rollback must record update error in isolated state_dir, got {recorded_error:?}"
    );
    assert_eq!(
        fs::read(app_bundle.join("Contents/MacOS/Rudis")).expect("read restored Rudis"),
        b"new-macos-main"
    );
    assert_eq!(
        fs::read(app_bundle.join("Contents/MacOS/rudis-media-worker"))
            .expect("read restored worker"),
        b"new-macos-worker"
    );
    assert!(
        !bak_app.exists(),
        "backup bundle must be restored on rollback"
    );
}

fn populate_test_macos_bundle(bundle: &Path, main_bytes: &[u8], worker_bytes: &[u8]) {
    let contents = bundle.join("Contents");
    let macos = contents.join("MacOS");
    fs::create_dir_all(&macos).expect("create bundle MacOS dir");
    fs::write(contents.join("Info.plist"), b"<plist/>").expect("write Info.plist");
    fs::write(macos.join("Rudis"), main_bytes).expect("write Rudis");
    fs::write(macos.join("rudis-media-worker"), worker_bytes).expect("write rudis-media-worker");
}

#[test]
fn macos_bundle_swap_success_replaces_bundle_and_removes_backup() {
    let dir = TempDir::new();
    let target_dir = dir.path().join("Rudis.app");
    let source_dir = dir.path().join(".Rudis.app.new");
    let bak_app = dir.path().join(".Rudis.app.bak");

    populate_test_macos_bundle(&target_dir, b"old-main", b"old-worker");
    populate_test_macos_bundle(&source_dir, b"new-main", b"new-worker");

    let res = swap_macos_bundle_dirs(&source_dir, &target_dir, &bak_app, |from, to| {
        fs::rename(from, to)
    });
    assert!(res.is_ok(), "bundle swap should succeed: {res:?}");
    assert_eq!(
        fs::read(target_dir.join("Contents/MacOS/Rudis")).expect("read new main"),
        b"new-main"
    );
    assert_eq!(
        fs::read(target_dir.join("Contents/MacOS/rudis-media-worker")).expect("read new worker"),
        b"new-worker"
    );
    assert!(!source_dir.exists(), "source_dir should be moved");
    assert!(!bak_app.exists(), "backup bundle should be removed");
}

#[test]
fn macos_bundle_swap_install_failure_rolls_back_to_original_bundle() {
    let dir = TempDir::new();
    let target_dir = dir.path().join("Rudis.app");
    let missing_source = dir.path().join(".Rudis.app.missing");
    let bak_app = dir.path().join(".Rudis.app.bak");

    populate_test_macos_bundle(&target_dir, b"old-main", b"old-worker");

    let err = swap_macos_bundle_dirs(&missing_source, &target_dir, &bak_app, |from, to| {
        fs::rename(from, to)
    })
    .expect_err("missing source_dir must fail bundle swap");
    assert!(!err.rollback_failed, "rollback should succeed");
    assert!(
        err.message
            .contains("failed to move new app bundle into place"),
        "unexpected error message: {}",
        err.message
    );
    assert_eq!(
        fs::read(target_dir.join("Contents/MacOS/Rudis")).expect("read restored main"),
        b"old-main"
    );
    assert_eq!(
        fs::read(target_dir.join("Contents/MacOS/rudis-media-worker"))
            .expect("read restored worker"),
        b"old-worker"
    );
    assert!(!bak_app.exists(), "backup bundle should be restored");
}

#[test]
fn macos_bundle_swap_rollback_failure_returns_err_and_preserves_backup() {
    let dir = TempDir::new();
    let target_dir = dir.path().join("Rudis.app");
    let source_dir = dir.path().join(".Rudis.app.new");
    let bak_app = dir.path().join(".Rudis.app.bak");

    populate_test_macos_bundle(&target_dir, b"old-main", b"old-worker");
    populate_test_macos_bundle(&source_dir, b"new-main", b"new-worker");

    let err = swap_macos_bundle_dirs(&source_dir, &target_dir, &bak_app, |src, dst| {
        if src == source_dir && dst == target_dir {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated install rename failure",
            ));
        }
        if src == bak_app && dst == target_dir {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated rollback rename failure",
            ));
        }
        fs::rename(src, dst)
    })
    .expect_err("install + rollback failure must return Err");

    assert!(
        err.rollback_failed,
        "rollback_failed must be true so caller does not relaunch missing bundle"
    );
    assert!(
        err.message.contains("simulated install rename failure"),
        "error should include install failure context: {}",
        err.message
    );
    assert!(
        err.message.contains("simulated rollback rename failure"),
        "error should include rollback failure context: {}",
        err.message
    );
    assert!(
        !target_dir.exists(),
        "target_dir must remain absent when rollback fails"
    );
    assert_eq!(
        fs::read(bak_app.join("Contents/MacOS/Rudis")).expect("backup main preserved"),
        b"old-main"
    );
    assert_eq!(
        fs::read(bak_app.join("Contents/MacOS/rudis-media-worker"))
            .expect("backup worker preserved"),
        b"old-worker"
    );
}

#[test]
fn windows_installer_params_escape_quotes_backslashes_and_drive_root() {
    assert_eq!(
        build_windows_installer_params(Path::new(r"C:\Program Files\Rudis")),
        r#"/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="C:\Program Files\Rudis" /CLOSEAPPLICATIONS"#
    );
    assert_eq!(
        build_windows_installer_params(Path::new(r"C:\Program Files\Rudis\")),
        r#"/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="C:\Program Files\Rudis" /CLOSEAPPLICATIONS"#
    );
    assert_eq!(
        build_windows_installer_params(Path::new(r"C:\")),
        r#"/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="C:\\" /CLOSEAPPLICATIONS"#
    );
    assert_eq!(
        build_windows_installer_params(Path::new(r#"C:\Apps\My "Rudis"\"#)),
        r#"/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="C:\Apps\My \"Rudis\"" /CLOSEAPPLICATIONS"#
    );
    assert_eq!(
        build_windows_installer_params(Path::new(r#"C:\Apps\Foo\"Bar"#)),
        r#"/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="C:\Apps\Foo\\\"Bar" /CLOSEAPPLICATIONS"#
    );
}

#[test]
fn windows_installer_exit_and_wait_policy_handles_success_uac_cancel_timeout_and_errors() {
    const {
        assert!(WINDOWS_INSTALLER_TIMEOUT_MS >= 60_000);
        assert!(WINDOWS_INSTALLER_TIMEOUT_MS <= 30 * 60 * 1000);
    }

    assert_eq!(
        classify_windows_installer_wait_and_exit(WIN32_WAIT_OBJECT_0, Some(0)),
        Ok(())
    );

    let uac_shell_err = classify_windows_installer_shell_error(WIN32_ERROR_CANCELLED);
    assert!(
        matches!(uac_shell_err, UpdateError::PermissionDenied(ref msg) if msg.contains("1223")),
        "ShellExecuteExW 1223 must map to PermissionDenied, got {uac_shell_err:?}"
    );
    let other_shell_err = classify_windows_installer_shell_error(5);
    assert!(
        matches!(other_shell_err, UpdateError::HelperFailed(ref msg) if msg.contains('5')),
        "other ShellExecuteExW errors must map to HelperFailed, got {other_shell_err:?}"
    );

    let uac_exit_err =
        classify_windows_installer_wait_and_exit(WIN32_WAIT_OBJECT_0, Some(WIN32_ERROR_CANCELLED))
            .expect_err("exit code 1223 must fail");
    assert!(
        matches!(uac_exit_err, UpdateError::PermissionDenied(ref msg) if msg.contains("1223")),
        "exit code 1223 must map to PermissionDenied, got {uac_exit_err:?}"
    );

    let nonzero_exit_err = classify_windows_installer_wait_and_exit(WIN32_WAIT_OBJECT_0, Some(2))
        .expect_err("non-zero exit code must fail");
    assert!(
        matches!(nonzero_exit_err, UpdateError::HelperFailed(ref msg) if msg.contains('2')),
        "non-zero exit code must map to HelperFailed, got {nonzero_exit_err:?}"
    );

    let timeout_err = classify_windows_installer_wait_and_exit(WIN32_WAIT_TIMEOUT, None)
        .expect_err("WAIT_TIMEOUT must fail");
    assert!(
        matches!(timeout_err, UpdateError::HelperFailed(ref msg) if msg.contains("timed out")),
        "WAIT_TIMEOUT must report timeout, got {timeout_err:?}"
    );

    let wait_failed_err = classify_windows_installer_wait_and_exit(0xFFFF_FFFF, None)
        .expect_err("WAIT_FAILED must fail");
    assert!(
        matches!(wait_failed_err, UpdateError::HelperFailed(ref msg) if msg.contains("WaitForSingleObject")),
        "WAIT_FAILED must map to HelperFailed, got {wait_failed_err:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_swap_binaries_rolls_back_worker_when_main_is_directory() {
    use super::swap_linux_binaries_in_dir;

    let dir = TempDir::new();
    let install_dir = dir.path().join("install");
    let stage_dir = dir.path().join("stage");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&stage_dir).expect("create stage dir");

    let old_worker = b"old-linux-media-worker-v1-bytes";
    let new_main = b"new-linux-desktop-v2-bytes";
    let new_worker = b"new-linux-media-worker-v2-bytes";

    fs::write(install_dir.join("rudis-media-worker"), old_worker).expect("write old worker");
    // Make target_main a directory so the second rename fails with EISDIR after worker is swapped.
    fs::create_dir(install_dir.join("rudis-desktop")).expect("create target_main dir");
    fs::write(stage_dir.join("rudis-desktop"), new_main).expect("write staged main");
    fs::write(stage_dir.join("rudis-media-worker"), new_worker).expect("write staged worker");

    let err = swap_linux_binaries_in_dir(
        &install_dir,
        OsStr::new("rudis-desktop"),
        &stage_dir.join("rudis-desktop"),
        &stage_dir.join("rudis-media-worker"),
    )
    .expect_err("renaming file over directory must fail and roll back worker");

    assert!(
        matches!(err, UpdateError::Io(ref msg) if msg.contains("failed to replace main executable")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read(install_dir.join("rudis-media-worker")).expect("read restored worker"),
        old_worker,
        "old worker must be restored byte-for-byte after rollback"
    );
    assert!(
        install_dir.join("rudis-desktop").is_dir(),
        "target_main directory must remain intact"
    );
    for entry in fs::read_dir(&install_dir).expect("read install dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains(".new.") && !name.contains(".bak."),
            "unexpected leftover staging/backup file after successful rollback: {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn validate_apply_update_paths_rejects_macos_symlink_ancestors_and_escapes() {
    use crate::updater::MACHO_CPU_TYPE_ARM64;

    let mut macho_arm64 = vec![0u8; 32];
    macho_arm64[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
    macho_arm64[4..8].copy_from_slice(&MACHO_CPU_TYPE_ARM64.to_le_bytes());

    let dir = TempDir::new();
    let cache_dir = dir.path().join("cache");
    let apps_dir = dir.path().join("Applications");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    fs::create_dir_all(&apps_dir).expect("create apps dir");

    let target_app = apps_dir.join("Rudis.app");
    let source_app = apps_dir.join(".Rudis.app.new.42");
    populate_test_macos_bundle(&target_app, &macho_arm64, &macho_arm64);
    populate_test_macos_bundle(&source_app, &macho_arm64, &macho_arm64);

    // Valid relative framework symlinks inside source_app must be accepted.
    let fw_ver_a = source_app.join("Contents/Frameworks/Foo.framework/Versions/A");
    fs::create_dir_all(&fw_ver_a).expect("create framework Versions/A");
    fs::write(fw_ver_a.join("Foo"), b"framework-binary").expect("write framework binary");
    std::os::unix::fs::symlink(
        "A",
        source_app.join("Contents/Frameworks/Foo.framework/Versions/Current"),
    )
    .expect("symlink Current");
    std::os::unix::fs::symlink(
        "Versions/Current/Foo",
        source_app.join("Contents/Frameworks/Foo.framework/Foo"),
    )
    .expect("symlink Foo");

    let helper_exe = source_app.join("Contents/MacOS/Rudis");
    validate_apply_update_paths(
        TargetPlatformOs::MacOsAarch64,
        &helper_exe,
        &cache_dir,
        &source_app,
        &target_app,
    )
    .expect("valid macOS bundle with internal framework symlinks must pass");

    // 1. Escaping symlink inside source_app/Contents/Resources must be rejected.
    fs::create_dir_all(source_app.join("Contents/Resources")).expect("create Resources");
    let escape_link = source_app.join("Contents/Resources/escape");
    std::os::unix::fs::symlink("../../../outside", &escape_link).expect("symlink escape");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &helper_exe,
            &cache_dir,
            &source_app,
            &target_app,
        )
        .is_err(),
        "escaping symlink inside source_app must be rejected"
    );
    fs::remove_file(&escape_link).expect("remove escape link");

    // 2. source_app/Contents/MacOS as symlink (even internal) must be rejected.
    let linked_macos_src = apps_dir.join(".Rudis.app.new.43");
    fs::create_dir_all(linked_macos_src.join("Contents/Resources/RealMacOS"))
        .expect("create RealMacOS");
    fs::write(linked_macos_src.join("Contents/Info.plist"), b"<plist/>").expect("write plist");
    fs::write(
        linked_macos_src.join("Contents/Resources/RealMacOS/Rudis"),
        &macho_arm64,
    )
    .expect("write main");
    fs::write(
        linked_macos_src.join("Contents/Resources/RealMacOS/rudis-media-worker"),
        &macho_arm64,
    )
    .expect("write worker");
    std::os::unix::fs::symlink(
        "Resources/RealMacOS",
        linked_macos_src.join("Contents/MacOS"),
    )
    .expect("symlink MacOS");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &linked_macos_src.join("Contents/MacOS/Rudis"),
            &cache_dir,
            &linked_macos_src,
            &target_app,
        )
        .is_err(),
        "symlinked source Contents/MacOS must be rejected"
    );

    // 3. source_app/Contents as symlink must be rejected.
    let linked_contents_src = apps_dir.join(".Rudis.app.new.44");
    fs::create_dir_all(linked_contents_src.join("RealContents/MacOS"))
        .expect("create RealContents");
    fs::write(
        linked_contents_src.join("RealContents/Info.plist"),
        b"<plist/>",
    )
    .expect("write plist");
    fs::write(
        linked_contents_src.join("RealContents/MacOS/Rudis"),
        &macho_arm64,
    )
    .expect("write main");
    fs::write(
        linked_contents_src.join("RealContents/MacOS/rudis-media-worker"),
        &macho_arm64,
    )
    .expect("write worker");
    std::os::unix::fs::symlink("RealContents", linked_contents_src.join("Contents"))
        .expect("symlink Contents");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &linked_contents_src.join("Contents/MacOS/Rudis"),
            &cache_dir,
            &linked_contents_src,
            &target_app,
        )
        .is_err(),
        "symlinked source Contents must be rejected"
    );

    // 4. target_app/Contents as symlink must be rejected.
    let linked_target_app = apps_dir.join("SymlinkTarget.app");
    fs::create_dir_all(linked_target_app.join("RealContents/MacOS"))
        .expect("create target RealContents");
    fs::write(
        linked_target_app.join("RealContents/Info.plist"),
        b"<plist/>",
    )
    .expect("write target plist");
    std::os::unix::fs::symlink("RealContents", linked_target_app.join("Contents"))
        .expect("symlink target Contents");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &helper_exe,
            &cache_dir,
            &source_app,
            &linked_target_app,
        )
        .is_err(),
        "symlinked target Contents must be rejected"
    );
}

#[cfg(unix)]
#[test]
fn copy_dir_recursive_recreates_valid_symlinks_and_rejects_unsafe_symlinks() {
    use super::copy_dir_recursive;

    let dir = TempDir::new();
    let src = dir.path().join("src/Rudis.app");
    let dst = dir.path().join("dst/.Rudis.app.new");
    populate_test_macos_bundle(&src, b"main-bin", b"worker-bin");

    let fw_ver_a = src.join("Contents/Frameworks/Foo.framework/Versions/A");
    fs::create_dir_all(&fw_ver_a).expect("create framework Versions/A");
    fs::write(fw_ver_a.join("Foo"), b"framework-binary").expect("write framework binary");
    std::os::unix::fs::symlink(
        "A",
        src.join("Contents/Frameworks/Foo.framework/Versions/Current"),
    )
    .expect("symlink Current");
    std::os::unix::fs::symlink(
        "Versions/Current/Foo",
        src.join("Contents/Frameworks/Foo.framework/Foo"),
    )
    .expect("symlink Foo");

    copy_dir_recursive(&src, &dst).expect("copy_dir_recursive must preserve valid symlinks");

    let dst_current = dst.join("Contents/Frameworks/Foo.framework/Versions/Current");
    let dst_foo = dst.join("Contents/Frameworks/Foo.framework/Foo");
    assert!(
        fs::symlink_metadata(&dst_current)
            .expect("stat copied Current")
            .file_type()
            .is_symlink(),
        "Current must be recreated as a symlink, not dereferenced"
    );
    assert!(
        fs::symlink_metadata(&dst_foo)
            .expect("stat copied Foo")
            .file_type()
            .is_symlink(),
        "Foo must be recreated as a symlink, not dereferenced"
    );
    assert_eq!(
        fs::read_link(&dst_current).expect("read copied Current link"),
        Path::new("A")
    );
    assert_eq!(
        fs::read_link(&dst_foo).expect("read copied Foo link"),
        Path::new("Versions/Current/Foo")
    );
    assert_eq!(
        fs::read(&dst_foo).expect("read through copied symlink chain"),
        b"framework-binary"
    );

    // 1. Escaping relative symlink must be rejected.
    let esc_src = dir.path().join("esc-src/Rudis.app");
    let esc_dst = dir.path().join("esc-dst/.Rudis.app.new");
    fs::create_dir_all(esc_src.join("Contents/Resources")).expect("create esc Resources");
    std::os::unix::fs::symlink("../../../outside", esc_src.join("Contents/Resources/bad"))
        .expect("symlink bad");
    assert!(matches!(
        copy_dir_recursive(&esc_src, &esc_dst),
        Err(UpdateError::InvalidArchive(_))
    ));

    // 2. Absolute symlink must be rejected.
    let abs_src = dir.path().join("abs-src/Rudis.app");
    let abs_dst = dir.path().join("abs-dst/.Rudis.app.new");
    fs::create_dir_all(abs_src.join("Contents/Resources")).expect("create abs Resources");
    std::os::unix::fs::symlink("/etc/passwd", abs_src.join("Contents/Resources/abs"))
        .expect("symlink abs");
    assert!(matches!(
        copy_dir_recursive(&abs_src, &abs_dst),
        Err(UpdateError::InvalidArchive(_))
    ));

    // 3. Disallowed executable path symlink (Contents/MacOS/Rudis) must be rejected.
    let bin_src = dir.path().join("bin-src/Rudis.app");
    let bin_dst = dir.path().join("bin-dst/.Rudis.app.new");
    fs::create_dir_all(bin_src.join("Contents/MacOS")).expect("create bin MacOS");
    fs::create_dir_all(bin_src.join("Contents/Resources")).expect("create bin Resources");
    fs::write(bin_src.join("Contents/Resources/Rudis"), b"bin").expect("write target");
    std::os::unix::fs::symlink("../Resources/Rudis", bin_src.join("Contents/MacOS/Rudis"))
        .expect("symlink Rudis");
    assert!(matches!(
        copy_dir_recursive(&bin_src, &bin_dst),
        Err(UpdateError::InvalidArchive(_))
    ));
}

#[cfg(unix)]
#[test]
fn linux_failed_rollback_preserves_emergency_backup_across_startup_cleanup() {
    use super::{run_cleanup_update_in, swap_linux_binaries_in_dir_with_rename};
    use crate::updater::{cleanup_stale_staging_in, is_rudis_backup_name};

    assert!(is_rudis_backup_name(".rudis-media-worker.bak.1234"));
    assert!(is_rudis_backup_name(".Rudis.app.bak.1234"));
    assert!(!is_rudis_backup_name(
        ".rudis-media-worker.rollback-backup.1234"
    ));
    assert!(!is_rudis_backup_name(".Rudis.app.rollback-backup.1234"));

    let dir = TempDir::new();
    let install_dir = dir.path().join("install");
    let cache_dir = dir.path().join("cache");
    let stage_dir = cache_dir.join("updates").join("stage-cleanup-test");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&stage_dir).expect("create stage dir");

    let old_main = b"old-linux-desktop-v1";
    let old_worker = b"old-linux-media-worker-v1";
    let new_main = b"new-linux-desktop-v2";
    let new_worker = b"new-linux-media-worker-v2";

    fs::write(install_dir.join("rudis-desktop"), old_main).expect("write old main");
    fs::write(install_dir.join("rudis-media-worker"), old_worker).expect("write old worker");
    fs::write(stage_dir.join("rudis-desktop"), new_main).expect("write new main");
    fs::write(stage_dir.join("rudis-media-worker"), new_worker).expect("write new worker");

    let pid = std::process::id();
    let staged_main = install_dir.join(format!(".rudis-desktop.new.{pid}"));
    let target_main = install_dir.join("rudis-desktop");
    let backup_worker = install_dir.join(format!(".rudis-media-worker.bak.{pid}"));
    let target_worker = install_dir.join("rudis-media-worker");
    let emergency_backup = install_dir.join(format!(".rudis-media-worker.rollback-backup.{pid}"));

    let err = swap_linux_binaries_in_dir_with_rename(
        &install_dir,
        OsStr::new("rudis-desktop"),
        &stage_dir.join("rudis-desktop"),
        &stage_dir.join("rudis-media-worker"),
        |src, dst| {
            if src == staged_main && dst == target_main {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated main rename failure",
                ));
            }
            if src == backup_worker && dst == target_worker {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated worker rollback failure",
                ));
            }
            fs::rename(src, dst)
        },
    )
    .expect_err("failed main swap + failed rollback must return Err");

    assert!(
        matches!(err, UpdateError::Io(ref msg) if msg.contains(".rollback-backup.")),
        "error must report emergency rollback backup path, got {err:?}"
    );
    assert!(
        !backup_worker.exists(),
        "temporary .bak.<pid> should be moved to .rollback-backup.<pid>"
    );
    assert_eq!(
        fs::read(&emergency_backup).expect("emergency rollback backup must exist"),
        old_worker
    );

    // Plant a normal stale .bak.<pid> file and a stale stage dir, then run both cleanup paths.
    let stale_bak = install_dir.join(".rudis-desktop.bak.99999");
    fs::write(&stale_bak, b"stale-bak").expect("write stale bak");
    let stale_stage = cache_dir.join("updates").join("stage-stale-1");
    fs::create_dir_all(&stale_stage).expect("create stale stage");

    cleanup_stale_staging_in(&cache_dir, Some(&install_dir));
    assert!(
        !stale_bak.exists(),
        "normal stale .bak.<pid> must still be cleaned up on startup"
    );
    assert!(
        !stale_stage.exists(),
        "stale stage-* dir must be cleaned up on startup"
    );
    assert_eq!(
        fs::read(&emergency_backup)
            .expect("emergency rollback backup must survive cleanup_stale_staging_in"),
        old_worker
    );

    // Also verify run_cleanup_update_in preserves the emergency backup.
    let stage_for_cleanup = cache_dir.join("updates").join("stage-cleanup-2");
    fs::create_dir_all(&stage_for_cleanup).expect("create second stage dir");
    fs::write(&stale_bak, b"stale-bak-2").expect("write second stale bak");
    run_cleanup_update_in(&cache_dir, Some(&install_dir), &stage_for_cleanup)
        .expect("run_cleanup_update_in should succeed");
    assert!(!stale_bak.exists());
    assert!(!stage_for_cleanup.exists());
    assert_eq!(
        fs::read(&emergency_backup)
            .expect("emergency rollback backup must survive run_cleanup_update_in"),
        old_worker
    );
}

#[cfg(unix)]
#[test]
fn prepare_updates_fail_closed_on_symlinked_app_bundle_and_executable_paths() {
    use super::{detect_macos_app_bundle, prepare_linux_update_in, prepare_macos_update_in};
    use crate::updater::MACHO_CPU_TYPE_ARM64;

    let mut macho_arm64 = vec![0u8; 32];
    macho_arm64[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
    macho_arm64[4..8].copy_from_slice(&MACHO_CPU_TYPE_ARM64.to_le_bytes());
    let mut new_main = macho_arm64.clone();
    new_main.extend_from_slice(b"new-macos-main");
    let mut new_worker = macho_arm64;
    new_worker.extend_from_slice(b"new-macos-worker");

    let dir = TempDir::new();
    let cache_dir = dir.path().join("cache");
    let other_dir = dir.path().join("other-dir");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    fs::create_dir_all(&other_dir).expect("create other dir");

    let orig_main = b"other-dir-original-main";
    let orig_worker = b"other-dir-original-worker";
    fs::write(other_dir.join("Rudis"), orig_main).expect("write original Rudis");
    fs::write(other_dir.join("rudis-media-worker"), orig_worker).expect("write original worker");

    let macos_zip = dir.path().join("rudis-macos.zip");
    write_test_zip(
        &macos_zip,
        &[
            ("Rudis.app/Contents/Info.plist", b"<plist/>"),
            ("Rudis.app/Contents/MacOS/Rudis", &new_main),
            ("Rudis.app/Contents/MacOS/rudis-media-worker", &new_worker),
        ],
    );

    // 1. Rudis.app/Contents/MacOS -> <other_dir> must fail closed instead of falling back to prepare_linux_update_in.
    let app_with_linked_macos = dir.path().join("Rudis.app");
    fs::create_dir_all(app_with_linked_macos.join("Contents")).expect("create Contents dir");
    fs::write(
        app_with_linked_macos.join("Contents/Info.plist"),
        b"<plist/>",
    )
    .expect("write Info.plist");
    std::os::unix::fs::symlink(&other_dir, app_with_linked_macos.join("Contents/MacOS"))
        .expect("symlink Contents/MacOS to other_dir");
    let linked_macos_exe = app_with_linked_macos.join("Contents/MacOS/Rudis");

    assert!(matches!(
        detect_macos_app_bundle(&linked_macos_exe),
        Err(UpdateError::PermissionDenied(_))
    ));
    let err = prepare_macos_update_in(
        &macos_zip,
        StagedArtifactKind::ZipArchive,
        "1.0.0",
        TargetPlatformOs::MacOsAarch64,
        &linked_macos_exe,
        &cache_dir,
    )
    .expect_err("symlinked Contents/MacOS must fail closed");
    assert!(
        matches!(err, UpdateError::PermissionDenied(_)),
        "expected PermissionDenied for symlinked Contents/MacOS, got {err:?}"
    );
    assert_eq!(
        fs::read(other_dir.join("Rudis")).expect("read untouched Rudis"),
        orig_main,
        "symlink target directory must not be modified by fallback"
    );
    assert_eq!(
        fs::read(other_dir.join("rudis-media-worker")).expect("read untouched worker"),
        orig_worker,
        "symlink target worker must not be modified by fallback"
    );

    // 2. Rudis.app/Contents -> <other_contents> and Linked.app -> <real_app> must also fail closed.
    let real_contents = dir.path().join("real-contents");
    fs::create_dir_all(real_contents.join("MacOS")).expect("create real-contents/MacOS");
    fs::write(real_contents.join("Info.plist"), b"<plist/>").expect("write real Info.plist");
    fs::write(real_contents.join("MacOS/Rudis"), orig_main).expect("write real Rudis");
    let app_with_linked_contents = dir.path().join("LinkedContents.app");
    fs::create_dir_all(&app_with_linked_contents).expect("create LinkedContents.app");
    std::os::unix::fs::symlink(&real_contents, app_with_linked_contents.join("Contents"))
        .expect("symlink Contents");
    assert!(matches!(
        detect_macos_app_bundle(&app_with_linked_contents.join("Contents/MacOS/Rudis")),
        Err(UpdateError::PermissionDenied(_))
    ));

    let real_app = dir.path().join("Real.app");
    populate_test_macos_bundle(&real_app, orig_main, orig_worker);
    let linked_app = dir.path().join("Linked.app");
    std::os::unix::fs::symlink(&real_app, &linked_app).expect("symlink .app");
    assert!(matches!(
        detect_macos_app_bundle(&linked_app.join("Contents/MacOS/Rudis")),
        Err(UpdateError::PermissionDenied(_))
    ));

    // 3. prepare_linux_update_in and prepare_windows_update_in reject symlinked exe and symlinked parent dir.
    let linked_parent = dir.path().join("linked-install");
    std::os::unix::fs::symlink(&other_dir, &linked_parent).expect("symlink parent dir");
    let exe_via_linked_parent = linked_parent.join("Rudis");
    assert!(matches!(
        prepare_linux_update_in(
            &macos_zip,
            StagedArtifactKind::ZipArchive,
            "1.0.0",
            TargetPlatformOs::LinuxX86_64,
            &exe_via_linked_parent,
            &cache_dir,
        ),
        Err(UpdateError::PermissionDenied(_))
    ));
    assert!(matches!(
        prepare_windows_update_in(
            &macos_zip,
            StagedArtifactKind::ZipArchive,
            "1.0.0",
            TargetPlatformOs::WindowsX86_64,
            &exe_via_linked_parent,
            &cache_dir,
        ),
        Err(UpdateError::PermissionDenied(_))
    ));

    let real_install = dir.path().join("real-install");
    fs::create_dir_all(&real_install).expect("create real-install");
    let linked_exe = real_install.join("rudis-desktop");
    std::os::unix::fs::symlink(other_dir.join("Rudis"), &linked_exe).expect("symlink exe");
    assert!(matches!(
        prepare_linux_update_in(
            &macos_zip,
            StagedArtifactKind::ZipArchive,
            "1.0.0",
            TargetPlatformOs::LinuxX86_64,
            &linked_exe,
            &cache_dir,
        ),
        Err(UpdateError::PermissionDenied(_))
    ));
    assert!(matches!(
        prepare_windows_update_in(
            &macos_zip,
            StagedArtifactKind::ZipArchive,
            "1.0.0",
            TargetPlatformOs::WindowsX86_64,
            &linked_exe,
            &cache_dir,
        ),
        Err(UpdateError::PermissionDenied(_))
    ));
    assert_eq!(
        fs::read(other_dir.join("Rudis")).expect("read untouched Rudis after direct checks"),
        orig_main
    );
}
