#[cfg(any(unix, windows))]
use rudis_platform::spawn_detached_with_stdin;
use rudis_platform::updater::{
    ELF_MACHINE_AARCH64, ELF_MACHINE_X86_64, MACHO_CPU_TYPE_ARM64, MACHO_CPU_TYPE_X86_64,
    PE_MACHINE_AMD64, PE_MACHINE_ARM64, PE_MACHINE_I386, StagedArtifactKind, TargetPlatformOs,
    UpdateError, UpdateTargetAccess, check_install_target_for_dir, cleanup_stale_staging_in,
    extract_zip_safely, extract_zip_safely_with_limits, is_within_updates_cache,
    take_last_update_error_in, unique_staging_token, validate_elf_header, validate_macho_header,
    validate_pe_header, validate_staged_payload, write_last_update_error_in,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(unix, windows))]
use std::process::{Command, Stdio};
#[cfg(any(unix, windows))]
use std::time::{Duration, Instant};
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

fn patch_first_cd_unix_mode(path: &Path, unix_mode: u16) {
    let mut bytes = fs::read(path).expect("read zip for patching");
    let cd_pos = bytes
        .windows(4)
        .position(|window| window == [0x50, 0x4b, 0x01, 0x02])
        .expect("central directory header present");
    // In ZIP Central Directory header: version_made_by high byte is at +5 (3 = Unix),
    // external_file_attributes high 16 bits (Unix mode) are at +40..+42.
    bytes[cd_pos + 5] = 3;
    bytes[cd_pos + 40..cd_pos + 42].copy_from_slice(&unix_mode.to_le_bytes());
    fs::write(path, bytes).expect("write patched zip");
}

fn make_elf64_le(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 64];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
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

fn make_macho_fat32_be(cputypes: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + cputypes.len() * 20);
    bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    bytes.extend_from_slice(&(cputypes.len() as u32).to_be_bytes());
    for &cputype in cputypes {
        bytes.extend_from_slice(&cputype.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
    }
    bytes
}

fn make_macho_fat64_be(cputypes: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + cputypes.len() * 32);
    bytes.extend_from_slice(&0xCAFE_BABFu32.to_be_bytes());
    bytes.extend_from_slice(&(cputypes.len() as u32).to_be_bytes());
    for &cputype in cputypes {
        bytes.extend_from_slice(&cputype.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 28]);
    }
    bytes
}

#[cfg(any(unix, windows))]
#[test]
#[ignore]
fn detached_stdin_eof_helper() {
    use std::io::{BufRead, Read};

    let Some(ready_path) = std::env::var_os("RUDIS_TEST_UPDATER_DETACHED_READY_PATH") else {
        return;
    };
    let Some(out_path) = std::env::var_os("RUDIS_TEST_UPDATER_DETACHED_OUT_PATH") else {
        return;
    };
    let ready_path = PathBuf::from(ready_path);
    let out_path = PathBuf::from(out_path);

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read marker line from detached child stdin");

    let ready_tmp = ready_path.with_extension("txt.tmp");
    fs::write(&ready_tmp, b"ready").expect("write ready tmp file");
    fs::rename(&ready_tmp, &ready_path).expect("publish ready file");

    let mut rest = String::new();
    reader
        .read_to_string(&mut rest)
        .expect("read detached child stdin until EOF");

    let out_tmp = out_path.with_extension("txt.tmp");
    fs::write(&out_tmp, format!("{first_line}{rest}")).expect("write out tmp file");
    fs::rename(&out_tmp, &out_path).expect("publish out file");
}

#[cfg(any(unix, windows))]
#[test]
fn spawn_detached_with_stdin_receives_pipe_eof() {
    let tmp = TempDirGuard::new("rudis-detached-eof");
    let ready_file = tmp.path().join("ready.txt");
    let out_file = tmp.path().join("out.txt");
    let out_tmp_file = tmp.path().join("out.txt.tmp");
    let (read_end, mut write_end) = std::io::pipe().expect("create anonymous pipe");

    let mut command = Command::new(std::env::current_exe().expect("current_exe"));
    command
        .args([
            "--exact",
            "updater_extract::detached_stdin_eof_helper",
            "--ignored",
        ])
        .env("RUDIS_TEST_UPDATER_DETACHED_READY_PATH", &ready_file)
        .env("RUDIS_TEST_UPDATER_DETACHED_OUT_PATH", &out_file);

    let pid =
        spawn_detached_with_stdin(&mut command, Stdio::from(read_end)).expect("spawn detached");
    assert_ne!(pid, 0);

    write_end
        .write_all(b"done\n")
        .expect("write marker to detached child stdin");
    write_end.flush().expect("flush pipe write end");

    let ready_deadline = Instant::now() + Duration::from_secs(20);
    while !ready_file.exists() && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        ready_file.exists(),
        "detached child did not signal readiness after reading stdin marker"
    );

    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !out_file.exists(),
        "detached child should keep waiting until stdin pipe reaches EOF"
    );

    // Closing the write end delivers EOF to the detached child's stdin.
    drop(write_end);

    let out_deadline = Instant::now() + Duration::from_secs(20);
    while !out_file.exists() && Instant::now() < out_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        out_file.exists(),
        "detached child did not finish after stdin EOF (tmp exists: {})",
        out_tmp_file.exists()
    );
    assert_eq!(
        fs::read_to_string(&out_file)
            .expect("marker written after EOF")
            .trim(),
        "done"
    );
}

