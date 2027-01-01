//! Safe auto-update staging, archive extraction, and binary header validation.

use std::collections::HashSet;
#[cfg(unix)]
use std::collections::{HashMap, VecDeque};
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
        #[cfg(unix)]
        let mut extracted_symlinks: HashMap<Vec<String>, Vec<SymlinkTargetStep>> = HashMap::new();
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
            let entry_kind = validate_zip_unix_mode(unix_mode, is_dir, &raw_name)?;

            let out_path = dest_dir.join(&enclosed);
            ensure_no_symlinks_under_dest(dest_dir, &enclosed)?;
            match entry_kind {
                ZipEntryKind::Directory => {
                    create_dir_all_tracked(&out_path, &mut created_dirs)?;
                    continue;
                }
                #[cfg(unix)]
                ZipEntryKind::Symlink => {
                    if is_disallowed_archive_symlink_path(&normalized_parts) {
                        return Err(UpdateError::InvalidArchive(format!(
                            "disallowed symlink path in archive: '{raw_name}'"
                        )));
                    }
                    if let Some(parent) = out_path.parent() {
                        create_dir_all_tracked(parent, &mut created_dirs)?;
                    }
                    let remaining = max_unpacked_bytes.saturating_sub(total_unpacked);
                    let target_limit = remaining.min(MAX_SYMLINK_TARGET_BYTES);
                    let mut target_bytes = Vec::new();
                    (&mut entry)
                        .take(target_limit.saturating_add(1))
                        .read_to_end(&mut target_bytes)
                        .map_err(|error| UpdateError::Io(error.to_string()))?;
                    let target_len = target_bytes.len() as u64;
                    if target_len > remaining {
                        return Err(UpdateError::InvalidArchive(format!(
                            "unpacked archive size exceeds limit of {max_unpacked_bytes} bytes"
                        )));
                    }
                    if target_len > MAX_SYMLINK_TARGET_BYTES {
                        return Err(UpdateError::InvalidArchive(format!(
                            "symlink target exceeds maximum length for archive entry '{raw_name}'"
                        )));
                    }
                    total_unpacked = total_unpacked.saturating_add(target_len);
                    let target_str = std::str::from_utf8(&target_bytes).map_err(|_| {
                        UpdateError::InvalidArchive(format!(
                            "symlink target is not valid UTF-8 for archive entry '{raw_name}'"
                        ))
                    })?;
                    let root_depth = app_bundle_root_depth(&normalized_parts).unwrap_or(0);
                    let target_steps = validate_relative_symlink_target_with_root_depth(
                        &normalized_parts,
                        root_depth,
                        target_str,
                        &raw_name,
                    )?;
                    std::os::unix::fs::symlink(target_str, &out_path)
                        .map_err(|error| UpdateError::Io(error.to_string()))?;
                    created_files.push(out_path.clone());
                    extracted_symlinks.insert(normalized_parts, target_steps);
                    extracted_files.push(out_path);
                    continue;
                }
                ZipEntryKind::File => {}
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

        #[cfg(unix)]
        validate_symlink_chains(&extracted_symlinks, true)?;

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

#[cfg(unix)]
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZipEntryKind {
    File,
    Directory,
    #[cfg(unix)]
    Symlink,
}

fn validate_zip_unix_mode(
    unix_mode: Option<u32>,
    is_dir: bool,
    raw_name: &str,
) -> Result<ZipEntryKind, UpdateError> {
    let Some(mode) = unix_mode else {
        return Ok(if is_dir {
            ZipEntryKind::Directory
        } else {
            ZipEntryKind::File
        });
    };
    let file_type = mode & 0o170000;
    if file_type == 0 {
        return Ok(if is_dir {
            ZipEntryKind::Directory
        } else {
            ZipEntryKind::File
        });
    }
    match (file_type, is_dir) {
        (0o100000, false) => Ok(ZipEntryKind::File),
        (0o040000, true) => Ok(ZipEntryKind::Directory),
        #[cfg(unix)]
        (0o120000, false) => Ok(ZipEntryKind::Symlink),
        _ => Err(UpdateError::InvalidArchive(format!(
            "unsupported unix file type {file_type:#o} for archive entry '{raw_name}'"
        ))),
    }
}

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SymlinkTargetStep {
    Parent,
    Normal(String),
}

#[cfg(unix)]
fn app_bundle_root_depth(entry_parts: &[String]) -> Option<usize> {
    let parent_len = entry_parts.len().saturating_sub(1);
    entry_parts[..parent_len]
        .iter()
        .rposition(|part| part.ends_with(".app"))
        .map(|idx| idx + 1)
}

#[cfg(unix)]
pub(crate) fn is_disallowed_bundle_relative_symlink(rel_parts: &[String]) -> bool {
    matches!(rel_parts, [c] if c == "contents")
        || matches!(rel_parts, [c, p] if c == "contents" && p == "info.plist")
        || (rel_parts.len() >= 2 && rel_parts[0] == "contents" && rel_parts[1] == "macos")
}

#[cfg(unix)]
fn is_disallowed_archive_symlink_path(entry_parts: &[String]) -> bool {
    if let Some(app_depth) = app_bundle_root_depth(entry_parts)
        && is_disallowed_bundle_relative_symlink(&entry_parts[app_depth..])
    {
        return true;
    }
    if entry_parts.len() == 1 && entry_parts[0].ends_with(".app") {
        return true;
    }
    if entry_parts.len() <= 2
        && entry_parts.last().is_some_and(|name| {
            matches!(
                name.as_str(),
                "rudis-desktop"
                    | "rudis-media-worker"
                    | "rudis-desktop.exe"
                    | "rudis-media-worker.exe"
            )
        })
    {
        return true;
    }
    false
}

#[cfg(unix)]
pub(crate) fn validate_bundle_symlink_target(
    rel_parts: &[String],
    target: &str,
    raw_name: &str,
) -> Result<Vec<SymlinkTargetStep>, UpdateError> {
    if is_disallowed_bundle_relative_symlink(rel_parts) {
        return Err(UpdateError::InvalidArchive(format!(
            "disallowed symlink path in app bundle: '{raw_name}'"
        )));
    }
    let root_depth = app_bundle_root_depth(rel_parts).unwrap_or(0);
    validate_relative_symlink_target_with_root_depth(rel_parts, root_depth, target, raw_name)
}

#[cfg(unix)]
fn validate_relative_symlink_target_with_root_depth(
    entry_parts: &[String],
    root_depth: usize,
    target: &str,
    raw_name: &str,
) -> Result<Vec<SymlinkTargetStep>, UpdateError> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains(':')
        || target.contains('\0')
    {
        return Err(UpdateError::InvalidArchive(format!(
            "disallowed symlink target '{target}' for archive entry '{raw_name}'"
        )));
    }

    let mut resolved: Vec<String> = entry_parts[..entry_parts.len().saturating_sub(1)].to_vec();
    if resolved.len() < root_depth {
        return Err(UpdateError::InvalidArchive(format!(
            "symlink entry '{raw_name}' is outside allowed root directory"
        )));
    }
    let mut steps = Vec::new();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if resolved.len() <= root_depth {
                    return Err(UpdateError::InvalidArchive(format!(
                        "symlink target '{target}' escapes allowed root directory for '{raw_name}'"
                    )));
                }
                resolved.pop();
                steps.push(SymlinkTargetStep::Parent);
            }
            Component::Normal(part) => {
                let segment = part.to_str().ok_or_else(|| {
                    UpdateError::InvalidArchive(format!(
                        "symlink target is not valid UTF-8 for archive entry '{raw_name}'"
                    ))
                })?;
                crate::validate_child_name(segment).map_err(|reason| {
                    UpdateError::InvalidArchive(format!(
                        "invalid symlink target segment '{segment}' in '{raw_name}': {reason}"
                    ))
                })?;
                let lower = segment.to_ascii_lowercase();
                resolved.push(lower.clone());
                steps.push(SymlinkTargetStep::Normal(lower));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(UpdateError::InvalidArchive(format!(
                    "absolute symlink target '{target}' is not allowed for '{raw_name}'"
                )));
            }
        }
    }

    if resolved.len() <= root_depth {
        return Err(UpdateError::InvalidArchive(format!(
            "symlink target '{target}' resolves to root directory for '{raw_name}'"
        )));
    }

    Ok(steps)
}

