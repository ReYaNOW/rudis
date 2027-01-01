//! Safe auto-update staging, archive extraction, and binary header validation.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

pub use crate::updater_os::{
    check_current_install_target, finalize_and_restart, prepare_linux_update_in,
    prepare_macos_update_in, prepare_update, prepare_windows_update_in, run_apply_installer_cli,
    run_apply_update_cli, run_cleanup_update_cli, run_cleanup_update_in, staging_root,
    swap_linux_binaries_in_dir, validate_apply_installer_paths, validate_apply_update_paths,
    wait_for_stdin_eof,
};

pub const MAX_ZIP_ENTRIES: usize = 2048;
pub const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

pub const ELF_MACHINE_X86_64: u16 = 0x003E;
pub const ELF_MACHINE_AARCH64: u16 = 0x00B7;

pub const PE_MACHINE_I386: u16 = 0x014C;
pub const PE_MACHINE_AMD64: u16 = 0x8664;
pub const PE_MACHINE_ARM64: u16 = 0xAA64;

pub const MACHO_CPU_TYPE_X86_64: u32 = 0x0100_0007;
pub const MACHO_CPU_TYPE_ARM64: u32 = 0x0100_000C;

const LAST_UPDATE_ERROR_FILE: &str = "last-update-error.txt";
const BINARY_HEADER_READ_LIMIT: u64 = 64 * 1024;
const MAX_MACHO_FAT_ARCHES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
    Io(String),
    InvalidArchive(String),
    InvalidBinary(String),
    PermissionDenied(String),
    UnsupportedInstall(String),
    HelperFailed(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "update I/O error: {message}"),
            Self::InvalidArchive(message) => write!(f, "invalid update archive: {message}"),
            Self::InvalidBinary(message) => write!(f, "invalid update binary: {message}"),
            Self::PermissionDenied(message) => write!(f, "update permission denied: {message}"),
            Self::UnsupportedInstall(message) => {
                write!(f, "unsupported installation layout: {message}")
            }
            Self::HelperFailed(message) => write!(f, "update helper failed: {message}"),
        }
    }
}

impl std::error::Error for UpdateError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedArtifactKind {
    ZipArchive,
    WindowsInstaller,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateTargetAccess {
    Writable,
    ReadOnlyRequiresElevation { install_dir: PathBuf },
    Unsupported { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPlatformOs {
    LinuxX86_64,
    LinuxAarch64,
    WindowsX86_64,
    WindowsAarch64,
    MacOsAarch64,
    MacOsX86_64,
}

impl TargetPlatformOs {
    pub fn current() -> Option<Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Some(Self::LinuxX86_64)
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            Some(Self::LinuxAarch64)
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            Some(Self::WindowsX86_64)
        }
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        {
            Some(Self::WindowsAarch64)
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Some(Self::MacOsAarch64)
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            Some(Self::MacOsX86_64)
        }
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
        )))]
        {
            None
        }
    }

    pub fn allowed_pe_machines(self, kind: StagedArtifactKind) -> &'static [u16] {
        match (self, kind) {
            (Self::WindowsX86_64, StagedArtifactKind::ZipArchive) => &[PE_MACHINE_AMD64],
            (Self::WindowsX86_64, StagedArtifactKind::WindowsInstaller) => {
                &[PE_MACHINE_I386, PE_MACHINE_AMD64]
            }
            (Self::WindowsAarch64, StagedArtifactKind::ZipArchive) => &[PE_MACHINE_ARM64],
            (Self::WindowsAarch64, StagedArtifactKind::WindowsInstaller) => {
                &[PE_MACHINE_I386, PE_MACHINE_AMD64, PE_MACHINE_ARM64]
            }
            _ => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub enum PreparedUpdatePayload {
    Linux {
        canonical_exe: PathBuf,
    },
    Windows {
        helper_exe: PathBuf,
        args: Vec<OsString>,
        stage_dir: PathBuf,
        kind: StagedArtifactKind,
    },
    MacOsApp {
        helper_exe: PathBuf,
        new_app: PathBuf,
        app_bundle: PathBuf,
    },
}

#[derive(Clone, Debug)]
pub struct PreparedUpdate {
    pub version: String,
    pub payload: PreparedUpdatePayload,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedBinaries {
    pub main_binary: PathBuf,
    pub media_worker: PathBuf,
    pub app_bundle: Option<PathBuf>,
}

/// Generates a process-unique staging identifier without external RNG dependencies.
pub fn unique_staging_token() -> String {
    let op = crate::next_operation_id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{op}-{ts}")
}

/// Checks whether `dir` is writable by creating and deleting a unique probe file.
pub fn check_install_target_for_dir(dir: &Path) -> UpdateTargetAccess {
    let probe_name = format!(".rudis-write-probe-{}.tmp", unique_staging_token());
    let probe_path = dir.join(probe_name);

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe_path);
            UpdateTargetAccess::Writable
        }
        Err(error) if is_permission_or_readonly_error(&error) => {
            UpdateTargetAccess::ReadOnlyRequiresElevation {
                install_dir: dir.to_path_buf(),
            }
        }
        Err(error) => UpdateTargetAccess::Unsupported {
            reason: error.to_string(),
        },
    }
}