#[test]
fn extract_zip_safely_valid_root_and_single_top_dir() {
    let tmp = TempDirGuard::new("rudis-zip-valid");
    let zip_root = tmp.path().join("root.zip");
    write_zip(
        &zip_root,
        &[
            ("rudis-desktop", b"desktop-bin", Some(0o100755)),
            ("sub/", b"", Some(0o040755)),
            ("sub/data.txt", b"hello-world", Some(0o100644)),
        ],
    );

    let dest_root = tmp.path().join("out-root");
    let extracted = extract_zip_safely(&zip_root, &dest_root).expect("extract root zip");
    assert_eq!(extracted.len(), 2);
    assert_eq!(
        fs::read(dest_root.join("rudis-desktop")).expect("read main"),
        b"desktop-bin"
    );
    assert_eq!(
        fs::read(dest_root.join("sub/data.txt")).expect("read sub"),
        b"hello-world"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dest_root.join("rudis-desktop"))
            .expect("stat main")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    let zip_nested = tmp.path().join("nested.zip");
    write_zip(
        &zip_nested,
        &[
            ("release-v1/", b"", Some(0o040755)),
            (
                "release-v1/rudis-desktop",
                &make_elf64_le(ELF_MACHINE_X86_64),
                Some(0o100755),
            ),
            (
                "release-v1/rudis-media-worker",
                &make_elf64_le(ELF_MACHINE_X86_64),
                Some(0o100755),
            ),
        ],
    );

    let dest_nested = tmp.path().join("out-nested");
    extract_zip_safely(&zip_nested, &dest_nested).expect("extract nested zip");
    let staged = validate_staged_payload(&dest_nested, TargetPlatformOs::LinuxX86_64)
        .expect("validate nested linux payload");
    assert_eq!(
        staged.main_binary,
        dest_nested.join("release-v1/rudis-desktop")
    );
    assert_eq!(
        staged.media_worker,
        dest_nested.join("release-v1/rudis-media-worker")
    );
    assert!(staged.app_bundle.is_none());
}

#[test]
fn extract_zip_safely_rejects_traversal_backslash_and_colon() {
    let tmp = TempDirGuard::new("rudis-zip-traversal");
    let outside_marker = tmp.path().join("evil");

    for (case_name, entry_name) in [
        ("traversal", "../evil"),
        ("backslash", r"a\b"),
        ("colon", "C:foo"),
    ] {
        let zip_path = tmp.path().join(format!("{case_name}.zip"));
        write_zip(&zip_path, &[(entry_name, b"bad", Some(0o100644))]);
        let dest = tmp.path().join(format!("out-{case_name}"));
        let error = extract_zip_safely(&zip_path, &dest).unwrap_err();
        assert!(
            matches!(error, UpdateError::InvalidArchive(_)),
            "expected InvalidArchive for {case_name}, got {error:?}"
        );
        assert!(!outside_marker.exists());
    }
}

#[test]
fn extract_zip_safely_rejects_duplicate_paths() {
    let tmp = TempDirGuard::new("rudis-zip-dup");

    let normalized_dup = tmp.path().join("normalized-dup.zip");
    write_zip(
        &normalized_dup,
        &[
            ("rudis-desktop", b"good", Some(0o100755)),
            ("./rudis-desktop", b"evil", Some(0o100755)),
        ],
    );
    let err = extract_zip_safely(&normalized_dup, &tmp.path().join("out-normalized")).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));

    let case_dup = tmp.path().join("case-dup.zip");
    write_zip(
        &case_dup,
        &[
            ("Sub/File.bin", b"one", Some(0o100644)),
            ("sub/file.bin", b"two", Some(0o100644)),
        ],
    );
    let err = extract_zip_safely(&case_dup, &tmp.path().join("out-case")).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));
}

