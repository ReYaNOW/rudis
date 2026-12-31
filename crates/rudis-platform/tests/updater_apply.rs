#[cfg(unix)]
use rudis_platform::updater::cleanup_stale_staging_in;
use rudis_platform::updater::{
    ELF_MACHINE_X86_64, MACHO_CPU_TYPE_ARM64, PE_MACHINE_AMD64, PE_MACHINE_I386, TargetPlatformOs,
    UpdateError, run_cleanup_update_in, swap_linux_binaries_in_dir, unique_staging_token,
    validate_apply_installer_paths, validate_apply_update_paths, wait_for_stdin_eof,
};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", unique_staging_token()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_elf64_le(machine: u16, tag: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 64 + tag.len()];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
    bytes[64..].copy_from_slice(tag);
    bytes
}

fn make_pe(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x90];
    bytes[0..2].copy_from_slice(b"MZ");
    let pe_offset: u32 = 0x80;
    bytes[0x3C..0x40].copy_from_slice(&pe_offset.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    bytes
}

fn make_macho_thin64_le(cputype: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 32];
    bytes[0..4].copy_from_slice(&0xCFFA_EDFEu32.to_be_bytes());
    bytes[4..8].copy_from_slice(&cputype.to_le_bytes());
    bytes
}

fn assert_no_temp_swap_artifacts(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read install dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains(".bak.") && !name.contains(".new."),
            "unexpected leftover swap artifact: {name}"
        );
    }
}

#[test]
fn linux_swap_replaces_both_binaries_atomically() {
    let tmp = TempDirGuard::new("rudis-linux-swap-ok");
    let install_dir = tmp.path().join("install");
    let stage_dir = tmp.path().join("stage");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&stage_dir).expect("create stage dir");

    let old_main = make_elf64_le(ELF_MACHINE_X86_64, b"old-main");
    let old_worker = make_elf64_le(ELF_MACHINE_X86_64, b"old-worker");
    let new_main = make_elf64_le(ELF_MACHINE_X86_64, b"new-main");
    let new_worker = make_elf64_le(ELF_MACHINE_X86_64, b"new-worker");

    fs::write(install_dir.join("rudis-desktop"), &old_main).expect("write old main");
    fs::write(install_dir.join("rudis-media-worker"), &old_worker).expect("write old worker");
    let staged_main = stage_dir.join("rudis-desktop");
    let staged_worker = stage_dir.join("rudis-media-worker");
    fs::write(&staged_main, &new_main).expect("write new main");
    fs::write(&staged_worker, &new_worker).expect("write new worker");

    swap_linux_binaries_in_dir(
        &install_dir,
        OsStr::new("rudis-desktop"),
        &staged_main,
        &staged_worker,
    )
    .expect("linux swap should succeed");

    assert_eq!(
        fs::read(install_dir.join("rudis-desktop")).expect("read replaced main"),
        new_main
    );
    assert_eq!(
        fs::read(install_dir.join("rudis-media-worker")).expect("read replaced worker"),
        new_worker
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let main_mode = fs::metadata(install_dir.join("rudis-desktop"))
            .expect("main metadata")
            .permissions()
            .mode()
            & 0o777;
        let worker_mode = fs::metadata(install_dir.join("rudis-media-worker"))
            .expect("worker metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(main_mode, 0o755);
        assert_eq!(worker_mode, 0o755);
    }

    assert_no_temp_swap_artifacts(&install_dir);
}