fn is_permission_or_readonly_error(error: &io::Error) -> bool {
    let basic = matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    );
    #[cfg(unix)]
    {
        basic || error.raw_os_error() == Some(libc::EROFS)
    }
    #[cfg(not(unix))]
    {
        basic
    }
}

/// Extracts a `.zip` archive into `dest_dir` with default entry and byte limits.
pub fn extract_zip_safely(
    archive_path: &Path,
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, UpdateError> {
    extract_zip_safely_with_limits(archive_path, dest_dir, MAX_ZIP_ENTRIES, MAX_UNPACKED_BYTES)
}

/// Extracts a `.zip` archive into `dest_dir`, enforcing path traversal, special-file,
/// duplicate-path, entry-count, and unpacked-size limits.
pub fn extract_zip_safely_with_limits(
    archive_path: &Path,
    dest_dir: &Path,
    max_entries: usize,
    max_unpacked_bytes: u64,
) -> Result<Vec<PathBuf>, UpdateError> {
    let file = File::open(archive_path).map_err(|error| UpdateError::Io(error.to_string()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| UpdateError::InvalidArchive(format!("failed to read zip: {error}")))?;

    if archive.len() > max_entries {
        return Err(UpdateError::InvalidArchive(format!(
            "archive contains {} entries, exceeding limit of {max_entries}",
            archive.len()
        )));
    }

    let mut created_dirs = Vec::new();
    let mut created_files = Vec::new();

    let outcome = (|| -> Result<Vec<PathBuf>, UpdateError> {
        ensure_no_symlink_at(dest_dir)?;
        create_dir_all_tracked(dest_dir, &mut created_dirs)?;

        let mut seen_paths = HashSet::with_capacity(archive.len());
        let mut total_unpacked: u64 = 0;
        let mut extracted_files = Vec::new();

        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|error| {
                UpdateError::InvalidArchive(format!("failed to read zip entry {index}: {error}"))
            })?;

            let raw_name = entry
                .name()
                .map_err(|error| {
                    UpdateError::InvalidArchive(format!(
                        "failed to decode zip entry {index} name: {error}"
                    ))
                })?
                .into_owned();
            if raw_name.contains('\\') || raw_name.contains(':') || raw_name.contains('\0') {
                return Err(UpdateError::InvalidArchive(format!(
                    "archive entry contains forbidden character: {raw_name}"
                )));
            }
            if raw_name.starts_with('/') {
                return Err(UpdateError::InvalidArchive(format!(
                    "archive entry must be a relative path: {raw_name}"
                )));
            }

            let enclosed = entry.enclosed_name().ok_or_else(|| {
                UpdateError::InvalidArchive(format!(
                    "archive entry escapes destination directory: {raw_name}"
                ))
            })?;

            let mut normalized_parts = Vec::new();
            for component in enclosed.components() {
                match component {
                    Component::Normal(part) => {
                        let segment = part.to_str().ok_or_else(|| {
                            UpdateError::InvalidArchive(format!(
                                "archive entry is not valid UTF-8: {raw_name}"
                            ))
                        })?;
                        crate::validate_child_name(segment).map_err(|reason| {
                            UpdateError::InvalidArchive(format!(
                                "invalid path segment '{segment}' in '{raw_name}': {reason}"
                            ))
                        })?;
                        normalized_parts.push(segment.to_ascii_lowercase());
                    }
                    _ => {
                        return Err(UpdateError::InvalidArchive(format!(
                            "archive entry contains disallowed path component: {raw_name}"
                        )));
                    }
                }
            }

            if normalized_parts.is_empty() {
                return Err(UpdateError::InvalidArchive(format!(
                    "archive entry has empty relative path: {raw_name}"
                )));
            }

            let normalized_key = normalized_parts.join("/");
            if !seen_paths.insert(normalized_key) {
                return Err(UpdateError::InvalidArchive(format!(
                    "duplicate archive path: {raw_name}"
                )));
            }

            let is_dir = entry.is_dir();
            let unix_mode = entry.unix_mode();
            validate_zip_unix_mode(unix_mode, is_dir, &raw_name)?;

            let out_path = dest_dir.join(&enclosed);
            ensure_no_symlinks_under_dest(dest_dir, &enclosed)?;
            if is_dir {
                create_dir_all_tracked(&out_path, &mut created_dirs)?;
                continue;
            }

            if let Some(parent) = out_path.parent() {
                create_dir_all_tracked(parent, &mut created_dirs)?;
            }

            let remaining = max_unpacked_bytes.saturating_sub(total_unpacked);
            let mut out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            created_files.push(out_path.clone());

            let mut limited_reader = (&mut entry).take(remaining.saturating_add(1));
            let copied = io::copy(&mut limited_reader, &mut out_file)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            drop(out_file);

            if copied > remaining {
                return Err(UpdateError::InvalidArchive(format!(
                    "unpacked archive size exceeds limit of {max_unpacked_bytes} bytes"
                )));
            }

            total_unpacked = total_unpacked.saturating_add(copied);
            apply_extracted_file_permissions(&out_path, unix_mode)?;
            extracted_files.push(out_path);
        }

        Ok(extracted_files)
    })();

    if let Err(error) = outcome {
        for file_path in created_files.iter().rev() {
            let _ = fs::remove_file(file_path);
        }
        for dir_path in created_dirs.iter().rev() {
            let _ = fs::remove_dir(dir_path);
        }
        return Err(error);
    }

    outcome
}