#[test]
fn extract_zip_safely_rejects_symlink_and_fifo_modes() {
    let tmp = TempDirGuard::new("rudis-zip-special");

    let symlink_zip = tmp.path().join("symlink.zip");
    write_zip(&symlink_zip, &[("link", b"/etc/passwd", Some(0o777))]);
    patch_first_cd_unix_mode(&symlink_zip, 0o120777);
    let err = extract_zip_safely(&symlink_zip, &tmp.path().join("out-symlink")).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));

    let fifo_zip = tmp.path().join("fifo.zip");
    write_zip(&fifo_zip, &[("pipe", b"", Some(0o644))]);
    patch_first_cd_unix_mode(&fifo_zip, 0o010644);
    let err = extract_zip_safely(&fifo_zip, &tmp.path().join("out-fifo")).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));
}

#[test]
fn extract_zip_safely_enforces_entry_and_size_limits() {
    let tmp = TempDirGuard::new("rudis-zip-limits");

    let many_zip = tmp.path().join("many.zip");
    write_zip(
        &many_zip,
        &[
            ("a.txt", b"1", Some(0o100644)),
            ("b.txt", b"2", Some(0o100644)),
            ("c.txt", b"3", Some(0o100644)),
        ],
    );
    let err = extract_zip_safely_with_limits(&many_zip, &tmp.path().join("out-many"), 2, 1024)
        .unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));

    let large_zip = tmp.path().join("large.zip");
    let payload = vec![b'A'; 512];
    write_zip(&large_zip, &[("big.bin", &payload, Some(0o100644))]);
    let dest_large = tmp.path().join("out-large");
    let err = extract_zip_safely_with_limits(&large_zip, &dest_large, 10, 256).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));
    assert!(!dest_large.join("big.bin").exists());
}