#[test]
fn linux_swap_succeeds_when_old_media_worker_absent() {
    let tmp = TempDirGuard::new("rudis-linux-swap-no-worker");
    let install_dir = tmp.path().join("install");
    let stage_dir = tmp.path().join("stage");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&stage_dir).expect("create stage dir");

    let old_main = make_elf64_le(ELF_MACHINE_X86_64, b"old-main");
    let new_main = make_elf64_le(ELF_MACHINE_X86_64, b"new-main");
    let new_worker = make_elf64_le(ELF_MACHINE_X86_64, b"new-worker");

    fs::write(install_dir.join("rudis-desktop"), &old_main).expect("write old main");
    let staged_main = stage_dir.join("rudis-desktop");
    let staged_worker = stage_dir.join("rudis-media-worker");
    fs::write(&staged_main, &new_main).expect("write new main");
    fs::write(&staged_worker, &new_worker).expect("write new worker");

    swap_linux_binaries_in_dir(
        &install_dir,
        OsStr::new("rudis-desktop"),
        &staged_main,
        &staged_worker,
    )
    .expect("linux swap without old worker should succeed");

    assert_eq!(
        fs::read(install_dir.join("rudis-desktop")).expect("read replaced main"),
        new_main
    );
    assert_eq!(
        fs::read(install_dir.join("rudis-media-worker")).expect("read new worker"),
        new_worker
    );
    assert_no_temp_swap_artifacts(&install_dir);
}

#[test]
fn linux_swap_rolls_back_media_worker_when_main_rename_fails() {
    // Case 1: old rudis-media-worker existed -> must be restored on 2nd rename failure.
    let tmp1 = TempDirGuard::new("rudis-linux-swap-rollback-existing");
    let install_dir1 = tmp1.path().join("install");
    let stage_dir1 = tmp1.path().join("stage");
    fs::create_dir_all(&install_dir1).expect("create install dir");
    fs::create_dir_all(&stage_dir1).expect("create stage dir");

    let old_worker = make_elf64_le(ELF_MACHINE_X86_64, b"old-worker");
    let new_main = make_elf64_le(ELF_MACHINE_X86_64, b"new-main");
    let new_worker = make_elf64_le(ELF_MACHINE_X86_64, b"new-worker");

    // Make target main binary a non-empty directory so rename(file, dir) fails.
    let blocking_dir1 = install_dir1.join("rudis-desktop");
    fs::create_dir_all(&blocking_dir1).expect("create blocking dir");
    fs::write(blocking_dir1.join("keep"), b"busy").expect("populate blocking dir");
    fs::write(install_dir1.join("rudis-media-worker"), &old_worker).expect("write old worker");

    let staged_main1 = stage_dir1.join("rudis-desktop");
    let staged_worker1 = stage_dir1.join("rudis-media-worker");
    fs::write(&staged_main1, &new_main).expect("write new main");
    fs::write(&staged_worker1, &new_worker).expect("write new worker");

    let err1 = swap_linux_binaries_in_dir(
        &install_dir1,
        OsStr::new("rudis-desktop"),
        &staged_main1,
        &staged_worker1,
    )
    .expect_err("2nd rename onto non-empty dir must fail");
    assert!(matches!(err1, UpdateError::Io(_)));
    assert_eq!(
        fs::read(install_dir1.join("rudis-media-worker")).expect("read rolled-back worker"),
        old_worker
    );
    assert_no_temp_swap_artifacts(&install_dir1);

    // Case 2: old rudis-media-worker was absent -> newly placed worker must be removed.
    let tmp2 = TempDirGuard::new("rudis-linux-swap-rollback-absent");
    let install_dir2 = tmp2.path().join("install");
    let stage_dir2 = tmp2.path().join("stage");
    fs::create_dir_all(&install_dir2).expect("create install dir");
    fs::create_dir_all(&stage_dir2).expect("create stage dir");

    let blocking_dir2 = install_dir2.join("rudis-desktop");
    fs::create_dir_all(&blocking_dir2).expect("create blocking dir");
    fs::write(blocking_dir2.join("keep"), b"busy").expect("populate blocking dir");

    let staged_main2 = stage_dir2.join("rudis-desktop");
    let staged_worker2 = stage_dir2.join("rudis-media-worker");
    fs::write(&staged_main2, &new_main).expect("write new main");
    fs::write(&staged_worker2, &new_worker).expect("write new worker");

    let err2 = swap_linux_binaries_in_dir(
        &install_dir2,
        OsStr::new("rudis-desktop"),
        &staged_main2,
        &staged_worker2,
    )
    .expect_err("2nd rename onto non-empty dir must fail");
    assert!(matches!(err2, UpdateError::Io(_)));
    assert!(
        !install_dir2.join("rudis-media-worker").exists(),
        "newly placed rudis-media-worker should be removed on rollback"
    );
    assert_no_temp_swap_artifacts(&install_dir2);
}