fn ensure_no_symlink_at(path: &Path) -> Result<(), UpdateError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::metadata_is_link(&meta) => Err(UpdateError::InvalidArchive(format!(
            "refusing to extract through symlink: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(UpdateError::Io(error.to_string())),
    }
}

fn ensure_no_symlinks_under_dest(dest_dir: &Path, relative: &Path) -> Result<(), UpdateError> {
    ensure_no_symlink_at(dest_dir)?;
    let mut current = dest_dir.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(segment) = component {
            current.push(segment);
            ensure_no_symlink_at(&current)?;
        }
    }
    Ok(())
}

fn create_dir_all_tracked(path: &Path, created_dirs: &mut Vec<PathBuf>) -> Result<(), UpdateError> {
    let mut missing = Vec::new();
    let mut current = Some(path);
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        current = dir.parent();
    }
    for dir in missing.into_iter().rev() {
        match fs::create_dir(&dir) {
            Ok(()) => created_dirs.push(dir),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&dir)
                        .is_ok_and(|meta| !crate::metadata_is_link(&meta) && meta.is_dir()) => {}
            Err(error) => return Err(UpdateError::Io(error.to_string())),
        }
    }
    Ok(())
}

fn validate_zip_unix_mode(
    unix_mode: Option<u32>,
    is_dir: bool,
    raw_name: &str,
) -> Result<(), UpdateError> {
    let Some(mode) = unix_mode else {
        return Ok(());
    };
    let file_type = mode & 0o170000;
    if file_type == 0 {
        return Ok(());
    }
    match (file_type, is_dir) {
        (0o100000, false) | (0o040000, true) => Ok(()),
        _ => Err(UpdateError::InvalidArchive(format!(
            "unsupported unix file type {file_type:#o} for archive entry '{raw_name}'"
        ))),
    }
}