#[test]
fn validate_binary_headers_elf_pe_macho_and_wow64() {
    // ELF
    let elf_x64 = make_elf64_le(ELF_MACHINE_X86_64);
    let elf_arm64 = make_elf64_le(ELF_MACHINE_AARCH64);
    assert!(validate_elf_header(&elf_x64, ELF_MACHINE_X86_64).is_ok());
    assert!(validate_elf_header(&elf_arm64, ELF_MACHINE_AARCH64).is_ok());
    assert!(matches!(
        validate_elf_header(&elf_arm64, ELF_MACHINE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_elf_header(b"not-an-elf", ELF_MACHINE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // PE including WOW64 rules
    let pe_i386 = make_pe(PE_MACHINE_I386);
    let pe_x64 = make_pe(PE_MACHINE_AMD64);
    let pe_arm64 = make_pe(PE_MACHINE_ARM64);
    let x64_installer_allowed =
        TargetPlatformOs::WindowsX86_64.allowed_pe_machines(StagedArtifactKind::WindowsInstaller);
    let x64_zip_allowed =
        TargetPlatformOs::WindowsX86_64.allowed_pe_machines(StagedArtifactKind::ZipArchive);
    assert!(validate_pe_header(&pe_i386, x64_installer_allowed).is_ok());
    assert!(validate_pe_header(&pe_x64, x64_installer_allowed).is_ok());
    assert!(matches!(
        validate_pe_header(&pe_i386, x64_zip_allowed),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(validate_pe_header(&pe_x64, x64_zip_allowed).is_ok());
    assert!(
        validate_pe_header(
            &pe_arm64,
            TargetPlatformOs::WindowsAarch64.allowed_pe_machines(StagedArtifactKind::ZipArchive),
        )
        .is_ok()
    );
    assert!(matches!(
        validate_pe_header(b"MZshort", x64_zip_allowed),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Mach-O thin and Universal FAT (32-bit and 64-bit)
    let macho_arm64 = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64);
    let macho_x64 = make_macho_thin64_le(MACHO_CPU_TYPE_X86_64);
    let macho_fat32 = make_macho_fat32_be(&[MACHO_CPU_TYPE_X86_64, MACHO_CPU_TYPE_ARM64]);
    let macho_fat64 = make_macho_fat64_be(&[MACHO_CPU_TYPE_ARM64]);
    assert!(validate_macho_header(&macho_arm64, MACHO_CPU_TYPE_ARM64).is_ok());
    assert!(matches!(
        validate_macho_header(&macho_x64, MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(validate_macho_header(&macho_fat32, MACHO_CPU_TYPE_ARM64).is_ok());
    assert!(validate_macho_header(&macho_fat32, MACHO_CPU_TYPE_X86_64).is_ok());
    assert!(validate_macho_header(&macho_fat64, MACHO_CPU_TYPE_ARM64).is_ok());
    assert!(matches!(
        validate_macho_header(&macho_fat64, MACHO_CPU_TYPE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Reject payload missing rudis-media-worker
    let tmp = TempDirGuard::new("rudis-missing-worker");
    fs::write(tmp.path().join("rudis-desktop"), &elf_x64).expect("write main only");
    let err = validate_staged_payload(tmp.path(), TargetPlatformOs::LinuxX86_64).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidBinary(_)));

    // Valid macOS .app bundle payload
    let mac_tmp = TempDirGuard::new("rudis-macos-app");
    let contents = mac_tmp.path().join("Rudis.app/Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir).expect("create app bundle");
    fs::write(contents.join("Info.plist"), b"<plist/>").expect("write plist");
    fs::write(macos_dir.join("Rudis"), &macho_fat32).expect("write main");
    fs::write(macos_dir.join("rudis-media-worker"), &macho_arm64).expect("write worker");
    let staged = validate_staged_payload(mac_tmp.path(), TargetPlatformOs::MacOsAarch64)
        .expect("validate macos app");
    assert_eq!(staged.app_bundle, Some(mac_tmp.path().join("Rudis.app")));
}

#[test]
fn probe_file_access_last_error_and_stale_staging_cleanup() {
    let tmp = TempDirGuard::new("rudis-updater-utils");

    // 1. Probe-file access check
    assert_eq!(
        check_install_target_for_dir(tmp.path()),
        UpdateTargetAccess::Writable
    );
    let missing_dir = tmp.path().join("does-not-exist");
    assert!(matches!(
        check_install_target_for_dir(&missing_dir),
        UpdateTargetAccess::Unsupported { .. }
    ));

    // 2. Last update error write + one-shot take
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");
    assert_eq!(take_last_update_error_in(&state_dir), None);
    write_last_update_error_in(&state_dir, "rollback failed: disk full")
        .expect("write last update error");
    assert_eq!(
        take_last_update_error_in(&state_dir),
        Some("rollback failed: disk full".to_string())
    );
    assert_eq!(take_last_update_error_in(&state_dir), None);

    // 3. Stale staging cleanup
    let cache_dir = tmp.path().join("cache");
    let updates_dir = cache_dir.join("updates");
    let install_dir = tmp.path().join("install");
    fs::create_dir_all(updates_dir.join("run-123")).expect("create run dir");
    fs::create_dir_all(updates_dir.join("stage-456")).expect("create stage dir");
    fs::create_dir_all(updates_dir.join("keep-dir")).expect("create keep dir");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::write(install_dir.join(".rudis-desktop.bak.1234"), b"old").expect("write rudis bak");
    fs::create_dir_all(install_dir.join(".Rudis.app.bak.5678")).expect("create app bak dir");
    fs::write(
        install_dir.join(".Rudis.app.bak.5678/marker"),
        b"old-bundle",
    )
    .expect("write app bak marker");
    fs::write(install_dir.join("rudis-desktop"), b"cur").expect("write cur");
    fs::write(install_dir.join("archive.bak.2025"), b"user-file").expect("write foreign bak file");
    fs::create_dir_all(install_dir.join("App.bak.old")).expect("create foreign bak dir");
    fs::write(install_dir.join("App.bak.old/keep.txt"), b"user-dir")
        .expect("write foreign bak dir file");
    fs::write(install_dir.join(".rudis-desktop.bak.old"), b"non-pid").expect("write non-pid bak");
    fs::write(install_dir.join(".rudis-desktop.bak."), b"empty-pid").expect("write empty-pid bak");

    #[cfg(unix)]
    let external_target = {
        let target = tmp.path().join("external-target");
        fs::create_dir_all(&target).expect("create external target");
        fs::write(target.join("precious.txt"), b"keep").expect("write precious file");
        std::os::unix::fs::symlink(&target, updates_dir.join("stage-symlink"))
            .expect("create stage symlink");
        target
    };

    cleanup_stale_staging_in(&cache_dir, Some(&install_dir));
    assert!(!updates_dir.join("run-123").exists());
    assert!(!updates_dir.join("stage-456").exists());
    assert!(updates_dir.join("keep-dir").exists());
    assert!(!install_dir.join(".rudis-desktop.bak.1234").exists());
    assert!(!install_dir.join(".Rudis.app.bak.5678").exists());
    assert!(install_dir.join("rudis-desktop").exists());
    assert!(install_dir.join("archive.bak.2025").exists());
    assert!(install_dir.join("App.bak.old/keep.txt").exists());
    assert!(install_dir.join(".rudis-desktop.bak.old").exists());
    assert!(install_dir.join(".rudis-desktop.bak.").exists());

    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(updates_dir.join("stage-symlink")).is_err());
        assert!(external_target.join("precious.txt").exists());
    }

    // 4. is_within_updates_cache traversal & symlink guards
    let valid_stage = updates_dir.join("stage-valid");
    fs::create_dir_all(&valid_stage).expect("create valid stage");
    assert!(is_within_updates_cache(&cache_dir, &valid_stage));
    assert!(!is_within_updates_cache(&cache_dir, &updates_dir));
    assert!(!is_within_updates_cache(&cache_dir, &install_dir));
    assert!(!is_within_updates_cache(
        &cache_dir,
        &updates_dir.join("stage-valid/../../install")
    ));

    #[cfg(unix)]
    {
        let symlink_path = updates_dir.join("stage-link");
        std::os::unix::fs::symlink(&install_dir, &symlink_path).expect("create symlink");
        assert!(!is_within_updates_cache(&cache_dir, &symlink_path));
        assert!(!is_within_updates_cache(
            &cache_dir,
            &symlink_path.join("child")
        ));
    }
}

#[cfg(unix)]
#[test]
fn validate_staged_payload_rejects_symlinks() {
    let tmp = TempDirGuard::new("rudis-payload-symlinks");
    let elf_x64 = make_elf64_le(ELF_MACHINE_X86_64);
    let macho_arm64 = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64);

    // 1. Symlinked top-level directory in flat payload
    let real_flat = tmp.path().join("real-flat");
    fs::create_dir_all(&real_flat).expect("create real flat dir");
    fs::write(real_flat.join("rudis-desktop"), &elf_x64).expect("write main");
    fs::write(real_flat.join("rudis-media-worker"), &elf_x64).expect("write worker");
    let linked_flat_stage = tmp.path().join("stage-flat-dir-link");
    fs::create_dir_all(&linked_flat_stage).expect("create flat link stage");
    std::os::unix::fs::symlink(&real_flat, linked_flat_stage.join("release-v1"))
        .expect("symlink top-level dir");
    assert!(matches!(
        validate_staged_payload(&linked_flat_stage, TargetPlatformOs::LinuxX86_64),
        Err(UpdateError::InvalidArchive(_))
    ));

    // 2. Symlinked main binary
    let linked_bin_stage = tmp.path().join("stage-bin-link");
    fs::create_dir_all(&linked_bin_stage).expect("create bin link stage");
    std::os::unix::fs::symlink(
        real_flat.join("rudis-desktop"),
        linked_bin_stage.join("rudis-desktop"),
    )
    .expect("symlink main binary");
    fs::write(linked_bin_stage.join("rudis-media-worker"), &elf_x64).expect("write worker");
    assert!(validate_staged_payload(&linked_bin_stage, TargetPlatformOs::LinuxX86_64).is_err());

    // 3. Symlinked macOS .app bundle
    let real_app = tmp.path().join("real-app/Rudis.app");
    let real_macos = real_app.join("Contents/MacOS");
    fs::create_dir_all(&real_macos).expect("create real app");
    fs::write(real_app.join("Contents/Info.plist"), b"<plist/>").expect("write plist");
    fs::write(real_macos.join("Rudis"), &macho_arm64).expect("write main");
    fs::write(real_macos.join("rudis-media-worker"), &macho_arm64).expect("write worker");
    let linked_app_stage = tmp.path().join("stage-app-link");
    fs::create_dir_all(&linked_app_stage).expect("create app link stage");
    std::os::unix::fs::symlink(&real_app, linked_app_stage.join("Rudis.app"))
        .expect("symlink app bundle");
    assert!(matches!(
        validate_staged_payload(&linked_app_stage, TargetPlatformOs::MacOsAarch64),
        Err(UpdateError::InvalidArchive(_))
    ));

    // 4. Symlinked Contents/Info.plist inside real .app bundle
    let plist_link_stage = tmp.path().join("stage-plist-link");
    let plist_macos = plist_link_stage.join("Rudis.app/Contents/MacOS");
    fs::create_dir_all(&plist_macos).expect("create plist link stage");
    std::os::unix::fs::symlink(
        real_app.join("Contents/Info.plist"),
        plist_link_stage.join("Rudis.app/Contents/Info.plist"),
    )
    .expect("symlink Info.plist");
    fs::write(plist_macos.join("Rudis"), &macho_arm64).expect("write main");
    fs::write(plist_macos.join("rudis-media-worker"), &macho_arm64).expect("write worker");
    assert!(matches!(
        validate_staged_payload(&plist_link_stage, TargetPlatformOs::MacOsAarch64),
        Err(UpdateError::InvalidArchive(_))
    ));
}