#[test]
fn wait_for_stdin_eof_returns_ok_on_close_and_errors_on_timeout() {
    // Closing write_end delivers EOF -> Ok(()).
    let (read_end, write_end) = std::io::pipe().expect("create pipe");
    drop(write_end);
    wait_for_stdin_eof(read_end, Duration::from_secs(1)).expect("EOF should return Ok(())");

    // Open write_end with short timeout -> Err(UpdateError::HelperFailed(_)).
    let (read_end, _write_end) = std::io::pipe().expect("create pipe");
    let started = Instant::now();
    let err = wait_for_stdin_eof(read_end, Duration::from_millis(80))
        .expect_err("open pipe should time out");
    assert!(
        matches!(err, UpdateError::HelperFailed(_)),
        "expected HelperFailed, got {err:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(60));
}

#[test]
fn cleanup_update_cli_removes_valid_stage_and_rejects_escape_or_symlink() {
    let tmp = TempDirGuard::new("rudis-cleanup-cli");
    let cache_dir = tmp.path().join("cache");
    let updates_dir = cache_dir.join("updates");
    let stage_dir = updates_dir.join("stage-123");
    let active_run_dir = updates_dir.join("run-active");
    let install_dir = tmp.path().join("install");
    let outside_dir = tmp.path().join("outside");

    fs::create_dir_all(&stage_dir).expect("create stage dir");
    fs::write(stage_dir.join("helper.exe"), b"helper").expect("write stage file");
    fs::create_dir_all(&active_run_dir).expect("create active run dir");
    fs::write(active_run_dir.join("download.zip"), b"in-progress").expect("write active file");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::write(install_dir.join(".rudis-desktop.bak.1234"), b"bak").expect("write bak");
    fs::write(install_dir.join(".rudis-media-worker.bak.5678"), b"bak2").expect("write bak2");
    fs::write(install_dir.join("rudis-desktop"), b"keep").expect("write live bin");
    fs::create_dir_all(&outside_dir).expect("create outside dir");

    // Reject path outside <cache>/updates/.
    assert!(
        run_cleanup_update_in(&cache_dir, Some(&install_dir), &outside_dir).is_err(),
        "path outside updates cache must be rejected"
    );
    assert!(outside_dir.exists());

    // Reject traversal via ..
    let escaped = updates_dir
        .join("stage-123")
        .join("..")
        .join("..")
        .join("outside");
    assert!(
        run_cleanup_update_in(&cache_dir, Some(&install_dir), &escaped).is_err(),
        "parent-dir escape must be rejected"
    );
    assert!(outside_dir.exists());

    // Reject symlink inside updates cache.
    #[cfg(unix)]
    {
        let link_stage = updates_dir.join("stage-link");
        std::os::unix::fs::symlink(&outside_dir, &link_stage).expect("create stage symlink");
        assert!(
            run_cleanup_update_in(&cache_dir, Some(&install_dir), &link_stage).is_err(),
            "symlink stage_dir must be rejected"
        );
        assert!(outside_dir.exists());
    }

    // Valid stage_dir is removed along with .rudis-*.bak.* in install_dir,
    // while sibling run-active and live binaries stay untouched.
    run_cleanup_update_in(&cache_dir, Some(&install_dir), &stage_dir)
        .expect("valid cleanup should succeed");
    assert!(!stage_dir.exists());
    assert!(!install_dir.join(".rudis-desktop.bak.1234").exists());
    assert!(!install_dir.join(".rudis-media-worker.bak.5678").exists());
    assert!(active_run_dir.exists());
    assert!(active_run_dir.join("download.zip").exists());
    assert!(install_dir.join("rudis-desktop").exists());

    // Tolerates NotFound if stage_dir was already removed.
    run_cleanup_update_in(&cache_dir, Some(&install_dir), &stage_dir)
        .expect("cleanup of already-removed stage should succeed");
}

#[test]
fn apply_update_cli_rejects_symlinks_and_untrusted_paths() {
    let tmp = TempDirGuard::new("rudis-apply-update-validate");
    let cache_dir = tmp.path().join("cache");
    let updates_dir = cache_dir.join("updates");

    // --- Windows branch ---
    let win_stage = updates_dir.join("stage-win");
    let win_target = tmp.path().join("win-install");
    fs::create_dir_all(&win_stage).expect("create win stage");
    fs::create_dir_all(&win_target).expect("create win target");
    fs::write(
        win_stage.join("rudis-desktop.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write win staged main");
    fs::write(
        win_stage.join("rudis-media-worker.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write win staged worker");
    fs::write(
        win_target.join("rudis-desktop.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write win target main");
    let win_exe = win_stage.join("rudis-desktop.exe");

    // Happy path succeeds.
    validate_apply_update_paths(
        TargetPlatformOs::WindowsX86_64,
        &win_exe,
        &cache_dir,
        &win_stage,
        &win_target,
    )
    .expect("valid Windows apply-update paths should pass");

    // Reject source_dir outside <cache>/updates/.
    let outside_stage = tmp.path().join("outside-win-stage");
    fs::create_dir_all(&outside_stage).expect("create outside stage");
    fs::write(
        outside_stage.join("rudis-desktop.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write outside main");
    fs::write(
        outside_stage.join("rudis-media-worker.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write outside worker");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::WindowsX86_64,
            &outside_stage.join("rudis-desktop.exe"),
            &cache_dir,
            &outside_stage,
            &win_target,
        )
        .is_err(),
        "source_dir outside cache/updates must be rejected"
    );

    // Reject source_dir != current_exe.parent().
    let other_exe = updates_dir.join("stage-other").join("rudis-desktop.exe");
    fs::create_dir_all(other_exe.parent().expect("parent")).expect("create other stage");
    fs::write(&other_exe, make_pe(PE_MACHINE_AMD64)).expect("write other exe");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::WindowsX86_64,
            &other_exe,
            &cache_dir,
            &win_stage,
            &win_target,
        )
        .is_err(),
        "source_dir not matching current_exe.parent() must be rejected"
    );

    // Reject target_dir missing rudis-desktop.exe.
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("create empty target");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::WindowsX86_64,
            &win_exe,
            &cache_dir,
            &win_stage,
            &empty_target,
        )
        .is_err(),
        "target_dir without rudis-desktop.exe must be rejected"
    );

    // Reject symlinks in source_dir and target_dir.
    #[cfg(unix)]
    {
        let link_source = updates_dir.join("stage-symlink");
        std::os::unix::fs::symlink(&win_stage, &link_source).expect("create source symlink");
        assert!(
            validate_apply_update_paths(
                TargetPlatformOs::WindowsX86_64,
                &link_source.join("rudis-desktop.exe"),
                &cache_dir,
                &link_source,
                &win_target,
            )
            .is_err(),
            "symlink source_dir must be rejected"
        );

        let link_target = tmp.path().join("win-target-symlink");
        std::os::unix::fs::symlink(&win_target, &link_target).expect("create target symlink");
        assert!(
            validate_apply_update_paths(
                TargetPlatformOs::WindowsX86_64,
                &win_exe,
                &cache_dir,
                &win_stage,
                &link_target,
            )
            .is_err(),
            "symlink target_dir must be rejected"
        );
    }

    // --- macOS branch ---
    let apps_dir = tmp.path().join("Applications");
    let target_app = apps_dir.join("Rudis.app");
    let new_app = apps_dir.join(".Rudis.app.new.4242");
    fs::create_dir_all(target_app.join("Contents/MacOS")).expect("create target app");
    fs::write(target_app.join("Contents/Info.plist"), b"<plist/>").expect("write target plist");
    fs::create_dir_all(new_app.join("Contents/MacOS")).expect("create new app");
    fs::write(new_app.join("Contents/Info.plist"), b"<plist/>").expect("write new plist");
    fs::write(
        new_app.join("Contents/MacOS/Rudis"),
        make_macho_thin64_le(MACHO_CPU_TYPE_ARM64),
    )
    .expect("write macos main");
    fs::write(
        new_app.join("Contents/MacOS/rudis-media-worker"),
        make_macho_thin64_le(MACHO_CPU_TYPE_ARM64),
    )
    .expect("write macos worker");
    let macos_exe = new_app.join("Contents/MacOS/Rudis");

    // Happy path succeeds.
    validate_apply_update_paths(
        TargetPlatformOs::MacOsAarch64,
        &macos_exe,
        &cache_dir,
        &new_app,
        &target_app,
    )
    .expect("valid macOS apply-update paths should pass");

    // Reject macOS source_dir without .Rudis.app.new. prefix.
    let bad_prefix_app = apps_dir.join("Other.app");
    fs::create_dir_all(bad_prefix_app.join("Contents/MacOS")).expect("create bad prefix app");
    fs::write(bad_prefix_app.join("Contents/Info.plist"), b"<plist/>").expect("write plist");
    fs::write(
        bad_prefix_app.join("Contents/MacOS/Rudis"),
        make_macho_thin64_le(MACHO_CPU_TYPE_ARM64),
    )
    .expect("write main");
    fs::write(
        bad_prefix_app.join("Contents/MacOS/rudis-media-worker"),
        make_macho_thin64_le(MACHO_CPU_TYPE_ARM64),
    )
    .expect("write worker");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &bad_prefix_app.join("Contents/MacOS/Rudis"),
            &cache_dir,
            &bad_prefix_app,
            &target_app,
        )
        .is_err(),
        "macOS source_dir without .Rudis.app.new. prefix must be rejected"
    );

    // Reject macOS target_dir without Contents/Info.plist.
    let broken_target_app = apps_dir.join("Broken.app");
    fs::create_dir_all(&broken_target_app).expect("create broken target app");
    assert!(
        validate_apply_update_paths(
            TargetPlatformOs::MacOsAarch64,
            &macos_exe,
            &cache_dir,
            &new_app,
            &broken_target_app,
        )
        .is_err(),
        "macOS target_dir missing Info.plist must be rejected"
    );

    // Reject macOS symlink in source_dir/target_dir.
    #[cfg(unix)]
    {
        let link_app = apps_dir.join("Link.app");
        std::os::unix::fs::symlink(&target_app, &link_app).expect("create link app");
        assert!(
            validate_apply_update_paths(
                TargetPlatformOs::MacOsAarch64,
                &macos_exe,
                &cache_dir,
                &new_app,
                &link_app,
            )
            .is_err(),
            "macOS symlink target_dir must be rejected"
        );
    }
}