#[cfg(unix)]
pub(crate) fn validate_symlink_chains(
    symlinks: &HashMap<Vec<String>, Vec<SymlinkTargetStep>>,
    enforce_app_roots: bool,
) -> Result<(), UpdateError> {
    const MAX_SYMLINK_HOPS: usize = 16;

    for (entry_parts, initial_steps) in symlinks {
        let root_depth = if enforce_app_roots {
            app_bundle_root_depth(entry_parts).unwrap_or(0)
        } else {
            0
        };
        let mut current: Vec<String> = entry_parts[..entry_parts.len().saturating_sub(1)].to_vec();
        if current.len() < root_depth {
            return Err(UpdateError::InvalidArchive(format!(
                "symlink chain from '{}' starts outside allowed root directory",
                entry_parts.join("/")
            )));
        }
        let mut queue: VecDeque<SymlinkTargetStep> = initial_steps.iter().cloned().collect();
        let mut hops = 0usize;

        while let Some(step) = queue.pop_front() {
            match step {
                SymlinkTargetStep::Parent => {
                    if current.len() <= root_depth {
                        return Err(UpdateError::InvalidArchive(format!(
                            "symlink chain from '{}' escapes allowed root directory",
                            entry_parts.join("/")
                        )));
                    }
                    current.pop();
                }
                SymlinkTargetStep::Normal(segment) => {
                    current.push(segment);
                    if let Some(next_steps) = symlinks.get(&current) {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(UpdateError::InvalidArchive(format!(
                                "symlink chain from '{}' exceeds maximum resolution depth",
                                entry_parts.join("/")
                            )));
                        }
                        current.pop();
                        for next_step in next_steps.iter().rev() {
                            queue.push_front(next_step.clone());
                        }
                    }
                }
            }
        }

        if current.len() <= root_depth {
            return Err(UpdateError::InvalidArchive(format!(
                "symlink chain from '{}' resolves to root directory",
                entry_parts.join("/")
            )));
        }
    }

    Ok(())
}