#[cfg(unix)]
fn apply_extracted_file_permissions(
    path: &Path,
    unix_mode: Option<u32>,
) -> Result<(), UpdateError> {
    use std::os::unix::fs::PermissionsExt;

    let Some(mode) = unix_mode else {
        return Ok(());
    };
    let mut perm_bits = (mode & 0o777) | 0o600;
    if mode & 0o111 != 0 {
        perm_bits |= 0o755;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(perm_bits))
        .map_err(|error| UpdateError::Io(error.to_string()))
}

#[cfg(not(unix))]
fn apply_extracted_file_permissions(
    _path: &Path,
    _unix_mode: Option<u32>,
) -> Result<(), UpdateError> {
    Ok(())
}

/// Validates a 64-bit little-endian ELF header against `expected_machine`.
pub fn validate_elf_header(bytes: &[u8], expected_machine: u16) -> Result<(), UpdateError> {
    if bytes.len() < 20 {
        return Err(UpdateError::InvalidBinary(
            "ELF header is too short".to_string(),
        ));
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err(UpdateError::InvalidBinary(
            "missing ELF magic bytes".to_string(),
        ));
    }
    if bytes[4] != 2 {
        return Err(UpdateError::InvalidBinary(format!(
            "expected 64-bit ELF class (2), got {}",
            bytes[4]
        )));
    }
    if bytes[5] != 1 {
        return Err(UpdateError::InvalidBinary(format!(
            "expected little-endian ELF data encoding (1), got {}",
            bytes[5]
        )));
    }
    let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if machine != expected_machine {
        return Err(UpdateError::InvalidBinary(format!(
            "unexpected ELF machine {machine:#06x}, expected {expected_machine:#06x}"
        )));
    }
    Ok(())
}

/// Validates a Windows PE header (`MZ` + `PE\0\0`) and COFF `Machine` field.
pub fn validate_pe_header(bytes: &[u8], allowed_machines: &[u16]) -> Result<(), UpdateError> {
    if bytes.len() < 0x40 {
        return Err(UpdateError::InvalidBinary(
            "PE DOS header is too short".to_string(),
        ));
    }
    if &bytes[0..2] != b"MZ" {
        return Err(UpdateError::InvalidBinary(
            "missing PE MZ signature".to_string(),
        ));
    }
    let pe_offset =
        u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    let Some(header_end) = pe_offset.checked_add(6) else {
        return Err(UpdateError::InvalidBinary(
            "PE header offset overflow".to_string(),
        ));
    };
    if header_end > bytes.len() {
        return Err(UpdateError::InvalidBinary(
            "PE header offset exceeds file bounds".to_string(),
        ));
    }
    if &bytes[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return Err(UpdateError::InvalidBinary(
            "missing PE\\0\\0 signature".to_string(),
        ));
    }
    let machine = u16::from_le_bytes([bytes[pe_offset + 4], bytes[pe_offset + 5]]);
    if !allowed_machines.contains(&machine) {
        return Err(UpdateError::InvalidBinary(format!(
            "PE machine {machine:#06x} is not allowed for this target"
        )));
    }
    Ok(())
}

/// Validates a 64-bit thin Mach-O header or Universal FAT header containing `expected_cputype`.
pub fn validate_macho_header(bytes: &[u8], expected_cputype: u32) -> Result<(), UpdateError> {
    if bytes.len() < 8 {
        return Err(UpdateError::InvalidBinary(
            "Mach-O header is too short".to_string(),
        ));
    }
    let be_magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match be_magic {
        0xFEED_FACF => {
            let cputype = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if cputype == expected_cputype {
                Ok(())
            } else {
                Err(UpdateError::InvalidBinary(format!(
                    "unexpected Mach-O cputype {cputype:#010x}, expected {expected_cputype:#010x}"
                )))
            }
        }
        0xCFFA_EDFE => {
            let cputype = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if cputype == expected_cputype {
                Ok(())
            } else {
                Err(UpdateError::InvalidBinary(format!(
                    "unexpected Mach-O cputype {cputype:#010x}, expected {expected_cputype:#010x}"
                )))
            }
        }
        0xCAFE_BABE | 0xBEBA_FECA => {
            let big_endian = be_magic == 0xCAFE_BABE;
            validate_macho_fat_slices(bytes, big_endian, 20, expected_cputype)
        }
        0xCAFE_BABF | 0xBFBA_FECA => {
            let big_endian = be_magic == 0xCAFE_BABF;
            validate_macho_fat_slices(bytes, big_endian, 32, expected_cputype)
        }
        _ => Err(UpdateError::InvalidBinary(format!(
            "unrecognized Mach-O magic {be_magic:#010x}"
        ))),
    }
}