#[test]
fn apply_installer_cli_rejects_non_exe_symlink_and_outside_cache() {
    let tmp = TempDirGuard::new("rudis-apply-installer-validate");
    let cache_dir = tmp.path().join("cache");
    let stage_dir = cache_dir.join("updates").join("stage-inst");
    let target_dir = tmp.path().join("ProgramFilesRudis");
    fs::create_dir_all(&stage_dir).expect("create stage dir");
    fs::create_dir_all(&target_dir).expect("create target dir");

    let helper_exe = stage_dir.join("rudis-desktop.exe");
    let valid_installer = stage_dir.join("Rudis-0.2.0-setup.exe");
    fs::write(&helper_exe, make_pe(PE_MACHINE_AMD64)).expect("write helper exe");
    // Inno Setup 6 is 32-bit x86 PE (PE_MACHINE_I386).
    fs::write(&valid_installer, make_pe(PE_MACHINE_I386)).expect("write valid installer");
    fs::write(
        target_dir.join("rudis-desktop.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write target exe");

    // Happy path succeeds.
    validate_apply_installer_paths(&helper_exe, &cache_dir, &valid_installer, &target_dir)
        .expect("valid installer paths should pass");

    // Reject non-.exe extension.
    let non_exe = stage_dir.join("Rudis-0.2.0-setup.bat");
    fs::write(&non_exe, make_pe(PE_MACHINE_I386)).expect("write non-exe");
    assert!(
        validate_apply_installer_paths(&helper_exe, &cache_dir, &non_exe, &target_dir).is_err(),
        "non-.exe installer must be rejected"
    );

    // Reject invalid PE content.
    let bad_pe = stage_dir.join("broken-setup.exe");
    fs::write(&bad_pe, b"not a PE binary at all").expect("write bad PE");
    assert!(
        validate_apply_installer_paths(&helper_exe, &cache_dir, &bad_pe, &target_dir).is_err(),
        "invalid PE installer must be rejected"
    );

    // Reject path outside <cache>/updates/.
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    let outside_installer = outside_dir.join("setup.exe");
    let outside_helper = outside_dir.join("rudis-desktop.exe");
    fs::write(&outside_installer, make_pe(PE_MACHINE_I386)).expect("write outside installer");
    fs::write(&outside_helper, make_pe(PE_MACHINE_AMD64)).expect("write outside helper");
    assert!(
        validate_apply_installer_paths(
            &outside_helper,
            &cache_dir,
            &outside_installer,
            &target_dir
        )
        .is_err(),
        "installer outside cache/updates must be rejected"
    );

    // Reject symlink installer.
    #[cfg(unix)]
    {
        let link_installer = stage_dir.join("link-setup.exe");
        std::os::unix::fs::symlink(&valid_installer, &link_installer)
            .expect("create installer symlink");
        assert!(
            validate_apply_installer_paths(&helper_exe, &cache_dir, &link_installer, &target_dir)
                .is_err(),
            "symlink installer must be rejected"
        );
    }

    // Reject target_dir missing rudis-desktop.exe.
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("create empty target");
    assert!(
        validate_apply_installer_paths(&helper_exe, &cache_dir, &valid_installer, &empty_target)
            .is_err(),
        "target_dir without rudis-desktop.exe must be rejected"
    );
}

#[cfg(unix)]
#[test]
fn cleanup_stale_staging_does_not_follow_symlink_updates_dir() {
    let tmp = TempDirGuard::new("rudis-cleanup-symlink-root");
    let cache_dir = tmp.path().join("cache");
    let victim_dir = tmp.path().join("victim-updates");
    let victim_run = victim_dir.join("run-victim");
    let victim_stage = victim_dir.join("stage-victim");
    let victim_sentinel = victim_run.join("keep.txt");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    fs::create_dir_all(&victim_run).expect("create victim run dir");
    fs::create_dir_all(&victim_stage).expect("create victim stage dir");
    fs::write(&victim_sentinel, b"must-survive").expect("write victim sentinel");

    let updates_link = cache_dir.join("updates");
    std::os::unix::fs::symlink(&victim_dir, &updates_link).expect("symlink updates dir");

    let victim_install = tmp.path().join("victim-install");
    let victim_backup = victim_install.join(".rudis-desktop.bak.12345");
    fs::create_dir_all(&victim_install).expect("create victim install dir");
    fs::write(&victim_backup, b"keep-backup").expect("write victim backup");
    let install_link = tmp.path().join("install-link");
    std::os::unix::fs::symlink(&victim_install, &install_link).expect("symlink install dir");

    cleanup_stale_staging_in(&cache_dir, Some(&install_link));

    assert!(
        victim_sentinel.exists(),
        "cleanup must not delete files inside symlinked updates dir"
    );
    assert!(
        victim_stage.exists(),
        "cleanup must not delete stage-* inside symlinked updates dir"
    );
    assert!(
        victim_backup.exists(),
        "cleanup must not delete backups inside symlinked install dir"
    );
    assert!(
        fs::symlink_metadata(&updates_link)
            .expect("updates link metadata")
            .file_type()
            .is_symlink(),
        "updates symlink itself must remain untouched"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn windows_cleanup_update_retries_locked_file_and_rejects_junction() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;
    use std::thread;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let tmp = TempDirGuard::new("rudis-win-cleanup-ntfs");
    let cache_dir = tmp.path().join("cache");
    let updates_dir = cache_dir.join("updates");
    let stage_dir = updates_dir.join("stage-win-retry");
    let install_dir = tmp.path().join("install");
    let outside_dir = tmp.path().join("outside");

    fs::create_dir_all(&stage_dir).expect("create stage dir");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&outside_dir).expect("create outside dir");

    let locked_helper = stage_dir.join("rudis-desktop.exe");
    fs::write(&locked_helper, make_pe(PE_MACHINE_AMD64)).expect("write staged helper");
    fs::write(install_dir.join(".rudis-desktop.bak.4242"), b"old-main").expect("write main bak");
    fs::write(
        install_dir.join(".rudis-media-worker.bak.4242"),
        b"old-worker",
    )
    .expect("write worker bak");
    fs::write(
        install_dir.join("rudis-desktop.exe"),
        make_pe(PE_MACHINE_AMD64),
    )
    .expect("write live desktop exe");
    fs::write(outside_dir.join("keep.txt"), b"must-survive").expect("write outside sentinel");

    // 1. Reject an NTFS directory junction pointing outside <cache>/updates/.
    let mut mklink = Command::new("cmd.exe");
    mklink.current_dir(&updates_dir).args([
        "/C",
        "mklink",
        "/J",
        "stage-junction",
        r"..\..\outside",
    ]);
    let mklink_out = rudis_platform::run_command_output(&mut mklink, Duration::from_secs(5))
        .expect("run mklink /J");
    assert!(
        mklink_out.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&mklink_out.stderr)
    );
    let junction_stage = updates_dir.join("stage-junction");
    let junction_err = run_cleanup_update_in(&cache_dir, Some(&install_dir), &junction_stage)
        .expect_err("NTFS junction stage_dir must be rejected");
    assert!(matches!(junction_err, UpdateError::PermissionDenied(_)));
    assert!(
        outside_dir.join("keep.txt").exists(),
        "cleanup must never delete files behind an NTFS junction"
    );
    fs::remove_dir(&junction_stage).expect("remove test NTFS junction");

    // 2. Hold a handle without FILE_SHARE_DELETE briefly, then release it so retry succeeds.
    let lock_handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&locked_helper)
        .expect("lock staged helper without delete share");
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(250));
        drop(lock_handle);
    });

    run_cleanup_update_in(&cache_dir, Some(&install_dir), &stage_dir)
        .expect("cleanup must retry until transient NTFS lock clears");
    releaser.join().expect("lock releaser thread should finish");

    assert!(!stage_dir.exists(), "stage_dir must be removed after retry");
    assert!(!install_dir.join(".rudis-desktop.bak.4242").exists());
    assert!(!install_dir.join(".rudis-media-worker.bak.4242").exists());
    assert!(install_dir.join("rudis-desktop.exe").exists());
}