pub(crate) fn validate_macos_app_bundle_symlinks(app_bundle: &Path) -> Result<(), UpdateError> {
    let bundle_meta = fs::symlink_metadata(app_bundle).map_err(|error| {
        UpdateError::InvalidArchive(format!(
            "app bundle {} is inaccessible: {error}",
            app_bundle.display()
        ))
    })?;
    if crate::metadata_is_link(&bundle_meta) || !bundle_meta.is_dir() {
        return Err(UpdateError::InvalidArchive(
            "app bundle must be a non-symlink directory".to_string(),
        ));
    }

    let contents_dir = app_bundle.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents_dir).map_err(|error| {
        UpdateError::InvalidArchive(format!("missing Contents in app bundle: {error}"))
    })?;
    if crate::metadata_is_link(&contents_meta) || !contents_meta.is_dir() {
        return Err(UpdateError::InvalidArchive(
            "Contents must be a non-symlink directory".to_string(),
        ));
    }

    let info_plist = contents_dir.join("Info.plist");
    let info_meta = fs::symlink_metadata(&info_plist).map_err(|error| {
        UpdateError::InvalidArchive(format!("missing Info.plist in app bundle: {error}"))
    })?;
    if crate::metadata_is_link(&info_meta) || !info_meta.file_type().is_file() {
        return Err(UpdateError::InvalidArchive(
            "Contents/Info.plist must be a regular file".to_string(),
        ));
    }

    let macos_dir = contents_dir.join("MacOS");
    let macos_meta = fs::symlink_metadata(&macos_dir).map_err(|error| {
        UpdateError::InvalidArchive(format!("missing Contents/MacOS in app bundle: {error}"))
    })?;
    if crate::metadata_is_link(&macos_meta) || !macos_meta.is_dir() {
        return Err(UpdateError::InvalidArchive(
            "Contents/MacOS must be a non-symlink directory".to_string(),
        ));
    }

    #[cfg(unix)]
    {
        let mut rel_parts = Vec::new();
        let mut symlinks = HashMap::new();
        collect_and_validate_bundle_symlinks(app_bundle, &mut rel_parts, &mut symlinks)?;
        validate_symlink_chains(&symlinks, true)?;
    }

    Ok(())
}

