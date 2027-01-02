use rudis_platform::updater::{
    ELF_MACHINE_X86_64, MACHO_CPU_TYPE_ARM64, MAX_UNPACKED_BYTES, MAX_ZIP_ENTRIES,
    PE_MACHINE_AMD64, PreparedUpdatePayload, StagedArtifactKind, TargetPlatformOs, UpdateError,
    extract_zip_safely_with_limits, prepare_linux_update_in, prepare_macos_update_in,
    prepare_windows_update_in, unique_staging_token,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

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

fn write_zip(path: &Path, entries: &[(&str, &[u8], Option<u32>)]) {
    let file = File::create(path).expect("create zip file");
    let mut writer = ZipWriter::new(file);
    for (name, data, mode) in entries {
        let mut options = SimpleFileOptions::default();
        if let Some(unix_mode) = mode {
            options = options.unix_permissions(*unix_mode);
        }
        if name.ends_with('/') {
            writer
                .add_directory(*name, options)
                .expect("add zip directory");
        } else {
            writer.start_file(*name, options).expect("start zip file");
            writer.write_all(data).expect("write zip entry data");
        }
    }
    writer.finish().expect("finish zip archive");
}

#[cfg(unix)]
fn strip_zip_unix_modes(path: &Path) {
    let mut bytes = fs::read(path).expect("read zip for patching");
    let mut index = 0;
    let mut patched = 0usize;
    while index + 46 <= bytes.len() {
        if bytes[index..index + 4] == [0x50, 0x4b, 0x01, 0x02] {
            // Set version_made_by host OS to MS-DOS (0) and clear external_file_attributes
            // so `zip::ZipFile::unix_mode()` returns `None` just like a Windows-created zip.
            bytes[index + 5] = 0;
            bytes[index + 38..index + 42].copy_from_slice(&[0u8; 4]);
            patched += 1;
            index += 46;
        } else {
            index += 1;
        }
    }
    assert!(
        patched > 0,
        "expected at least one central directory header"
    );
    fs::write(path, bytes).expect("write patched zip");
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

fn make_pe(machine: u16, tag: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x90 + tag.len()];
    bytes[0..2].copy_from_slice(b"MZ");
    let pe_offset: u32 = 0x80;
    bytes[0x3C..0x40].copy_from_slice(&pe_offset.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    bytes[0x90..].copy_from_slice(tag);
    bytes
}

fn make_macho_thin64_le(cputype: u32, tag: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 32 + tag.len()];
    bytes[0..4].copy_from_slice(&0xCFFA_EDFEu32.to_be_bytes());
    bytes[4..8].copy_from_slice(&cputype.to_le_bytes());
    bytes[32..].copy_from_slice(tag);
    bytes
}

#[cfg(unix)]
#[test]
fn preexisting_symlink_in_dest_dir_blocks_zip_extraction_without_writing_outside() {
    use std::os::unix::fs::symlink;

    let tmp = TempDirGuard::new("rudis-evo-symlink-trap");
    let outside = tmp.path().join("outside");
    let dest = tmp.path().join("staging");
    fs::create_dir_all(&outside).expect("create outside dir");
    fs::create_dir_all(&dest).expect("create staging dir");

    // 1. Pre-existing directory symlink inside staging pointing outside.
    symlink(&outside, dest.join("escape")).expect("create directory symlink trap");

    let archive = tmp.path().join("payload.zip");
    write_zip(
        &archive,
        &[
            ("safe.txt", b"should-roll-back", None),
            ("escape/pwned.txt", b"escaped-content", None),
        ],
    );

    let err = extract_zip_safely_with_limits(&archive, &dest, MAX_ZIP_ENTRIES, MAX_UNPACKED_BYTES)
        .expect_err("extraction through pre-existing directory symlink must fail");
    assert!(
        matches!(err, UpdateError::InvalidArchive(ref msg) if msg.contains("symlink")),
        "expected InvalidArchive symlink error, got: {err:?}"
    );
    assert!(
        fs::read_dir(&outside)
            .expect("read outside dir")
            .next()
            .is_none(),
        "outside directory must remain completely empty"
    );
    assert!(
        !dest.join("safe.txt").exists(),
        "earlier extracted file must be rolled back on symlink error"
    );

    // 2. Pre-existing file symlink at the exact target path.
    let outside_target = outside.join("victim.txt");
    let file_dest = tmp.path().join("staging-file-link");
    fs::create_dir_all(&file_dest).expect("create file-link staging dir");
    symlink(&outside_target, file_dest.join("payload.bin")).expect("create file symlink trap");

    let file_archive = tmp.path().join("file-link.zip");
    write_zip(&file_archive, &[("payload.bin", b"overwrite", None)]);

    let err = extract_zip_safely_with_limits(
        &file_archive,
        &file_dest,
        MAX_ZIP_ENTRIES,
        MAX_UNPACKED_BYTES,
    )
    .expect_err("extraction onto pre-existing file symlink must fail");
    assert!(
        matches!(err, UpdateError::InvalidArchive(ref msg) if msg.contains("symlink")),
        "expected InvalidArchive symlink error for file symlink, got: {err:?}"
    );
    assert!(
        !outside_target.exists(),
        "symlink target outside staging must not be created"
    );

    // 3. Destination directory itself is a symlink pointing outside.
    let dest_link = tmp.path().join("staging-is-link");
    symlink(&outside, &dest_link).expect("create dest_dir symlink trap");

    let err = extract_zip_safely_with_limits(
        &file_archive,
        &dest_link,
        MAX_ZIP_ENTRIES,
        MAX_UNPACKED_BYTES,
    )
    .expect_err("extraction into symlink dest_dir must fail");
    assert!(
        matches!(err, UpdateError::InvalidArchive(ref msg) if msg.contains("symlink")),
        "expected InvalidArchive symlink error for dest_dir symlink, got: {err:?}"
    );
    assert!(
        fs::read_dir(&outside)
            .expect("read outside dir")
            .next()
            .is_none(),
        "outside directory must remain empty when dest_dir is a symlink"
    );
}

#[cfg(unix)]
#[test]
fn zip_without_unix_mode_preserves_executable_bits_on_linux_and_macos_prepare() {
    use std::os::unix::fs::PermissionsExt;
    use zip::ZipArchive;

    let tmp = TempDirGuard::new("rudis-evo-no-unix-mode");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");

    // 1. Linux payload zip with unix_mode completely stripped (Windows-built zip).
    let linux_install = tmp.path().join("linux-install");
    fs::create_dir_all(&linux_install).expect("create linux install dir");
    let current_linux_exe = linux_install.join("rudis-desktop");
    fs::write(
        &current_linux_exe,
        make_elf64_le(ELF_MACHINE_X86_64, b"old-linux-main"),
    )
    .expect("write old linux main");
    fs::write(
        linux_install.join("rudis-media-worker"),
        make_elf64_le(ELF_MACHINE_X86_64, b"old-linux-worker"),
    )
    .expect("write old linux worker");

    let linux_zip = tmp.path().join("linux-no-unix-mode.zip");
    let new_linux_main = make_elf64_le(ELF_MACHINE_X86_64, b"new-linux-main");
    let new_linux_worker = make_elf64_le(ELF_MACHINE_X86_64, b"new-linux-worker");
    write_zip(
        &linux_zip,
        &[
            ("rudis-desktop", &new_linux_main, None),
            ("rudis-media-worker", &new_linux_worker, None),
        ],
    );
    strip_zip_unix_modes(&linux_zip);

    {
        let mut archive =
            ZipArchive::new(File::open(&linux_zip).expect("open linux zip")).expect("read zip");
        for i in 0..archive.len() {
            assert!(
                archive.by_index(i).expect("entry").unix_mode().is_none(),
                "test zip entry must have no unix_mode"
            );
        }
    }

    prepare_linux_update_in(
        &linux_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::LinuxX86_64,
        &current_linux_exe,
        &cache_dir,
    )
    .expect("linux prepare from zip without unix_mode must succeed");

    let main_mode = fs::metadata(&current_linux_exe)
        .expect("linux main metadata")
        .permissions()
        .mode();
    let worker_mode = fs::metadata(linux_install.join("rudis-media-worker"))
        .expect("linux worker metadata")
        .permissions()
        .mode();
    assert_ne!(
        main_mode & 0o111,
        0,
        "linux rudis-desktop must be executable (mode={main_mode:#o})"
    );
    assert_ne!(
        worker_mode & 0o111,
        0,
        "linux rudis-media-worker must be executable (mode={worker_mode:#o})"
    );

    // 2. macOS .app bundle zip with unix_mode completely stripped (Windows-built zip).
    let macos_apps = tmp.path().join("Applications");
    let current_app = macos_apps.join("Rudis.app");
    let current_macos_dir = current_app.join("Contents").join("MacOS");
    fs::create_dir_all(&current_macos_dir).expect("create current Rudis.app");
    fs::write(current_app.join("Contents").join("Info.plist"), b"<plist/>")
        .expect("write current Info.plist");
    let current_macos_exe = current_macos_dir.join("Rudis");
    fs::write(
        &current_macos_exe,
        make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"old-macos-main"),
    )
    .expect("write old macos main");

    let macos_zip = tmp.path().join("macos-no-unix-mode.zip");
    let new_macos_main = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"new-macos-main");
    let new_macos_worker = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"new-macos-worker");
    write_zip(
        &macos_zip,
        &[
            ("Rudis.app/Contents/Info.plist", b"<plist/>", None),
            ("Rudis.app/Contents/MacOS/Rudis", &new_macos_main, None),
            (
                "Rudis.app/Contents/MacOS/rudis-media-worker",
                &new_macos_worker,
                None,
            ),
        ],
    );
    strip_zip_unix_modes(&macos_zip);

    let prepared = prepare_macos_update_in(
        &macos_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::MacOsAarch64,
        &current_macos_exe,
        &cache_dir,
    )
    .expect("macos prepare from zip without unix_mode must succeed");

    let PreparedUpdatePayload::MacOsApp {
        helper_exe,
        new_app,
        ..
    } = prepared.payload
    else {
        panic!("expected MacOsApp payload");
    };

    let helper_mode = fs::metadata(&helper_exe)
        .expect("macos helper metadata")
        .permissions()
        .mode();
    let macos_worker_mode = fs::metadata(
        new_app
            .join("Contents")
            .join("MacOS")
            .join("rudis-media-worker"),
    )
    .expect("macos worker metadata")
    .permissions()
    .mode();
    assert_ne!(
        helper_mode & 0o111,
        0,
        "macOS Rudis helper binary must be executable (mode={helper_mode:#o})"
    );
    assert_ne!(
        macos_worker_mode & 0o111,
        0,
        "macOS rudis-media-worker must be executable (mode={macos_worker_mode:#o})"
    );
}

