use super::{WindowsSwapPaths, stage_windows_installer, swap_windows_staged_files};
use crate::updater::{
    PE_MACHINE_AMD64, PE_MACHINE_I386, PreparedUpdatePayload, StagedArtifactKind, TargetPlatformOs,
};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