#[cfg(unix)]
fn collect_and_validate_bundle_symlinks(
    dir: &Path,
    rel_parts: &mut Vec<String>,
    symlinks: &mut HashMap<Vec<String>, Vec<SymlinkTargetStep>>,
) -> Result<(), UpdateError> {
    for entry in fs::read_dir(dir).map_err(|error| UpdateError::Io(error.to_string()))? {
        let entry = entry.map_err(|error| UpdateError::Io(error.to_string()))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|error| UpdateError::Io(error.to_string()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            if crate::metadata_is_link(&meta) {
                return Err(UpdateError::InvalidArchive(format!(
                    "symlink has non-UTF-8 path in app bundle: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                rel_parts.push(name.to_string_lossy().to_ascii_lowercase());
                let res = collect_and_validate_bundle_symlinks(&path, rel_parts, symlinks);
                rel_parts.pop();
                res?;
            }
            continue;
        };
        rel_parts.push(name_str.to_ascii_lowercase());
        if crate::metadata_is_link(&meta) {
            let target =
                fs::read_link(&path).map_err(|error| UpdateError::Io(error.to_string()))?;
            let target_str = target.to_str().ok_or_else(|| {
                UpdateError::InvalidArchive(format!(
                    "symlink target is not valid UTF-8 in app bundle: {}",
                    path.display()
                ))
            })?;
            let raw_name = rel_parts.join("/");
            let steps = validate_bundle_symlink_target(rel_parts, target_str, &raw_name)?;
            symlinks.insert(rel_parts.clone(), steps);
        } else if meta.is_dir() {
            collect_and_validate_bundle_symlinks(&path, rel_parts, symlinks)?;
        }
        rel_parts.pop();
    }
    Ok(())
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
    // Keep owner read/write (0o600) so staged files can always be validated, copied, and
    // cleaned up, and only grant owner execute (0o700) when an execute bit is present—never
    // widen group/other bits beyond what the archive specified.
    let mut perm_bits = (mode & 0o777) | 0o600;
    if mode & 0o111 != 0 {
        perm_bits |= 0o700;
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
                validate_macos_app_bundle_symlinks(&app_bundle)?;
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", unique_staging_token()));
            fs::create_dir_all(&path).expect("create temp test dir");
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

    fn write_zip_with_cd_modes(path: &Path, entries: &[(&str, &[u8], Option<u16>)]) {
        let file = File::create(path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        for (name, data, mode) in entries {
            let mut options = SimpleFileOptions::default();
            if let Some(m) = mode {
                options = options.unix_permissions(u32::from(*m & 0o777));
            }
            if name.ends_with('/') {
                writer.add_directory(*name, options).expect("add dir");
            } else {
                writer.start_file(*name, options).expect("start file");
                writer.write_all(data).expect("write data");
            }
        }
        writer.finish().expect("finish zip");

        let mut bytes = fs::read(path).expect("read zip");
        let mut pos = 0usize;
        let mut entry_idx = 0usize;
        while pos + 46 <= bytes.len() {
            if &bytes[pos..pos + 4] == b"PK\x01\x02" {
                let name_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
                let extra_len = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
                let comment_len = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;
                if let Some((_, _, Some(unix_mode))) = entries.get(entry_idx) {
                    bytes[pos + 5] = 3; // Unix host OS
                    bytes[pos + 40..pos + 42].copy_from_slice(&unix_mode.to_le_bytes());
                }
                entry_idx += 1;
                pos += 46 + name_len + extra_len + comment_len;
            } else {
                pos += 1;
            }
        }
        assert_eq!(entry_idx, entries.len(), "patched all CD entries");
        fs::write(path, bytes).expect("write patched zip");
    }

    #[test]
    fn extract_zip_safely_allows_internal_relative_framework_symlinks() {
        let dir = TempDir::new("rudis-zip-rel-symlink");
        let zip_path = dir.path().join("bundle.zip");
        let dest = dir.path().join("out");

        write_zip_with_cd_modes(
            &zip_path,
            &[
                (
                    "Rudis.app/Contents/Frameworks/Foo.framework/Versions/A/Foo",
                    b"framework-binary",
                    Some(0o100755),
                ),
                (
                    "Rudis.app/Contents/Frameworks/Foo.framework/Versions/Current",
                    b"A",
                    Some(0o120777),
                ),
                (
                    "Rudis.app/Contents/Frameworks/Foo.framework/Foo",
                    b"Versions/Current/Foo",
                    Some(0o120777),
                ),
            ],
        );

        extract_zip_safely(&zip_path, &dest).expect("internal relative symlinks must be allowed");

        let current_link =
            dest.join("Rudis.app/Contents/Frameworks/Foo.framework/Versions/Current");
        let top_link = dest.join("Rudis.app/Contents/Frameworks/Foo.framework/Foo");
        assert_eq!(
            fs::read_link(&current_link).expect("read Current symlink"),
            Path::new("A")
        );
        assert_eq!(
            fs::read_link(&top_link).expect("read top Foo symlink"),
            Path::new("Versions/Current/Foo")
        );
        assert_eq!(
            fs::read(&top_link).expect("read through framework symlink chain"),
            b"framework-binary"
        );
    }

    #[test]
    fn extract_zip_safely_rejects_absolute_escaping_and_chained_symlinks() {
        let dir = TempDir::new("rudis-zip-bad-symlink");

        // 1. Absolute symlink target.
        let abs_zip = dir.path().join("abs.zip");
        let abs_dest = dir.path().join("out-abs");
        write_zip_with_cd_modes(&abs_zip, &[("link", b"/etc/passwd", Some(0o120777))]);
        let err = extract_zip_safely(&abs_zip, &abs_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));
        assert!(fs::symlink_metadata(abs_dest.join("link")).is_err());

        // 2. Relative symlink escaping extraction root.
        let esc_zip = dir.path().join("esc.zip");
        let esc_dest = dir.path().join("out-esc");
        write_zip_with_cd_modes(&esc_zip, &[("sub/link", b"../../evil", Some(0o120777))]);
        let err = extract_zip_safely(&esc_zip, &esc_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));
        assert!(fs::symlink_metadata(esc_dest.join("sub/link")).is_err());

        // 3. Symlink chain that looks lexical-safe individually but escapes root when resolved.
        let chain_zip = dir.path().join("chain.zip");
        let chain_dest = dir.path().join("out-chain");
        write_zip_with_cd_modes(
            &chain_zip,
            &[
                ("a/b/l1", b"..", Some(0o120777)),
                ("a/l2", b"b/l1/../../evil", Some(0o120777)),
            ],
        );
        let err = extract_zip_safely(&chain_zip, &chain_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));
        assert!(fs::symlink_metadata(chain_dest.join("a/b/l1")).is_err());
        assert!(fs::symlink_metadata(chain_dest.join("a/l2")).is_err());

        // 4. Symlink cycle.
        let loop_zip = dir.path().join("loop.zip");
        let loop_dest = dir.path().join("out-loop");
        write_zip_with_cd_modes(
            &loop_zip,
            &[
                ("a/l1", b"l2", Some(0o120777)),
                ("a/l2", b"l1", Some(0o120777)),
            ],
        );
        let err = extract_zip_safely(&loop_zip, &loop_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));
        assert!(fs::symlink_metadata(loop_dest.join("a/l1")).is_err());
    }

    #[test]
    fn extract_zip_safely_does_not_widen_group_or_other_permissions() {
        let dir = TempDir::new("rudis-zip-perms");
        let zip_path = dir.path().join("perms.zip");
        let dest = dir.path().join("out");

        write_zip_with_cd_modes(
            &zip_path,
            &[
                ("owner-only-exec", b"bin", Some(0o100700)),
                ("other-exec-only", b"bin", Some(0o100641)),
                ("regular-644", b"txt", Some(0o100644)),
                ("zero-mode", b"txt", Some(0o100000)),
            ],
        );

        extract_zip_safely(&zip_path, &dest).expect("extract permission test zip");

        let mode_of = |name: &str| {
            fs::symlink_metadata(dest.join(name))
                .expect("stat extracted file")
                .permissions()
                .mode()
                & 0o777
        };

        assert_eq!(
            mode_of("owner-only-exec"),
            0o700,
            "0o700 must not be widened to 0o755"
        );
        assert_eq!(
            mode_of("other-exec-only"),
            0o741,
            "0o641 must not widen group/other bits to 0o755"
        );
        assert_eq!(mode_of("regular-644"), 0o644);
        assert_eq!(mode_of("zero-mode"), 0o600);
    }

    #[test]
    fn extract_zip_safely_rejects_app_bundle_escaping_and_executable_path_symlinks() {
        let dir = TempDir::new("rudis-zip-app-symlink-a2");

        // 1. Symlink inside Rudis.app that escapes Rudis.app/ (even though it stays under staging root).
        let esc_app_zip = dir.path().join("esc-app.zip");
        let esc_app_dest = dir.path().join("out-esc-app");
        write_zip_with_cd_modes(
            &esc_app_zip,
            &[(
                "Rudis.app/Contents/Resources/escape",
                b"../../../Rudis.app/Real",
                Some(0o120777),
            )],
        );
        let err = extract_zip_safely(&esc_app_zip, &esc_app_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));

        // 2. Contents/MacOS symlink escaping Rudis.app via ../../Rudis.app/Real.
        let macos_esc_zip = dir.path().join("macos-esc.zip");
        let macos_esc_dest = dir.path().join("out-macos-esc");
        write_zip_with_cd_modes(
            &macos_esc_zip,
            &[(
                "Rudis.app/Contents/MacOS",
                b"../../Rudis.app/Real",
                Some(0o120777),
            )],
        );
        let err = extract_zip_safely(&macos_esc_zip, &macos_esc_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));

        // 3. Contents/MacOS symlink staying inside Rudis.app/ must still be rejected.
        let macos_int_zip = dir.path().join("macos-int.zip");
        let macos_int_dest = dir.path().join("out-macos-int");
        write_zip_with_cd_modes(
            &macos_int_zip,
            &[(
                "Rudis.app/Contents/MacOS",
                b"Resources/RealMacOS",
                Some(0o120777),
            )],
        );
        let err = extract_zip_safely(&macos_int_zip, &macos_int_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));

        // 4. Contents symlink inside Rudis.app/ must be rejected.
        let contents_zip = dir.path().join("contents.zip");
        let contents_dest = dir.path().join("out-contents");
        write_zip_with_cd_modes(
            &contents_zip,
            &[("Rudis.app/Contents", b"RealContents", Some(0o120777))],
        );
        let err = extract_zip_safely(&contents_zip, &contents_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));

        // 5. Executable symlink inside Contents/MacOS/ must be rejected.
        let bin_zip = dir.path().join("bin.zip");
        let bin_dest = dir.path().join("out-bin");
        write_zip_with_cd_modes(
            &bin_zip,
            &[(
                "Rudis.app/Contents/MacOS/Rudis",
                b"../Resources/Rudis",
                Some(0o120777),
            )],
        );
        let err = extract_zip_safely(&bin_zip, &bin_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));

        // 6. Chained symlink inside Rudis.app/ escaping bundle root.
        let chain_zip = dir.path().join("app-chain.zip");
        let chain_dest = dir.path().join("out-app-chain");
        write_zip_with_cd_modes(
            &chain_zip,
            &[
                (
                    "Rudis.app/Contents/Resources/a/l1",
                    b"../..",
                    Some(0o120777),
                ),
                (
                    "Rudis.app/Contents/Resources/l2",
                    b"a/l1/../../outside",
                    Some(0o120777),
                ),
            ],
        );
        let err = extract_zip_safely(&chain_zip, &chain_dest).unwrap_err();
        assert!(matches!(err, UpdateError::InvalidArchive(_)));
    }

    #[test]
    fn validate_staged_payload_rejects_macos_bundle_ancestor_and_escaping_symlinks() {
        let dir = TempDir::new("rudis-stage-app-symlink-a2");
        let mut macho_arm64 = vec![0u8; 32];
        macho_arm64[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
        macho_arm64[4..8].copy_from_slice(&MACHO_CPU_TYPE_ARM64.to_le_bytes());

        // 1. Contents/MacOS is a symlink to another directory inside the bundle.
        let stage_macos_link = dir.path().join("stage-macos-link");
        let app1 = stage_macos_link.join("Rudis.app");
        let real_bin_dir = app1.join("Contents/Resources/RealMacOS");
        fs::create_dir_all(&real_bin_dir).expect("create real bin dir");
        fs::write(app1.join("Contents/Info.plist"), b"<plist/>").expect("write plist");
        fs::write(real_bin_dir.join("Rudis"), &macho_arm64).expect("write main");
        fs::write(real_bin_dir.join("rudis-media-worker"), &macho_arm64).expect("write worker");
        std::os::unix::fs::symlink("Resources/RealMacOS", app1.join("Contents/MacOS"))
            .expect("symlink MacOS");
        assert!(matches!(
            validate_staged_payload(&stage_macos_link, TargetPlatformOs::MacOsAarch64),
            Err(UpdateError::InvalidArchive(_))
        ));

        // 2. Contents is a symlink to a sibling directory inside the bundle.
        let stage_contents_link = dir.path().join("stage-contents-link");
        let app2 = stage_contents_link.join("Rudis.app");
        let real_contents = app2.join("RealContents");
        fs::create_dir_all(real_contents.join("MacOS")).expect("create real contents");
        fs::write(real_contents.join("Info.plist"), b"<plist/>").expect("write plist");
        fs::write(real_contents.join("MacOS/Rudis"), &macho_arm64).expect("write main");
        fs::write(real_contents.join("MacOS/rudis-media-worker"), &macho_arm64)
            .expect("write worker");
        std::os::unix::fs::symlink("RealContents", app2.join("Contents"))
            .expect("symlink Contents");
        assert!(matches!(
            validate_staged_payload(&stage_contents_link, TargetPlatformOs::MacOsAarch64),
            Err(UpdateError::InvalidArchive(_))
        ));

        // 3. Escaping symlink inside Contents/Resources.
        let stage_esc = dir.path().join("stage-esc");
        let app3 = stage_esc.join("Rudis.app");
        fs::create_dir_all(app3.join("Contents/MacOS")).expect("create MacOS");
        fs::create_dir_all(app3.join("Contents/Resources")).expect("create Resources");
        fs::write(app3.join("Contents/Info.plist"), b"<plist/>").expect("write plist");
        fs::write(app3.join("Contents/MacOS/Rudis"), &macho_arm64).expect("write main");
        fs::write(app3.join("Contents/MacOS/rudis-media-worker"), &macho_arm64)
            .expect("write worker");
        std::os::unix::fs::symlink("../../../outside", app3.join("Contents/Resources/escape"))
            .expect("symlink escape");
        assert!(matches!(
            validate_staged_payload(&stage_esc, TargetPlatformOs::MacOsAarch64),
            Err(UpdateError::InvalidArchive(_))
        ));
    }
}