#[test]
fn case_insensitive_duplicate_zip_entries_rejected_on_all_platforms() {
    let tmp = TempDirGuard::new("rudis-evo-case-collision");
    let dest = tmp.path().join("dest");
    let archive = tmp.path().join("case-collision.zip");

    write_zip(
        &archive,
        &[
            ("bin/Rudis.exe", b"legit-or-first", None),
            ("bin/rudis.exe", b"shadowed-second", None),
        ],
    );

    let err = extract_zip_safely_with_limits(&archive, &dest, MAX_ZIP_ENTRIES, MAX_UNPACKED_BYTES)
        .expect_err("case-insensitive duplicate zip entries must be rejected");
    assert!(
        matches!(err, UpdateError::InvalidArchive(ref msg) if msg.contains("duplicate")),
        "expected InvalidArchive duplicate error, got: {err:?}"
    );
    assert!(
        !dest.exists(),
        "staging directory created during failed extraction must be rolled back"
    );

    // Also verify directory-segment case collision (`Bin/a.txt` vs `bin/A.TXT`).
    let archive_nested = tmp.path().join("nested-case-collision.zip");
    write_zip(
        &archive_nested,
        &[
            ("Bin/App.dll", b"first", None),
            ("bin/app.DLL", b"second", None),
        ],
    );
    let err =
        extract_zip_safely_with_limits(&archive_nested, &dest, MAX_ZIP_ENTRIES, MAX_UNPACKED_BYTES)
            .expect_err("nested case-insensitive collision must be rejected");
    assert!(
        matches!(err, UpdateError::InvalidArchive(ref msg) if msg.contains("duplicate")),
        "expected InvalidArchive duplicate error for nested collision, got: {err:?}"
    );
    assert!(
        !dest.exists(),
        "staging directory must not remain after nested case-collision failure"
    );
}