fn validate_macho_fat_slices(
    bytes: &[u8],
    big_endian: bool,
    arch_stride: usize,
    expected_cputype: u32,
) -> Result<(), UpdateError> {
    let nfat_arch = read_u32(&bytes[4..8], big_endian) as usize;
    if nfat_arch == 0 || nfat_arch > MAX_MACHO_FAT_ARCHES {
        return Err(UpdateError::InvalidBinary(format!(
            "invalid Mach-O FAT architecture count: {nfat_arch}"
        )));
    }
    let Some(required_len) = nfat_arch
        .checked_mul(arch_stride)
        .and_then(|size| size.checked_add(8))
    else {
        return Err(UpdateError::InvalidBinary(
            "Mach-O FAT header size overflow".to_string(),
        ));
    };
    if required_len > bytes.len() {
        return Err(UpdateError::InvalidBinary(
            "Mach-O FAT header exceeds file bounds".to_string(),
        ));
    }

    for index in 0..nfat_arch {
        let offset = 8 + index * arch_stride;
        let cputype = read_u32(&bytes[offset..offset + 4], big_endian);
        if cputype == expected_cputype {
            return Ok(());
        }
    }

    Err(UpdateError::InvalidBinary(format!(
        "Mach-O FAT binary does not contain slice for cputype {expected_cputype:#010x}"
    )))
}

fn read_u32(slice: &[u8], big_endian: bool) -> u32 {
    let array = [slice[0], slice[1], slice[2], slice[3]];
    if big_endian {
        u32::from_be_bytes(array)
    } else {
        u32::from_le_bytes(array)
    }
}

