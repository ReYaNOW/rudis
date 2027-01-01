use rudis_platform::updater::{
    ELF_MACHINE_AARCH64, ELF_MACHINE_X86_64, MACHO_CPU_TYPE_ARM64, MACHO_CPU_TYPE_X86_64,
    PE_MACHINE_AMD64, PE_MACHINE_ARM64, PE_MACHINE_I386, PreparedUpdatePayload, StagedArtifactKind,
    TargetPlatformOs, UpdateError, cleanup_stale_staging_in, extract_zip_safely,
    extract_zip_safely_with_limits, is_within_updates_cache, prepare_linux_update_in,
    prepare_macos_update_in, prepare_windows_update_in, unique_staging_token,
    validate_apply_update_paths, validate_elf_header, validate_macho_header, validate_pe_header,
    validate_staged_payload,
};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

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

fn write_zip_with_method(
    path: &Path,
    entries: &[(&str, &[u8], Option<u32>)],
    method: CompressionMethod,
) {
    let file = File::create(path).expect("create zip file");
    let mut writer = ZipWriter::new(file);
    for (name, data, mode) in entries {
        let mut options = SimpleFileOptions::default().compression_method(method);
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

fn dir_has_no_files(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().next().is_none()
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

#[test]
fn zip_slip_and_path_traversal_all_variants_rejected() {
    let tmp = TempDirGuard::new("rudis-zip-slip-real");

    let cases = [
        ("parent", "../evil.txt"),
        ("nested-parent", "sub/../../evil.txt"),
        ("unix-abs", "/abs/evil.txt"),
        ("win-drive", r"C:\evil.txt"),
        ("win-backslash-parent", r"dir\..\evil.txt"),
    ];

    for (label, entry_name) in cases {
        let sandbox = tmp.path().join(format!("sandbox-{label}"));
        let dest = sandbox.join("dest");
        fs::create_dir_all(&sandbox).expect("create sandbox dir");

        let zip_path = sandbox.join(format!("{label}.zip"));
        write_zip_with_method(
            &zip_path,
            &[(entry_name, b"malicious-payload", Some(0o100644))],
            CompressionMethod::Deflated,
        );

        let err = extract_zip_safely(&zip_path, &dest).unwrap_err();
        assert!(
            matches!(err, UpdateError::InvalidArchive(_)),
            "expected InvalidArchive for {label} ({entry_name}), got {err:?}"
        );
        assert!(
            !sandbox.join("evil.txt").exists(),
            "file escaped to sandbox parent for {label}"
        );
        assert!(
            !tmp.path().join("evil.txt").exists(),
            "file escaped to temp root for {label}"
        );
        assert!(
            !dest.join("evil.txt").exists(),
            "file written inside dest for {label}"
        );
        assert!(
            !dest.join("abs/evil.txt").exists(),
            "absolute path materialized inside dest for {label}"
        );
        assert!(
            !dest.join("dir/evil.txt").exists(),
            "backslash path materialized inside dest for {label}"
        );
        assert!(
            dir_has_no_files(&dest),
            "dest should contain no extracted entries for {label}"
        );
    }
}

#[test]
fn zip_symlink_entries_rejected_and_never_created_on_disk() {
    let tmp = TempDirGuard::new("rudis-zip-symlink-real");

    for (label, entry_name, target) in [
        ("root-symlink", "link", b"/etc/passwd".as_slice()),
        (
            "nested-symlink",
            "sub/link",
            b"../../outside.txt".as_slice(),
        ),
    ] {
        let zip_path = tmp.path().join(format!("{label}.zip"));
        write_zip_with_method(
            &zip_path,
            &[(entry_name, target, Some(0o777))],
            CompressionMethod::Stored,
        );
        patch_first_cd_unix_mode(&zip_path, 0o120777);

        let dest = tmp.path().join(format!("out-{label}"));
        let err = extract_zip_safely(&zip_path, &dest).unwrap_err();
        assert!(
            matches!(err, UpdateError::InvalidArchive(_)),
            "expected InvalidArchive for {label}, got {err:?}"
        );
        assert!(
            fs::symlink_metadata(dest.join(entry_name)).is_err(),
            "symlink entry must not exist on disk for {label}"
        );
        assert!(
            dir_has_no_files(&dest),
            "dest should remain empty after symlink rejection for {label}"
        );
    }
}

#[test]
fn zip_bomb_deflate_size_limit_and_entry_limit_enforced_without_oom() {
    let tmp = TempDirGuard::new("rudis-zip-bomb-real");

    // 1. High-ratio deflate bomb: 4 MiB of zeroes compresses to a few KiB.
    let bomb_zip = tmp.path().join("deflate-bomb.zip");
    let four_mib_zeroes = vec![0u8; 4 * 1024 * 1024];
    write_zip_with_method(
        &bomb_zip,
        &[("bomb.bin", &four_mib_zeroes, Some(0o100644))],
        CompressionMethod::Deflated,
    );
    let compressed_size = fs::metadata(&bomb_zip).expect("stat bomb zip").len();
    assert!(
        compressed_size < 64 * 1024,
        "expected deflate bomb to compress well below 64 KiB, got {compressed_size} bytes"
    );

    let dest_bomb = tmp.path().join("out-bomb");
    let err = extract_zip_safely_with_limits(&bomb_zip, &dest_bomb, 16, 64 * 1024).unwrap_err();
    assert!(
        matches!(err, UpdateError::InvalidArchive(_)),
        "expected InvalidArchive for deflate bomb, got {err:?}"
    );
    assert!(
        !dest_bomb.join("bomb.bin").exists(),
        "oversized bomb file must be removed"
    );

    // 2. Cumulative multi-entry unpacked size limit.
    let multi_zip = tmp.path().join("multi-size.zip");
    let chunk = vec![0u8; 32 * 1024];
    write_zip_with_method(
        &multi_zip,
        &[
            ("part-0.bin", &chunk, Some(0o100644)),
            ("part-1.bin", &chunk, Some(0o100644)),
            ("part-2.bin", &chunk, Some(0o100644)),
            ("part-3.bin", &chunk, Some(0o100644)),
        ],
        CompressionMethod::Deflated,
    );
    let dest_multi = tmp.path().join("out-multi");
    let err = extract_zip_safely_with_limits(&multi_zip, &dest_multi, 16, 96 * 1024).unwrap_err();
    assert!(
        matches!(err, UpdateError::InvalidArchive(_)),
        "expected InvalidArchive for cumulative size overflow, got {err:?}"
    );
    assert!(
        !dest_multi.join("part-3.bin").exists(),
        "overflowing entry must be removed"
    );

    // 3. Entry-count limit checked up front.
    let many_zip = tmp.path().join("many-entries.zip");
    write_zip_with_method(
        &many_zip,
        &[
            ("e0.txt", b"0", Some(0o100644)),
            ("e1.txt", b"1", Some(0o100644)),
            ("e2.txt", b"2", Some(0o100644)),
            ("e3.txt", b"3", Some(0o100644)),
            ("e4.txt", b"4", Some(0o100644)),
            ("e5.txt", b"5", Some(0o100644)),
        ],
        CompressionMethod::Deflated,
    );
    let dest_many = tmp.path().join("out-many");
    let err = extract_zip_safely_with_limits(&many_zip, &dest_many, 5, 1024 * 1024).unwrap_err();
    assert!(
        matches!(err, UpdateError::InvalidArchive(_)),
        "expected InvalidArchive for entry-count overflow, got {err:?}"
    );
    assert!(
        dir_has_no_files(&dest_many),
        "no entries should be extracted when archive exceeds max_entries"
    );
}

#[test]
fn corrupted_crc_truncated_zip_and_non_zip_garbage_fail_cleanly() {
    let tmp = TempDirGuard::new("rudis-zip-corrupt-real");

    // 1. Corrupted CRC-32 in both Local File Header and Central Directory Header (Deflated).
    let bad_crc_zip = tmp.path().join("bad-crc-deflated.zip");
    let payload = b"rudis-update-deflated-crc-integrity-payload-0123456789";
    write_zip_with_method(
        &bad_crc_zip,
        &[("payload.bin", payload, Some(0o100644))],
        CompressionMethod::Deflated,
    );
    let mut deflated_bytes = fs::read(&bad_crc_zip).expect("read deflated zip");
    let lfh_pos = deflated_bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x03, 0x04])
        .expect("local file header present");
    let cd_pos = deflated_bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("central directory header present");
    deflated_bytes[lfh_pos + 14] ^= 0xFF;
    deflated_bytes[cd_pos + 16] ^= 0xFF;
    fs::write(&bad_crc_zip, &deflated_bytes).expect("write bad crc zip");

    let dest_crc = tmp.path().join("out-bad-crc");
    let err = extract_zip_safely(&bad_crc_zip, &dest_crc).unwrap_err();
    assert!(
        matches!(err, UpdateError::Io(_) | UpdateError::InvalidArchive(_)),
        "expected Io or InvalidArchive on CRC mismatch, got {err:?}"
    );
    assert!(
        !dest_crc.join("payload.bin").exists(),
        "corrupted CRC file must not remain on disk"
    );

    // 2. Corrupted payload byte in Stored ZIP (triggers CRC mismatch on read).
    let bad_stored_zip = tmp.path().join("bad-stored-payload.zip");
    let stored_payload = b"rudis-stored-integrity-marker-9876543210";
    write_zip_with_method(
        &bad_stored_zip,
        &[("stored.bin", stored_payload, Some(0o100644))],
        CompressionMethod::Stored,
    );
    let mut stored_bytes = fs::read(&bad_stored_zip).expect("read stored zip");
    let payload_pos = stored_bytes
        .windows(stored_payload.len())
        .position(|w| w == stored_payload)
        .expect("stored payload bytes present");
    stored_bytes[payload_pos] ^= 0x01;
    fs::write(&bad_stored_zip, &stored_bytes).expect("write corrupted stored zip");

    let dest_stored = tmp.path().join("out-bad-stored");
    let err = extract_zip_safely(&bad_stored_zip, &dest_stored).unwrap_err();
    assert!(
        matches!(err, UpdateError::Io(_) | UpdateError::InvalidArchive(_)),
        "expected Io or InvalidArchive on stored payload corruption, got {err:?}"
    );
    assert!(
        !dest_stored.join("stored.bin").exists(),
        "corrupted stored file must not remain on disk"
    );

    // 3. Truncated ZIP archives.
    let valid_zip = tmp.path().join("valid.zip");
    write_zip_with_method(
        &valid_zip,
        &[(
            "rudis-desktop",
            b"0123456789abcdef0123456789abcdef",
            Some(0o100755),
        )],
        CompressionMethod::Deflated,
    );
    let valid_bytes = fs::read(&valid_zip).expect("read valid zip");
    for (label, cut_len) in [("half", valid_bytes.len() / 2), ("tiny", 16usize)] {
        let trunc_zip = tmp.path().join(format!("truncated-{label}.zip"));
        fs::write(&trunc_zip, &valid_bytes[..cut_len.min(valid_bytes.len())])
            .expect("write truncated zip");
        let dest = tmp.path().join(format!("out-trunc-{label}"));
        let err = extract_zip_safely(&trunc_zip, &dest).unwrap_err();
        assert!(
            matches!(err, UpdateError::InvalidArchive(_)),
            "expected InvalidArchive for truncated ({label}) zip, got {err:?}"
        );
        assert!(
            dir_has_no_files(&dest),
            "truncated ({label}) zip must not leave files"
        );
    }

    // 4. Non-ZIP garbage and empty file.
    for (label, raw) in [
        ("empty", b"".as_slice()),
        (
            "ascii-garbage",
            b"this is definitely not a zip archive".as_slice(),
        ),
        ("fake-pk", b"PK\x03\x04broken-local-header".as_slice()),
    ] {
        let bad_zip = tmp.path().join(format!("garbage-{label}.zip"));
        fs::write(&bad_zip, raw).expect("write garbage file");
        let dest = tmp.path().join(format!("out-garbage-{label}"));
        let err = extract_zip_safely(&bad_zip, &dest).unwrap_err();
        assert!(
            matches!(err, UpdateError::InvalidArchive(_)),
            "expected InvalidArchive for {label}, got {err:?}"
        );
        assert!(
            dir_has_no_files(&dest),
            "garbage ({label}) must not leave files"
        );
    }
}

#[test]
fn binary_header_validation_and_staged_payload_cross_os_and_edge_cases() {
    let elf_x64 = make_elf64_le(ELF_MACHINE_X86_64);
    let elf_arm64 = make_elf64_le(ELF_MACHINE_AARCH64);
    let pe_amd64 = make_pe(PE_MACHINE_AMD64);
    let pe_arm64 = make_pe(PE_MACHINE_ARM64);
    let pe_i386 = make_pe(PE_MACHINE_I386);
    let macho_arm64 = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64);
    let macho_x64 = make_macho_thin64_le(MACHO_CPU_TYPE_X86_64);
    let macho_fat = make_macho_fat32_be(&[MACHO_CPU_TYPE_X86_64, MACHO_CPU_TYPE_ARM64]);

    let win_x64_zip =
        TargetPlatformOs::WindowsX86_64.allowed_pe_machines(StagedArtifactKind::ZipArchive);
    let win_x64_inst =
        TargetPlatformOs::WindowsX86_64.allowed_pe_machines(StagedArtifactKind::WindowsInstaller);
    let win_arm64_zip =
        TargetPlatformOs::WindowsAarch64.allowed_pe_machines(StagedArtifactKind::ZipArchive);

    // Valid target headers.
    assert!(validate_elf_header(&elf_x64, ELF_MACHINE_X86_64).is_ok());
    assert!(validate_elf_header(&elf_arm64, ELF_MACHINE_AARCH64).is_ok());
    assert!(validate_pe_header(&pe_amd64, win_x64_zip).is_ok());
    assert!(validate_pe_header(&pe_i386, win_x64_inst).is_ok());
    assert!(validate_pe_header(&pe_arm64, win_arm64_zip).is_ok());
    assert!(validate_macho_header(&macho_arm64, MACHO_CPU_TYPE_ARM64).is_ok());
    assert!(validate_macho_header(&macho_x64, MACHO_CPU_TYPE_X86_64).is_ok());
    assert!(validate_macho_header(&macho_fat, MACHO_CPU_TYPE_ARM64).is_ok());

    // Foreign OS cross-rejection.
    assert!(matches!(
        validate_pe_header(&elf_x64, win_x64_zip),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_macho_header(&elf_x64, MACHO_CPU_TYPE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_elf_header(&pe_amd64, ELF_MACHINE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_macho_header(&pe_amd64, MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_elf_header(&macho_arm64, ELF_MACHINE_AARCH64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_pe_header(&macho_arm64, win_arm64_zip),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Empty and truncated headers.
    assert!(matches!(
        validate_elf_header(&[], ELF_MACHINE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_elf_header(&elf_x64[..19], ELF_MACHINE_X86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_pe_header(&[], win_x64_zip),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_pe_header(&pe_amd64[..0x3F], win_x64_zip),
        Err(UpdateError::InvalidBinary(_))
    ));
    let mut pe_oob = pe_amd64.clone();
    pe_oob[0x3C..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        validate_pe_header(&pe_oob, win_x64_zip),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_macho_header(&[], MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_macho_header(&macho_arm64[..7], MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));
    let mut fat_zero = Vec::new();
    fat_zero.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    fat_zero.extend_from_slice(&0u32.to_be_bytes());
    assert!(matches!(
        validate_macho_header(&fat_zero, MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));
    let mut fat_truncated = Vec::new();
    fat_truncated.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    fat_truncated.extend_from_slice(&2u32.to_be_bytes());
    assert!(matches!(
        validate_macho_header(&fat_truncated, MACHO_CPU_TYPE_ARM64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Full validate_staged_payload checks on real directories.
    let tmp = TempDirGuard::new("rudis-staged-payload-real");

    // Valid Linux x86_64 payload.
    let valid_linux = tmp.path().join("valid-linux");
    fs::create_dir_all(&valid_linux).expect("create valid linux dir");
    fs::write(valid_linux.join("rudis-desktop"), &elf_x64).expect("write elf main");
    fs::write(valid_linux.join("rudis-media-worker"), &elf_x64).expect("write elf worker");
    let staged = validate_staged_payload(&valid_linux, TargetPlatformOs::LinuxX86_64)
        .expect("valid linux payload");
    assert_eq!(staged.main_binary, valid_linux.join("rudis-desktop"));
    assert_eq!(staged.media_worker, valid_linux.join("rudis-media-worker"));

    // ELF binaries masquerading as Windows PE payload.
    let elf_on_win = tmp.path().join("elf-on-windows");
    fs::create_dir_all(&elf_on_win).expect("create elf-on-win dir");
    fs::write(elf_on_win.join("rudis-desktop.exe"), &elf_x64).expect("write elf as exe");
    fs::write(elf_on_win.join("rudis-media-worker.exe"), &elf_x64)
        .expect("write elf worker as exe");
    assert!(matches!(
        validate_staged_payload(&elf_on_win, TargetPlatformOs::WindowsX86_64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // PE binaries masquerading as Linux and macOS payload.
    let pe_on_unix = tmp.path().join("pe-on-unix");
    fs::create_dir_all(&pe_on_unix).expect("create pe-on-unix dir");
    fs::write(pe_on_unix.join("rudis-desktop"), &pe_amd64).expect("write pe as unix main");
    fs::write(pe_on_unix.join("rudis-media-worker"), &pe_amd64).expect("write pe as unix worker");
    assert!(matches!(
        validate_staged_payload(&pe_on_unix, TargetPlatformOs::LinuxX86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
    assert!(matches!(
        validate_staged_payload(&pe_on_unix, TargetPlatformOs::MacOsAarch64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Empty files staged as payload.
    let empty_payload = tmp.path().join("empty-payload");
    fs::create_dir_all(&empty_payload).expect("create empty payload dir");
    fs::write(empty_payload.join("rudis-desktop"), b"").expect("write empty main");
    fs::write(empty_payload.join("rudis-media-worker"), b"").expect("write empty worker");
    assert!(matches!(
        validate_staged_payload(&empty_payload, TargetPlatformOs::LinuxX86_64),
        Err(UpdateError::InvalidBinary(_))
    ));

    // Valid main binary paired with truncated worker header.
    let trunc_worker = tmp.path().join("trunc-worker");
    fs::create_dir_all(&trunc_worker).expect("create trunc worker dir");
    fs::write(trunc_worker.join("rudis-desktop"), &elf_x64).expect("write valid main");
    fs::write(trunc_worker.join("rudis-media-worker"), &elf_x64[..10])
        .expect("write truncated worker");
    assert!(matches!(
        validate_staged_payload(&trunc_worker, TargetPlatformOs::LinuxX86_64),
        Err(UpdateError::InvalidBinary(_))
    ));
}

#[test]
fn cleanup_stale_staging_handles_spaces_and_unicode_paths() {
    let tmp = TempDirGuard::new("rudis-cleanup-unicode");
    let cache_dir = tmp.path().join("Кэш Rudis 更新 space");
    let updates_dir = cache_dir.join("updates");
    let install_dir = tmp.path().join("Установка Rudis テスト dir");

    let stale_stage = updates_dir.join("stage-обновление 1");
    let stale_run = updates_dir.join("run-запуск 2");
    let keep_dir = updates_dir.join("keep-важное dir");

    fs::create_dir_all(&stale_stage).expect("create stale stage dir");
    fs::write(stale_stage.join("файл с пробелом.bin"), b"stale").expect("write stale stage file");
    fs::create_dir_all(&stale_run).expect("create stale run dir");
    fs::write(stale_run.join("worker.bin"), b"stale-run").expect("write stale run file");
    fs::create_dir_all(&keep_dir).expect("create keep dir");
    fs::write(keep_dir.join("сохранить.txt"), b"keep").expect("write keep file");

    fs::create_dir_all(&install_dir).expect("create install dir");
    let bak_file = install_dir.join(".rudis-desktop.bak.1001");
    let bak_bundle = install_dir.join(".Rudis.app.bak.2002");
    let current_bin = install_dir.join("rudis-desktop");
    let user_file = install_dir.join("пользовательский файл.txt");
    fs::write(&bak_file, b"old-bin").expect("write bak file");
    fs::create_dir_all(bak_bundle.join("Contents")).expect("create bak bundle dir");
    fs::write(bak_bundle.join("Contents/Info.plist"), b"<plist/>").expect("write bak plist");
    fs::write(&current_bin, b"active").expect("write current bin");
    fs::write(&user_file, b"user-data").expect("write user file");

    assert!(is_within_updates_cache(&cache_dir, &stale_stage));
    assert!(!is_within_updates_cache(
        &cache_dir,
        &stale_stage.join("../../escape")
    ));

    cleanup_stale_staging_in(&cache_dir, Some(&install_dir));

    assert!(!stale_stage.exists(), "stale stage dir should be removed");
    assert!(!stale_run.exists(), "stale run dir should be removed");
    assert!(
        keep_dir.join("сохранить.txt").exists(),
        "unrelated dir inside updates/ must survive"
    );
    assert!(!bak_file.exists(), "rudis backup file should be removed");
    assert!(
        !bak_bundle.exists(),
        "rudis backup bundle should be removed"
    );
    assert!(current_bin.exists(), "active binary must survive");
    assert!(
        user_file.exists(),
        "unrelated unicode user file must survive"
    );
}

#[test]
fn failed_mid_archive_extraction_rolls_back_prior_files_without_touching_preexisting() {
    let tmp = TempDirGuard::new("rudis-zip-rollback-real");

    let prepare_dest = |label: &str| -> PathBuf {
        let dest = tmp.path().join(format!("dest-{label}"));
        fs::create_dir_all(dest.join("nested")).expect("create preexisting nested dir");
        fs::write(dest.join("preexisting.txt"), b"keep-root").expect("write preexisting root");
        fs::write(dest.join("nested/keep.txt"), b"keep-nested").expect("write preexisting nested");
        dest
    };

    let assert_rolled_back = |dest: &Path, label: &str| {
        assert!(
            !dest.join("good.txt").exists(),
            "{label}: earlier extracted root file must be removed"
        );
        assert!(
            !dest.join("nested/extracted.txt").exists(),
            "{label}: earlier extracted nested file must be removed"
        );
        assert!(
            !dest.join("fresh_dir/inner.txt").exists(),
            "{label}: earlier extracted file in new dir must be removed"
        );
        assert!(
            !dest.join("fresh_dir").exists(),
            "{label}: newly created empty directory must be removed"
        );
        assert_eq!(
            fs::read(dest.join("preexisting.txt")).expect("read preexisting root"),
            b"keep-root",
            "{label}: preexisting root file must survive untouched"
        );
        assert_eq!(
            fs::read(dest.join("nested/keep.txt")).expect("read preexisting nested"),
            b"keep-nested",
            "{label}: preexisting nested file must survive untouched"
        );
    };

    // 1. Entry N is a zip-slip traversal after valid entries 0..N-1.
    let slip_zip = tmp.path().join("mid-zip-slip.zip");
    write_zip_with_method(
        &slip_zip,
        &[
            ("good.txt", b"ok-0", Some(0o100644)),
            ("nested/extracted.txt", b"ok-1", Some(0o100644)),
            ("fresh_dir/inner.txt", b"ok-2", Some(0o100644)),
            ("../escape.txt", b"evil", Some(0o100644)),
        ],
        CompressionMethod::Deflated,
    );
    let dest_slip = prepare_dest("slip");
    let err = extract_zip_safely(&slip_zip, &dest_slip).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));
    assert_rolled_back(&dest_slip, "zip-slip");

    // 2. Entry N exceeds cumulative unpacked size limit after valid entries 0..N-1.
    let size_zip = tmp.path().join("mid-oversize.zip");
    let big_chunk = vec![0x5Au8; 64 * 1024];
    write_zip_with_method(
        &size_zip,
        &[
            ("good.txt", b"ok-0", Some(0o100644)),
            ("nested/extracted.txt", b"ok-1", Some(0o100644)),
            ("fresh_dir/inner.txt", b"ok-2", Some(0o100644)),
            ("too_big.bin", &big_chunk, Some(0o100644)),
        ],
        CompressionMethod::Deflated,
    );
    let dest_size = prepare_dest("oversize");
    let err = extract_zip_safely_with_limits(&size_zip, &dest_size, 16, 16 * 1024).unwrap_err();
    assert!(matches!(err, UpdateError::InvalidArchive(_)));
    assert!(!dest_size.join("too_big.bin").exists());
    assert_rolled_back(&dest_size, "oversize");

    // 3. Entry N has a corrupted CRC after valid entries 0..N-1.
    let crc_zip = tmp.path().join("mid-bad-crc.zip");
    let marker = b"corrupt-me-third-entry-payload-1234567890";
    write_zip_with_method(
        &crc_zip,
        &[
            ("good.txt", b"ok-0", Some(0o100644)),
            ("nested/extracted.txt", b"ok-1", Some(0o100644)),
            ("fresh_dir/inner.txt", b"ok-2", Some(0o100644)),
            ("bad_crc.bin", marker, Some(0o100644)),
        ],
        CompressionMethod::Stored,
    );
    let mut crc_bytes = fs::read(&crc_zip).expect("read crc zip");
    let pos = crc_bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("marker present in stored zip");
    crc_bytes[pos] ^= 0xFF;
    fs::write(&crc_zip, &crc_bytes).expect("write corrupted crc zip");

    let dest_crc = prepare_dest("bad-crc");
    let err = extract_zip_safely(&crc_zip, &dest_crc).unwrap_err();
    assert!(matches!(
        err,
        UpdateError::Io(_) | UpdateError::InvalidArchive(_)
    ));
    assert!(!dest_crc.join("bad_crc.bin").exists());
    assert_rolled_back(&dest_crc, "bad-crc");
}

#[test]
fn cross_os_update_staging_prepares_linux_windows_and_macos_payloads() {
    let tmp = TempDirGuard::new("rudis-cross-os-staging-real");

    // 1. Linux in-place staging & atomic swap flow.
    {
        let install_dir = tmp.path().join("linux-install");
        let cache_dir = tmp.path().join("linux-cache");
        let run_dir = cache_dir.join("updates").join("run-linux-1");
        fs::create_dir_all(&install_dir).expect("create linux install dir");
        fs::create_dir_all(&run_dir).expect("create linux run dir");

        let current_exe = install_dir.join("rudis-desktop");
        let current_worker = install_dir.join("rudis-media-worker");
        fs::write(&current_exe, b"old-linux-main").expect("write old linux main");
        fs::write(&current_worker, b"old-linux-worker").expect("write old linux worker");

        let mut new_main = make_elf64_le(ELF_MACHINE_X86_64);
        new_main.extend_from_slice(b"new-linux-main-v2");
        let mut new_worker = make_elf64_le(ELF_MACHINE_X86_64);
        new_worker.extend_from_slice(b"new-linux-worker-v2");

        let zip_path = run_dir.join("rudis-linux.zip");
        write_zip_with_method(
            &zip_path,
            &[
                ("rudis-desktop", &new_main, Some(0o100755)),
                ("rudis-media-worker", &new_worker, Some(0o100755)),
            ],
            CompressionMethod::Deflated,
        );

        let prepared = prepare_linux_update_in(
            &zip_path,
            StagedArtifactKind::ZipArchive,
            "2.0.0",
            TargetPlatformOs::LinuxX86_64,
            &current_exe,
            &cache_dir,
        )
        .expect("prepare_linux_update_in should succeed");
        assert_eq!(prepared.version, "2.0.0");
        match prepared.payload {
            PreparedUpdatePayload::Linux { canonical_exe } => {
                assert_eq!(
                    canonical_exe,
                    fs::canonicalize(&current_exe).expect("canonicalize linux exe")
                );
            }
            other => panic!("expected Linux payload, got {other:?}"),
        }
        assert_eq!(
            fs::read(&current_exe).expect("read swapped linux main"),
            new_main
        );
        assert_eq!(
            fs::read(&current_worker).expect("read swapped linux worker"),
            new_worker
        );
        assert!(
            !run_dir.exists(),
            "consumed linux run-* archive dir should be cleaned up"
        );
    }

    // 2. Windows ZIP staging & helper command generation flow.
    {
        let install_dir = tmp.path().join("win-install");
        let cache_dir = tmp.path().join("win-cache");
        let run_dir = cache_dir.join("updates").join("run-win-1");
        fs::create_dir_all(&install_dir).expect("create win install dir");
        fs::create_dir_all(&run_dir).expect("create win run dir");

        let current_exe = install_dir.join("rudis-desktop.exe");
        fs::write(&current_exe, b"old-win-main").expect("write old win exe");

        let mut new_main = make_pe(PE_MACHINE_AMD64);
        new_main.extend_from_slice(b"new-win-main-v2");
        let mut new_worker = make_pe(PE_MACHINE_AMD64);
        new_worker.extend_from_slice(b"new-win-worker-v2");

        let zip_path = run_dir.join("rudis-windows.zip");
        write_zip_with_method(
            &zip_path,
            &[
                ("rudis-desktop.exe", &new_main, Some(0o100755)),
                ("rudis-media-worker.exe", &new_worker, Some(0o100755)),
            ],
            CompressionMethod::Deflated,
        );

        let prepared = prepare_windows_update_in(
            &zip_path,
            StagedArtifactKind::ZipArchive,
            "2.0.0",
            TargetPlatformOs::WindowsX86_64,
            &current_exe,
            &cache_dir,
        )
        .expect("prepare_windows_update_in should succeed");
        assert_eq!(prepared.version, "2.0.0");
        match prepared.payload {
            PreparedUpdatePayload::Windows {
                helper_exe,
                args,
                stage_dir,
                kind,
            } => {
                assert_eq!(kind, StagedArtifactKind::ZipArchive);
                assert_eq!(helper_exe, stage_dir.join("rudis-desktop.exe"));
                assert_eq!(
                    fs::read(&helper_exe).expect("read staged win helper"),
                    new_main
                );
                assert_eq!(
                    fs::read(stage_dir.join("rudis-media-worker.exe"))
                        .expect("read staged win worker"),
                    new_worker
                );
                assert!(args.iter().any(|a| a == OsStr::new("--apply-update")));
                assert!(args.iter().any(|a| a == OsStr::new("--wait-stdin")));
                assert!(args.iter().any(|a| a == OsStr::new("--source-dir")));
                assert!(args.iter().any(|a| a == OsStr::new("--target-dir")));
                assert!(args.iter().any(|a| a == OsStr::new("--relaunch")));
                validate_apply_update_paths(
                    TargetPlatformOs::WindowsX86_64,
                    &helper_exe,
                    &cache_dir,
                    &stage_dir,
                    &install_dir,
                )
                .expect("staged windows helper paths must pass validation");
            }
            other => panic!("expected Windows payload, got {other:?}"),
        }
        assert!(
            !run_dir.exists(),
            "consumed windows run-* archive dir should be cleaned up"
        );
    }

    // 3. macOS .app bundle staging & helper payload generation flow.
    {
        let apps_dir = tmp.path().join("macos-apps");
        let app_bundle = apps_dir.join("Rudis.app");
        let contents_dir = app_bundle.join("Contents");
        let macos_dir = contents_dir.join("MacOS");
        let cache_dir = tmp.path().join("macos-cache");
        let run_dir = cache_dir.join("updates").join("run-macos-1");
        fs::create_dir_all(&macos_dir).expect("create existing macos app bundle");
        fs::create_dir_all(&run_dir).expect("create macos run dir");

        fs::write(contents_dir.join("Info.plist"), b"<plist>old</plist>").expect("write old plist");
        let current_exe = macos_dir.join("Rudis");
        fs::write(&current_exe, b"old-macos-main").expect("write old macos main");
        fs::write(macos_dir.join("rudis-media-worker"), b"old-macos-worker")
            .expect("write old macos worker");

        let mut new_main = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64);
        new_main.extend_from_slice(b"new-macos-main-v2");
        let mut new_worker = make_macho_thin64_le(MACHO_CPU_TYPE_ARM64);
        new_worker.extend_from_slice(b"new-macos-worker-v2");
        let new_plist = b"<plist>new-v2</plist>";

        let zip_path = run_dir.join("rudis-macos.zip");
        write_zip_with_method(
            &zip_path,
            &[
                ("Rudis.app/Contents/Info.plist", new_plist, Some(0o100644)),
                ("Rudis.app/Contents/MacOS/Rudis", &new_main, Some(0o100755)),
                (
                    "Rudis.app/Contents/MacOS/rudis-media-worker",
                    &new_worker,
                    Some(0o100755),
                ),
            ],
            CompressionMethod::Deflated,
        );

        let prepared = prepare_macos_update_in(
            &zip_path,
            StagedArtifactKind::ZipArchive,
            "2.0.0",
            TargetPlatformOs::MacOsAarch64,
            &current_exe,
            &cache_dir,
        )
        .expect("prepare_macos_update_in should succeed");
        assert_eq!(prepared.version, "2.0.0");
        match prepared.payload {
            PreparedUpdatePayload::MacOsApp {
                helper_exe,
                new_app,
                app_bundle: returned_bundle,
            } => {
                assert_eq!(returned_bundle, app_bundle);
                assert_eq!(helper_exe, new_app.join("Contents/MacOS/Rudis"));
                assert_eq!(
                    fs::read(&helper_exe).expect("read staged macos helper"),
                    new_main
                );
                assert_eq!(
                    fs::read(new_app.join("Contents/MacOS/rudis-media-worker"))
                        .expect("read staged macos worker"),
                    new_worker
                );
                assert_eq!(
                    fs::read(new_app.join("Contents/Info.plist")).expect("read staged plist"),
                    new_plist
                );
            }
            other => panic!("expected MacOsApp payload, got {other:?}"),
        }
        assert!(
            !run_dir.exists(),
            "consumed macos run-* archive dir should be cleaned up"
        );
    }

    // Confirm current host OS target classification is recognized.
    #[cfg(target_os = "linux")]
    assert!(matches!(
        TargetPlatformOs::current(),
        Some(TargetPlatformOs::LinuxX86_64 | TargetPlatformOs::LinuxAarch64)
    ));
    #[cfg(target_os = "windows")]
    assert!(matches!(
        TargetPlatformOs::current(),
        Some(TargetPlatformOs::WindowsX86_64 | TargetPlatformOs::WindowsAarch64)
    ));
    #[cfg(target_os = "macos")]
    assert!(matches!(
        TargetPlatformOs::current(),
        Some(TargetPlatformOs::MacOsAarch64 | TargetPlatformOs::MacOsX86_64)
    ));
}