#[test]
fn prepare_updates_recover_from_corrupted_payload_and_leftover_staging_across_os_targets() {
    let tmp = TempDirGuard::new("rudis-evo-rerun-rollback");
    let cache_dir = tmp.path().join("cache");
    let updates_dir = cache_dir.join("updates");
    fs::create_dir_all(&updates_dir).expect("create updates dir");

    // --- 1. Linux: bad ELF fails & preserves originals; re-run with valid ELF succeeds ---
    let linux_install = tmp.path().join("linux-install");
    fs::create_dir_all(&linux_install).expect("create linux install dir");
    let old_linux_main = make_elf64_le(ELF_MACHINE_X86_64, b"old-main");
    let old_linux_worker = make_elf64_le(ELF_MACHINE_X86_64, b"old-worker");
    let linux_exe = linux_install.join("rudis-desktop");
    let linux_worker = linux_install.join("rudis-media-worker");
    fs::write(&linux_exe, &old_linux_main).expect("write old linux main");
    fs::write(&linux_worker, &old_linux_worker).expect("write old linux worker");

    let bad_linux_zip = tmp.path().join("bad-linux.zip");
    write_zip(
        &bad_linux_zip,
        &[
            ("rudis-desktop", b"NOT-AN-ELF-HEADER", None),
            ("rudis-media-worker", b"NOT-AN-ELF-WORKER", None),
        ],
    );
    let err = prepare_linux_update_in(
        &bad_linux_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::LinuxX86_64,
        &linux_exe,
        &cache_dir,
    )
    .expect_err("corrupted ELF payload must fail");
    assert!(
        matches!(err, UpdateError::InvalidBinary(_)),
        "expected InvalidBinary for bad ELF, got: {err:?}"
    );
    assert_eq!(
        fs::read(&linux_exe).expect("read original linux main"),
        old_linux_main
    );
    assert_eq!(
        fs::read(&linux_worker).expect("read original linux worker"),
        old_linux_worker
    );
    assert!(
        fs::read_dir(&updates_dir)
            .expect("read updates dir")
            .next()
            .is_none(),
        "failed linux prepare must not leave stage-* directories behind"
    );

    let good_linux_main = make_elf64_le(ELF_MACHINE_X86_64, b"new-main");
    let good_linux_worker = make_elf64_le(ELF_MACHINE_X86_64, b"new-worker");
    let good_linux_zip = tmp.path().join("good-linux.zip");
    write_zip(
        &good_linux_zip,
        &[
            ("rudis-desktop", &good_linux_main, None),
            ("rudis-media-worker", &good_linux_worker, None),
        ],
    );
    prepare_linux_update_in(
        &good_linux_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::LinuxX86_64,
        &linux_exe,
        &cache_dir,
    )
    .expect("second linux prepare with valid payload must succeed");
    assert_eq!(
        fs::read(&linux_exe).expect("read updated linux main"),
        good_linux_main
    );
    assert_eq!(
        fs::read(&linux_worker).expect("read updated linux worker"),
        good_linux_worker
    );

    // --- 2. Windows: bad PE cleans stage_dir; re-run with valid PE succeeds ---
    let win_install = tmp.path().join("win-install");
    fs::create_dir_all(&win_install).expect("create win install dir");
    let win_exe = win_install.join("rudis-desktop.exe");
    fs::write(&win_exe, make_pe(PE_MACHINE_AMD64, b"old-win")).expect("write old win exe");

    let bad_win_zip = tmp.path().join("bad-win.zip");
    write_zip(
        &bad_win_zip,
        &[
            ("rudis-desktop.exe", b"BROKEN-PE", None),
            ("rudis-media-worker.exe", b"BROKEN-PE", None),
        ],
    );
    let err = prepare_windows_update_in(
        &bad_win_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::WindowsX86_64,
        &win_exe,
        &cache_dir,
    )
    .expect_err("corrupted PE payload must fail");
    assert!(
        matches!(err, UpdateError::InvalidBinary(_)),
        "expected InvalidBinary for bad PE, got: {err:?}"
    );
    assert!(
        fs::read_dir(&updates_dir)
            .expect("read updates dir")
            .next()
            .is_none(),
        "failed windows prepare must clean up stage-* directory"
    );

    let good_win_main = make_pe(PE_MACHINE_AMD64, b"new-win-main");
    let good_win_worker = make_pe(PE_MACHINE_AMD64, b"new-win-worker");
    let good_win_zip = tmp.path().join("good-win.zip");
    write_zip(
        &good_win_zip,
        &[
            ("rudis-desktop.exe", &good_win_main, None),
            ("rudis-media-worker.exe", &good_win_worker, None),
        ],
    );
    let win_prepared = prepare_windows_update_in(
        &good_win_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::WindowsX86_64,
        &win_exe,
        &cache_dir,
    )
    .expect("windows prepare re-run with valid PE must succeed");
    let PreparedUpdatePayload::Windows {
        helper_exe,
        stage_dir,
        ..
    } = win_prepared.payload
    else {
        panic!("expected Windows payload");
    };
    assert_eq!(
        fs::read(&helper_exe).expect("read staged windows helper"),
        good_win_main
    );
    assert_eq!(
        fs::read(stage_dir.join("rudis-media-worker.exe")).expect("read staged windows worker"),
        good_win_worker
    );
    let _ = fs::remove_dir_all(&stage_dir);

    // --- 3. macOS .app: pre-existing incomplete .Rudis.app.new.<pid> + bad Mach-O rolls back cleanly; re-run succeeds ---
    let macos_parent = tmp.path().join("Applications");
    let current_app = macos_parent.join("Rudis.app");
    let current_macos_dir = current_app.join("Contents").join("MacOS");
    fs::create_dir_all(&current_macos_dir).expect("create current Rudis.app");
    fs::write(
        current_app.join("Contents").join("Info.plist"),
        b"<plist>old</plist>",
    )
    .expect("write old plist");
    let old_macos_main = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"old-macos");
    let current_macos_exe = current_macos_dir.join("Rudis");
    fs::write(&current_macos_exe, &old_macos_main).expect("write old macos exe");

    // Simulate leftover partial staging from an interrupted earlier attempt.
    let stale_new_app = macos_parent.join(format!(".Rudis.app.new.{}", std::process::id()));
    fs::create_dir_all(&stale_new_app).expect("create leftover .Rudis.app.new.<pid>");
    fs::write(stale_new_app.join("partial.tmp"), b"incomplete").expect("write stale partial file");

    let bad_macos_zip = tmp.path().join("bad-macos.zip");
    write_zip(
        &bad_macos_zip,
        &[
            ("Rudis.app/Contents/Info.plist", b"<plist>bad</plist>", None),
            ("Rudis.app/Contents/MacOS/Rudis", b"NOT-MACHO", None),
            (
                "Rudis.app/Contents/MacOS/rudis-media-worker",
                b"NOT-MACHO",
                None,
            ),
        ],
    );
    let err = prepare_macos_update_in(
        &bad_macos_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::MacOsAarch64,
        &current_macos_exe,
        &cache_dir,
    )
    .expect_err("corrupted Mach-O payload must fail");
    assert!(
        matches!(err, UpdateError::InvalidBinary(_)),
        "expected InvalidBinary for bad Mach-O, got: {err:?}"
    );
    assert!(
        !stale_new_app.exists(),
        "failed macOS prepare must clean up leftover .Rudis.app.new.<pid>"
    );
    assert_eq!(
        fs::read(&current_macos_exe).expect("read original macOS exe"),
        old_macos_main
    );

    // Re-run over another leftover partial staging dir with a valid Mach-O bundle.
    fs::create_dir_all(&stale_new_app).expect("recreate leftover .Rudis.app.new.<pid>");
    fs::write(stale_new_app.join("stale.txt"), b"leftover").expect("write leftover marker");

    let good_macos_main = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"new-macos-main");
    let good_macos_worker = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64, b"new-macos-worker");
    let good_macos_zip = tmp.path().join("good-macos.zip");
    write_zip(
        &good_macos_zip,
        &[
            ("Rudis.app/Contents/Info.plist", b"<plist>new</plist>", None),
            ("Rudis.app/Contents/MacOS/Rudis", &good_macos_main, None),
            (
                "Rudis.app/Contents/MacOS/rudis-media-worker",
                &good_macos_worker,
                None,
            ),
        ],
    );
    let macos_prepared = prepare_macos_update_in(
        &good_macos_zip,
        StagedArtifactKind::ZipArchive,
        "0.2.0",
        TargetPlatformOs::MacOsAarch64,
        &current_macos_exe,
        &cache_dir,
    )
    .expect("macOS prepare re-run over leftover staging must succeed");
    let PreparedUpdatePayload::MacOsApp {
        helper_exe,
        new_app,
        ..
    } = macos_prepared.payload
    else {
        panic!("expected MacOsApp payload");
    };
    assert!(
        !new_app.join("stale.txt").exists(),
        "stale leftover file must be replaced by fresh bundle"
    );
    assert_eq!(
        fs::read(&helper_exe).expect("read new macOS helper"),
        good_macos_main
    );
    assert_eq!(
        fs::read(
            new_app
                .join("Contents")
                .join("MacOS")
                .join("rudis-media-worker")
        )
        .expect("read new macOS worker"),
        good_macos_worker
    );
}