pub(crate) fn read_binary_header(path: &Path) -> Result<Vec<u8>, UpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        UpdateError::InvalidBinary(format!("missing binary {}: {error}", path.display()))
    })?;
    if crate::metadata_is_link(&meta) || !meta.file_type().is_file() {
        return Err(UpdateError::InvalidBinary(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    let file = File::open(path).map_err(|error| UpdateError::Io(error.to_string()))?;
    let mut header = Vec::new();
    file.take(BINARY_HEADER_READ_LIMIT)
        .read_to_end(&mut header)
        .map_err(|error| UpdateError::Io(error.to_string()))?;
    Ok(header)
}

/// Validates extracted archive layout and CPU architecture headers for `target`.
pub fn validate_staged_payload(
    extracted_dir: &Path,
    target: TargetPlatformOs,
) -> Result<StagedBinaries, UpdateError> {
    match target {
        TargetPlatformOs::LinuxX86_64 | TargetPlatformOs::LinuxAarch64 => {
            let expected_machine = if target == TargetPlatformOs::LinuxX86_64 {
                ELF_MACHINE_X86_64
            } else {
                ELF_MACHINE_AARCH64
            };
            let root = resolve_flat_payload_root(extracted_dir, "rudis-desktop")?;
            let main_binary = root.join("rudis-desktop");
            let media_worker = root.join("rudis-media-worker");
            let main_bytes = read_binary_header(&main_binary)?;
            validate_elf_header(&main_bytes, expected_machine)?;
            let worker_bytes = read_binary_header(&media_worker)?;
            validate_elf_header(&worker_bytes, expected_machine)?;
            Ok(StagedBinaries {
                main_binary,
                media_worker,
                app_bundle: None,
            })
        }
        TargetPlatformOs::WindowsX86_64 | TargetPlatformOs::WindowsAarch64 => {
            let allowed = target.allowed_pe_machines(StagedArtifactKind::ZipArchive);
            let root = resolve_flat_payload_root(extracted_dir, "rudis-desktop.exe")?;
            let main_binary = root.join("rudis-desktop.exe");
            let media_worker = root.join("rudis-media-worker.exe");
            let main_bytes = read_binary_header(&main_binary)?;
            validate_pe_header(&main_bytes, allowed)?;
            let worker_bytes = read_binary_header(&media_worker)?;
            validate_pe_header(&worker_bytes, allowed)?;
            Ok(StagedBinaries {
                main_binary,
                media_worker,
                app_bundle: None,
            })
        }
        TargetPlatformOs::MacOsAarch64 | TargetPlatformOs::MacOsX86_64 => {
            let expected_cputype = if target == TargetPlatformOs::MacOsAarch64 {
                MACHO_CPU_TYPE_ARM64
            } else {
                MACHO_CPU_TYPE_X86_64
            };
            if let Some(app_bundle) = find_single_macos_app_bundle(extracted_dir)? {
                let info_plist = app_bundle.join("Contents").join("Info.plist");
                let info_meta = fs::symlink_metadata(&info_plist).map_err(|error| {
                    UpdateError::InvalidArchive(format!(
                        "missing Info.plist in app bundle: {error}"
                    ))
                })?;
                if crate::metadata_is_link(&info_meta) || !info_meta.file_type().is_file() {
                    return Err(UpdateError::InvalidArchive(
                        "Contents/Info.plist must be a regular file".to_string(),
                    ));
                }
                let macos_dir = app_bundle.join("Contents").join("MacOS");
                let main_binary = macos_dir.join("Rudis");
                let media_worker = macos_dir.join("rudis-media-worker");
                let main_bytes = read_binary_header(&main_binary)?;
                validate_macho_header(&main_bytes, expected_cputype)?;
                let worker_bytes = read_binary_header(&media_worker)?;
                validate_macho_header(&worker_bytes, expected_cputype)?;
                return Ok(StagedBinaries {
                    main_binary,
                    media_worker,
                    app_bundle: Some(app_bundle),
                });
            }

            let root = resolve_flat_payload_root(extracted_dir, "rudis-desktop")?;
            let main_binary = root.join("rudis-desktop");
            let media_worker = root.join("rudis-media-worker");
            let main_bytes = read_binary_header(&main_binary)?;
            validate_macho_header(&main_bytes, expected_cputype)?;
            let worker_bytes = read_binary_header(&media_worker)?;
            validate_macho_header(&worker_bytes, expected_cputype)?;
            Ok(StagedBinaries {
                main_binary,
                media_worker,
                app_bundle: None,
            })
        }
    }
}

fn resolve_flat_payload_root(
    extracted_dir: &Path,
    expected_main_name: &str,
) -> Result<PathBuf, UpdateError> {
    if let Ok(meta) = fs::symlink_metadata(extracted_dir.join(expected_main_name))
        && !crate::metadata_is_link(&meta)
        && meta.file_type().is_file()
    {
        return Ok(extracted_dir.to_path_buf());
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(extracted_dir).map_err(|error| UpdateError::Io(error.to_string()))? {
        entries.push(entry.map_err(|error| UpdateError::Io(error.to_string()))?);
    }

    if entries.len() == 1 {
        let candidate = entries[0].path();
        let meta =
            fs::symlink_metadata(&candidate).map_err(|error| UpdateError::Io(error.to_string()))?;
        if meta.is_dir() && !crate::metadata_is_link(&meta) {
            return Ok(candidate);
        }
    }

    Err(UpdateError::InvalidArchive(format!(
        "archive does not contain '{expected_main_name}' at root or inside a single top-level directory"
    )))
}

fn find_single_macos_app_bundle(extracted_dir: &Path) -> Result<Option<PathBuf>, UpdateError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(extracted_dir).map_err(|error| UpdateError::Io(error.to_string()))? {
        entries.push(entry.map_err(|error| UpdateError::Io(error.to_string()))?);
    }

    if entries.len() == 1 {
        let path = entries[0].path();
        let meta =
            fs::symlink_metadata(&path).map_err(|error| UpdateError::Io(error.to_string()))?;
        let is_app = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".app"));
        if meta.is_dir() && !crate::metadata_is_link(&meta) && is_app {
            return Ok(Some(path));
        }
    }

    Ok(None)
}

/// Atomically writes the last update rollback/helper error message inside `state_dir`.
pub fn write_last_update_error_in(state_dir: &Path, message: &str) -> io::Result<()> {
    crate::atomic_write(&state_dir.join(LAST_UPDATE_ERROR_FILE), message.as_bytes())
}

/// Reads and deletes `last-update-error.txt` inside `state_dir` once.
pub fn take_last_update_error_in(state_dir: &Path) -> Option<String> {
    let path = state_dir.join(LAST_UPDATE_ERROR_FILE);
    let content = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn is_rudis_backup_name(name: &str) -> bool {
    if !name.starts_with(".rudis-") && !name.starts_with(".Rudis.") {
        return false;
    }
    let Some((_prefix, pid_part)) = name.rsplit_once(".bak.") else {
        return false;
    };
    !pid_part.is_empty() && pid_part.bytes().all(|byte| byte.is_ascii_digit())
}

/// Best-effort cleanup of stale staging directories and leftover Rudis `.bak.<pid>` backups.
pub fn cleanup_stale_staging_in(cache_dir: &Path, install_dir: Option<&Path>) {
    let updates_dir = cache_dir.join("updates");
    match fs::symlink_metadata(&updates_dir) {
        Ok(meta) if crate::metadata_is_link(&meta) => {
            eprintln!(
                "rudis-platform: skipping update staging cleanup for symlink: {}",
                updates_dir.display()
            );
        }
        Ok(meta) if meta.is_dir() => {
            if let Ok(entries) = fs::read_dir(&updates_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name_str) = name.to_str() else {
                        continue;
                    };
                    if !name_str.starts_with("run-") && !name_str.starts_with("stage-") {
                        continue;
                    }
                    let path = entry.path();
                    let _ = crate::remove_path_entry(&path);
                }
            }
        }
        Ok(_) | Err(_) => {}
    }

    if let Some(install_dir) = install_dir {
        match fs::symlink_metadata(install_dir) {
            Ok(meta) if crate::metadata_is_link(&meta) => {
                eprintln!(
                    "rudis-platform: skipping backup cleanup for symlink install dir: {}",
                    install_dir.display()
                );
            }
            Ok(meta) if meta.is_dir() => {
                if let Ok(entries) = fs::read_dir(install_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let Some(name_str) = name.to_str() else {
                            continue;
                        };
                        if !is_rudis_backup_name(name_str) {
                            continue;
                        }
                        let path = entry.path();
                        let _ = crate::remove_path_entry(&path);
                    }
                }
            }
            Ok(_) | Err(_) => {}
        }
    }
}

/// Returns `true` only if `candidate` is strictly inside `<cache_dir>/updates/`,
/// contains no `..` components, and does not traverse or end at a symlink.
pub fn is_within_updates_cache(cache_dir: &Path, candidate: &Path) -> bool {
    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }

    let updates_root = cache_dir.join("updates");
    if let Ok(meta) = fs::symlink_metadata(&updates_root)
        && crate::metadata_is_link(&meta)
    {
        return false;
    }

    let canonical_root = match fs::canonicalize(&updates_root) {
        Ok(path) => path,
        Err(_) => match fs::canonicalize(cache_dir) {
            Ok(canonical_cache) => canonical_cache.join("updates"),
            Err(_) => return false,
        },
    };

    if let Ok(meta) = fs::symlink_metadata(candidate)
        && crate::metadata_is_link(&meta)
    {
        return false;
    }

    let relative = candidate
        .strip_prefix(&updates_root)
        .or_else(|_| candidate.strip_prefix(&canonical_root));
    let Ok(relative) = relative else {
        return false;
    };

    let mut current = canonical_root;
    let mut depth = 0usize;
    for component in relative.components() {
        match component {
            Component::Normal(segment) => {
                depth += 1;
                current.push(segment);
                if let Ok(meta) = fs::symlink_metadata(&current)
                    && crate::metadata_is_link(&meta)
                {
                    return false;
                }
            }
            Component::CurDir => {}
            _ => return false,
        }
    }

    depth > 0
}
