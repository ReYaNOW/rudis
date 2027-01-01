//! OS-specific atomic binary swap, helper CLI flows, and restart orchestration.

use crate::updater::{
    MACHO_CPU_TYPE_ARM64, MACHO_CPU_TYPE_X86_64, PE_MACHINE_AMD64, PE_MACHINE_ARM64,
    PE_MACHINE_I386, PreparedUpdate, PreparedUpdatePayload, StagedArtifactKind, TargetPlatformOs,
    UpdateError, UpdateTargetAccess, check_install_target_for_dir, extract_zip_safely,
    is_rudis_backup_name, is_within_updates_cache, read_binary_header, unique_staging_token,
    validate_macho_header, validate_macos_app_bundle_symlinks, validate_pe_header,
    validate_staged_payload, write_last_update_error_in,
};
#[cfg(unix)]
use crate::updater::{SymlinkTargetStep, validate_bundle_symlink_target, validate_symlink_chains};
#[cfg(unix)]
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const STDIN_EOF_TIMEOUT: Duration = Duration::from_secs(15);
const CLEANUP_RETRY_WINDOW: Duration = Duration::from_secs(5);
const CLEANUP_RETRY_STEP: Duration = Duration::from_millis(100);
#[cfg(windows)]
const WINDOWS_SWAP_RETRY_WINDOW: Duration = Duration::from_secs(5);
#[cfg(windows)]
const WINDOWS_SWAP_RETRY_STEP: Duration = Duration::from_millis(100);
#[cfg(target_os = "macos")]
const MACOS_OPEN_ATTEMPTS: usize = 3;
#[cfg(target_os = "macos")]
const MACOS_OPEN_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Returns `<app_paths().cache>/updates`.
pub fn staging_root() -> Result<PathBuf, UpdateError> {
    Ok(crate::app_paths().cache.join("updates"))
}

/// Checks whether the current executable's installation target can be updated in place.
pub fn check_current_install_target() -> UpdateTargetAccess {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return UpdateTargetAccess::Unsupported {
                reason: format!("failed to resolve current executable: {error}"),
            };
        }
    };

    #[cfg(target_os = "macos")]
    {
        if exe.to_string_lossy().contains("/AppTranslocation/") {
            return UpdateTargetAccess::Unsupported {
                reason: "Приложение запущено из AppTranslocation. Переместите Rudis.app в папку Программы и запустите снова.".to_string(),
            };
        }
        match detect_macos_app_bundle(&exe) {
            Ok(Some(app_bundle)) => {
                let Some(parent_dir) = app_bundle.parent() else {
                    return UpdateTargetAccess::Unsupported {
                        reason: "app bundle has no parent directory".to_string(),
                    };
                };
                if let Err(error) =
                    ensure_non_symlink_dir(parent_dir, "app bundle parent directory")
                {
                    return UpdateTargetAccess::Unsupported {
                        reason: error.to_string(),
                    };
                }
                let parent_access = check_install_target_for_dir(parent_dir);
                if parent_access != UpdateTargetAccess::Writable {
                    return parent_access;
                }
                return check_macos_bundle_rename_access(&app_bundle, parent_dir);
            }
            Ok(None) => {}
            Err(error) => {
                return UpdateTargetAccess::Unsupported {
                    reason: error.to_string(),
                };
            }
        }
    }

    if let Err(error) = ensure_non_symlink_executable_and_parent(&exe) {
        return UpdateTargetAccess::Unsupported {
            reason: error.to_string(),
        };
    }

    let resolved = fs::canonicalize(&exe).unwrap_or(exe);
    let Some(install_dir) = resolved.parent() else {
        return UpdateTargetAccess::Unsupported {
            reason: "current executable has no parent directory".to_string(),
        };
    };
    check_install_target_for_dir(install_dir)
}

fn detect_macos_app_bundle(exe: &Path) -> Result<Option<PathBuf>, UpdateError> {
    let Some(macos_dir) = exe.parent() else {
        return Ok(None);
    };
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return Ok(None);
    }
    let Some(contents_dir) = macos_dir.parent() else {
        return Ok(None);
    };
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return Ok(None);
    }
    let Some(app_bundle) = contents_dir.parent() else {
        return Ok(None);
    };
    let is_app = app_bundle
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".app"));
    if !is_app {
        return Ok(None);
    }

    let check_bundle_dir = |path: &Path, label: &str| -> Result<bool, UpdateError> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if crate::metadata_is_link(&meta) {
                    return Err(UpdateError::PermissionDenied(format!(
                        "{label} must not be a symlink: {}",
                        path.display()
                    )));
                }
                Ok(meta.is_dir())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(UpdateError::Io(format!(
                "failed to inspect {label} {}: {error}",
                path.display()
            ))),
        }
    };

    if !check_bundle_dir(app_bundle, "app bundle")? {
        return Ok(None);
    }
    if !check_bundle_dir(contents_dir, "app bundle Contents directory")? {
        return Ok(None);
    }
    if !check_bundle_dir(macos_dir, "app bundle Contents/MacOS directory")? {
        return Ok(None);
    }

    let info_plist = contents_dir.join("Info.plist");
    match fs::symlink_metadata(&info_plist) {
        Ok(meta) => {
            if crate::metadata_is_link(&meta) {
                return Err(UpdateError::PermissionDenied(format!(
                    "app bundle Info.plist must not be a symlink: {}",
                    info_plist.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Ok(None);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(UpdateError::Io(format!(
                "failed to inspect app bundle Info.plist {}: {error}",
                info_plist.display()
            )));
        }
    }

    match fs::symlink_metadata(exe) {
        Ok(meta) => {
            if crate::metadata_is_link(&meta) {
                return Err(UpdateError::PermissionDenied(format!(
                    "app bundle executable must not be a symlink: {}",
                    exe.display()
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(UpdateError::Io(format!(
                "failed to inspect app bundle executable {}: {error}",
                exe.display()
            )));
        }
    }

    Ok(Some(app_bundle.to_path_buf()))
}

fn ensure_non_symlink_executable_and_parent(current_exe: &Path) -> Result<&Path, UpdateError> {
    let parent_dir = current_exe.parent().ok_or_else(|| {
        UpdateError::UnsupportedInstall("current executable has no parent directory".to_string())
    })?;
    ensure_non_symlink_dir(parent_dir, "current executable parent directory")?;
    ensure_non_symlink_file(current_exe, "current executable")?;
    Ok(parent_dir)
}

#[cfg(target_os = "macos")]
fn check_macos_bundle_rename_access(app_bundle: &Path, parent_dir: &Path) -> UpdateTargetAccess {
    use std::os::unix::fs::MetadataExt;

    let Ok(parent_meta) = fs::metadata(parent_dir) else {
        return UpdateTargetAccess::ReadOnlyRequiresElevation {
            install_dir: app_bundle.to_path_buf(),
        };
    };
    let sticky_bit = parent_meta.mode() & 0o1000 != 0;
    if !sticky_bit {
        return UpdateTargetAccess::Writable;
    }
    let euid = unsafe { libc::geteuid() };
    if euid == 0 || parent_meta.uid() == euid {
        return UpdateTargetAccess::Writable;
    }
    let bundle_owned = fs::symlink_metadata(app_bundle)
        .map(|meta| meta.uid() == euid)
        .unwrap_or(false);
    if bundle_owned {
        UpdateTargetAccess::Writable
    } else {
        UpdateTargetAccess::ReadOnlyRequiresElevation {
            install_dir: app_bundle.to_path_buf(),
        }
    }
}

fn check_macos_app_bundle_access(app_bundle: &Path, parent_dir: &Path) -> UpdateTargetAccess {
    let parent_access = check_install_target_for_dir(parent_dir);
    if parent_access != UpdateTargetAccess::Writable {
        return parent_access;
    }
    #[cfg(target_os = "macos")]
    {
        check_macos_bundle_rename_access(app_bundle, parent_dir)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_bundle;
        UpdateTargetAccess::Writable
    }
}

/// Prepares a downloaded update archive or installer for restart.
///
/// On Linux (and bare macOS binaries), performs the atomic binary swap in place
/// before returning `PreparedUpdatePayload::Linux`. On Windows and macOS `.app`,
/// stages the validated payload and helper executable for `finalize_and_restart`.
pub fn prepare_update(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
) -> Result<PreparedUpdate, UpdateError> {
    let target = TargetPlatformOs::current().ok_or_else(|| {
        UpdateError::UnsupportedInstall("unsupported target platform for auto-update".to_string())
    })?;

    match target {
        TargetPlatformOs::LinuxX86_64 | TargetPlatformOs::LinuxAarch64 => {
            prepare_linux_like_update(staged_archive, kind, version, target)
        }
        TargetPlatformOs::WindowsX86_64 | TargetPlatformOs::WindowsAarch64 => {
            prepare_windows_update(staged_archive, kind, version, target)
        }
        TargetPlatformOs::MacOsAarch64 | TargetPlatformOs::MacOsX86_64 => {
            prepare_macos_update(staged_archive, kind, version, target)
        }
    }
}

fn prepare_linux_like_update(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
) -> Result<PreparedUpdate, UpdateError> {
    let current_exe = std::env::current_exe()
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let cache_dir = crate::app_paths().cache;
    prepare_linux_update_in(
        staged_archive,
        kind,
        version,
        target,
        &current_exe,
        &cache_dir,
    )
}

/// Testable Linux/Unix in-place update preparation using explicit executable and cache paths.
pub fn prepare_linux_update_in(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
    current_exe: &Path,
    cache_dir: &Path,
) -> Result<PreparedUpdate, UpdateError> {
    if kind != StagedArtifactKind::ZipArchive {
        return Err(UpdateError::UnsupportedInstall(
            "only zip archives are supported on this platform".to_string(),
        ));
    }

    ensure_non_symlink_executable_and_parent(current_exe)?;

    // Fix canonical_exe ONCE before any rename (after rename /proc/self/exe becomes "(deleted)").
    let canonical_exe = fs::canonicalize(current_exe)
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let install_dir = canonical_exe.parent().ok_or_else(|| {
        UpdateError::UnsupportedInstall("current executable has no parent directory".to_string())
    })?;
    let main_name = canonical_exe.file_name().ok_or_else(|| {
        UpdateError::UnsupportedInstall("current executable has no file name".to_string())
    })?;

    ensure_dir_writable(install_dir)?;

    let stage_dir = cache_dir
        .join("updates")
        .join(format!("stage-{}", unique_staging_token()));
    let result = (|| {
        extract_zip_safely(staged_archive, &stage_dir)?;
        let staged = validate_staged_payload(&stage_dir, target)?;
        swap_linux_binaries_in_dir(
            install_dir,
            main_name,
            &staged.main_binary,
            &staged.media_worker,
        )?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    result?;
    cleanup_consumed_archive_dir_in(cache_dir, staged_archive);

    Ok(PreparedUpdate {
        version: version.to_string(),
        payload: PreparedUpdatePayload::Linux { canonical_exe },
    })
}

fn prepare_windows_update(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
) -> Result<PreparedUpdate, UpdateError> {
    let current_exe = std::env::current_exe()
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let cache_dir = crate::app_paths().cache;
    prepare_windows_update_in(
        staged_archive,
        kind,
        version,
        target,
        &current_exe,
        &cache_dir,
    )
}

/// Testable Windows update staging using explicit executable and cache paths.
pub fn prepare_windows_update_in(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
    current_exe: &Path,
    cache_dir: &Path,
) -> Result<PreparedUpdate, UpdateError> {
    let parent_dir = ensure_non_symlink_executable_and_parent(current_exe)?;
    let install_dir = crate::canonicalize_or_absolutize(parent_dir);

    let stage_dir = cache_dir
        .join("updates")
        .join(format!("stage-{}", unique_staging_token()));

    let outcome = match kind {
        StagedArtifactKind::ZipArchive => {
            ensure_dir_writable(&install_dir)?;
            (|| {
                extract_zip_safely(staged_archive, &stage_dir)?;
                let staged = validate_staged_payload(&stage_dir, target)?;
                let io = |e: io::Error| UpdateError::Io(e.to_string());
                let helper_exe = stage_dir.join("rudis-desktop.exe");
                let staged_worker = stage_dir.join("rudis-media-worker.exe");
                if staged.main_binary != helper_exe {
                    fs::copy(&staged.main_binary, &helper_exe).map_err(io)?;
                }
                if staged.media_worker != staged_worker {
                    fs::copy(&staged.media_worker, &staged_worker).map_err(io)?;
                }
                Ok(PreparedUpdatePayload::Windows {
                    helper_exe,
                    args: vec![
                        OsString::from("--apply-update"),
                        OsString::from("--wait-stdin"),
                        OsString::from("--source-dir"),
                        stage_dir.as_os_str().to_os_string(),
                        OsString::from("--target-dir"),
                        install_dir.as_os_str().to_os_string(),
                        OsString::from("--relaunch"),
                    ],
                    stage_dir: stage_dir.clone(),
                    kind,
                })
            })()
        }
        StagedArtifactKind::WindowsInstaller => stage_windows_installer(
            staged_archive,
            &stage_dir,
            current_exe,
            &install_dir,
            target,
        ),
    };

    let payload = match outcome {
        Ok(payload) => payload,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(error);
        }
    };
    cleanup_consumed_archive_dir_in(cache_dir, staged_archive);
    Ok(PreparedUpdate {
        version: version.to_string(),
        payload,
    })
}

fn stage_windows_installer(
    staged_archive: &Path,
    stage_dir: &Path,
    current_exe: &Path,
    install_dir: &Path,
    target: TargetPlatformOs,
) -> Result<PreparedUpdatePayload, UpdateError> {
    ensure_non_symlink_executable_and_parent(current_exe)?;
    validate_windows_installer_file(staged_archive, target)?;
    fs::create_dir_all(stage_dir).map_err(|e| UpdateError::Io(e.to_string()))?;
    let staged_installer = stage_dir.join("rudis-setup.exe");
    fs::copy(staged_archive, &staged_installer).map_err(|e| UpdateError::Io(e.to_string()))?;
    let helper_exe = stage_dir.join("rudis-desktop.exe");
    fs::copy(current_exe, &helper_exe).map_err(|e| UpdateError::Io(e.to_string()))?;
    Ok(PreparedUpdatePayload::Windows {
        helper_exe,
        args: vec![
            OsString::from("--apply-installer"),
            OsString::from("--wait-stdin"),
            OsString::from("--installer"),
            staged_installer.into_os_string(),
            OsString::from("--target-dir"),
            install_dir.as_os_str().to_os_string(),
            OsString::from("--relaunch"),
        ],
        stage_dir: stage_dir.to_path_buf(),
        kind: StagedArtifactKind::WindowsInstaller,
    })
}

fn prepare_macos_update(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
) -> Result<PreparedUpdate, UpdateError> {
    let current_exe = std::env::current_exe()
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let cache_dir = crate::app_paths().cache;
    prepare_macos_update_in(
        staged_archive,
        kind,
        version,
        target,
        &current_exe,
        &cache_dir,
    )
}

/// Testable macOS update preparation using explicit executable and cache paths.
pub fn prepare_macos_update_in(
    staged_archive: &Path,
    kind: StagedArtifactKind,
    version: &str,
    target: TargetPlatformOs,
    current_exe: &Path,
    cache_dir: &Path,
) -> Result<PreparedUpdate, UpdateError> {
    if kind != StagedArtifactKind::ZipArchive {
        return Err(UpdateError::UnsupportedInstall(
            "only zip archives are supported on macOS".to_string(),
        ));
    }

    if let Some(app_bundle) = detect_macos_app_bundle(current_exe)? {
        if current_exe.to_string_lossy().contains("/AppTranslocation/") {
            return Err(UpdateError::UnsupportedInstall(
                "Приложение запущено из AppTranslocation. Переместите Rudis.app в папку Программы и запустите снова.".to_string(),
            ));
        }

        let parent_dir = app_bundle.parent().ok_or_else(|| {
            UpdateError::UnsupportedInstall("app bundle has no parent directory".to_string())
        })?;
        ensure_non_symlink_dir(parent_dir, "app bundle parent directory")?;
        match check_macos_app_bundle_access(&app_bundle, parent_dir) {
            UpdateTargetAccess::Writable => {}
            UpdateTargetAccess::ReadOnlyRequiresElevation { install_dir } => {
                return Err(UpdateError::PermissionDenied(format!(
                    "installation target is not writable: {}",
                    install_dir.display()
                )));
            }
            UpdateTargetAccess::Unsupported { reason } => {
                return Err(UpdateError::UnsupportedInstall(reason));
            }
        }

        let updates_root = cache_dir.join("updates");
        let stage_dir = updates_root.join(format!("stage-{}", unique_staging_token()));
        let new_app = parent_dir.join(format!(".Rudis.app.new.{}", std::process::id()));

        let outcome = (|| {
            extract_zip_safely(staged_archive, &stage_dir)?;
            let staged = validate_staged_payload(&stage_dir, target)?;
            ensure_unix_executable(&staged.main_binary)?;
            ensure_unix_executable(&staged.media_worker)?;
            let extracted_app = staged.app_bundle.ok_or_else(|| {
                UpdateError::InvalidArchive(
                    "expected macOS .app bundle inside update archive".to_string(),
                )
            })?;
            if crate::path_entry_exists(&new_app) {
                let _ = fs::remove_dir_all(&new_app);
            }
            move_directory_across_fs(&extracted_app, &new_app)?;
            #[cfg(target_os = "macos")]
            clear_macos_quarantine_xattrs(&new_app);
            Ok(())
        })();

        let _ = fs::remove_dir_all(&stage_dir);
        if let Err(error) = outcome {
            let _ = fs::remove_dir_all(&new_app);
            return Err(error);
        }
        cleanup_consumed_archive_dir_in(cache_dir, staged_archive);

        let helper_exe = new_app.join("Contents").join("MacOS").join("Rudis");
        return Ok(PreparedUpdate {
            version: version.to_string(),
            payload: PreparedUpdatePayload::MacOsApp {
                helper_exe,
                new_app,
                app_bundle,
            },
        });
    }

    prepare_linux_update_in(
        staged_archive,
        kind,
        version,
        target,
        current_exe,
        cache_dir,
    )
}

#[cfg(unix)]
fn ensure_unix_executable(path: &Path) -> Result<(), UpdateError> {
    use std::os::unix::fs::PermissionsExt;

    let meta = fs::symlink_metadata(path).map_err(|error| UpdateError::Io(error.to_string()))?;
    if crate::metadata_is_link(&meta) || !meta.file_type().is_file() {
        return Err(UpdateError::InvalidBinary(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    let mode = meta.permissions().mode();
    if mode & 0o100 == 0 {
        fs::set_permissions(path, fs::Permissions::from_mode((mode & 0o777) | 0o755))
            .map_err(|error| UpdateError::Io(error.to_string()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_unix_executable(_path: &Path) -> Result<(), UpdateError> {
    Ok(())
}

fn move_directory_across_fs(source: &Path, destination: &Path) -> Result<(), UpdateError> {
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if crate::is_cross_device_error(&error) => {
            copy_dir_recursive(source, destination)?;
            let _ = fs::remove_dir_all(source);
            Ok(())
        }
        Err(error) => Err(UpdateError::Io(error.to_string())),
    }
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), UpdateError> {
    #[cfg(unix)]
    {
        let mut rel_parts = Vec::new();
        let mut copied_symlinks = HashMap::new();
        copy_dir_recursive_unix(source, destination, &mut rel_parts, &mut copied_symlinks)?;
        validate_symlink_chains(&copied_symlinks, true)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(destination).map_err(|error| UpdateError::Io(error.to_string()))?;
        for entry in fs::read_dir(source).map_err(|error| UpdateError::Io(error.to_string()))? {
            let entry = entry.map_err(|error| UpdateError::Io(error.to_string()))?;
            let src_path = entry.path();
            let dst_path = destination.join(entry.file_name());
            let meta = fs::symlink_metadata(&src_path)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            if crate::metadata_is_link(&meta) {
                return Err(UpdateError::InvalidArchive(format!(
                    "unexpected symlink during app bundle staging: {}",
                    src_path.display()
                )));
            }
            if meta.is_dir() {
                copy_dir_recursive(&src_path, &dst_path)?;
            } else if meta.file_type().is_file() {
                fs::copy(&src_path, &dst_path)
                    .map_err(|error| UpdateError::Io(error.to_string()))?;
                let _ = fs::set_permissions(&dst_path, meta.permissions());
            } else {
                return Err(UpdateError::InvalidArchive(format!(
                    "unexpected special file during app bundle staging: {}",
                    src_path.display()
                )));
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn copy_dir_recursive_unix(
    source: &Path,
    destination: &Path,
    rel_parts: &mut Vec<String>,
    copied_symlinks: &mut HashMap<Vec<String>, Vec<SymlinkTargetStep>>,
) -> Result<(), UpdateError> {
    fs::create_dir_all(destination).map_err(|error| UpdateError::Io(error.to_string()))?;
    for entry in fs::read_dir(source).map_err(|error| UpdateError::Io(error.to_string()))? {
        let entry = entry.map_err(|error| UpdateError::Io(error.to_string()))?;
        let src_path = entry.path();
        let file_name = entry.file_name();
        let dst_path = destination.join(&file_name);
        let meta =
            fs::symlink_metadata(&src_path).map_err(|error| UpdateError::Io(error.to_string()))?;

        let lower_name = match file_name.to_str() {
            Some(name) => name.to_ascii_lowercase(),
            None if crate::metadata_is_link(&meta) => {
                return Err(UpdateError::InvalidArchive(format!(
                    "symlink has non-UTF-8 path during app bundle staging: {}",
                    src_path.display()
                )));
            }
            None => file_name.to_string_lossy().to_ascii_lowercase(),
        };

        rel_parts.push(lower_name);
        let step_result = if crate::metadata_is_link(&meta) {
            let target =
                fs::read_link(&src_path).map_err(|error| UpdateError::Io(error.to_string()))?;
            let target_str = target.to_str().ok_or_else(|| {
                UpdateError::InvalidArchive(format!(
                    "symlink target is not valid UTF-8 during app bundle staging: {}",
                    src_path.display()
                ))
            })?;
            let raw_name = rel_parts.join("/");
            let steps = validate_bundle_symlink_target(rel_parts, target_str, &raw_name)?;
            std::os::unix::fs::symlink(&target, &dst_path)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            copied_symlinks.insert(rel_parts.clone(), steps);
            Ok(())
        } else if meta.is_dir() {
            copy_dir_recursive_unix(&src_path, &dst_path, rel_parts, copied_symlinks)
        } else if meta.file_type().is_file() {
            fs::copy(&src_path, &dst_path).map_err(|error| UpdateError::Io(error.to_string()))?;
            let _ = fs::set_permissions(&dst_path, meta.permissions());
            Ok(())
        } else {
            Err(UpdateError::InvalidArchive(format!(
                "unexpected special file during app bundle staging: {}",
                src_path.display()
            )))
        };
        rel_parts.pop();
        step_result?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clear_macos_quarantine_xattrs(app_bundle: &Path) {
    let targets = [
        app_bundle.to_path_buf(),
        app_bundle.join("Contents").join("MacOS").join("Rudis"),
        app_bundle
            .join("Contents")
            .join("MacOS")
            .join("rudis-media-worker"),
    ];
    for target in targets {
        remove_quarantine_xattr(&target);
    }
}

#[cfg(target_os = "macos")]
fn remove_quarantine_xattr(path: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let attr = b"com.apple.quarantine\0";
    unsafe {
        let _ = libc::removexattr(c_path.as_ptr(), attr.as_ptr().cast(), 0);
    }
}

fn ensure_dir_writable(dir: &Path) -> Result<(), UpdateError> {
    match check_install_target_for_dir(dir) {
        UpdateTargetAccess::Writable => Ok(()),
        UpdateTargetAccess::ReadOnlyRequiresElevation { install_dir } => {
            Err(UpdateError::PermissionDenied(format!(
                "installation directory is not writable: {}",
                install_dir.display()
            )))
        }
        UpdateTargetAccess::Unsupported { reason } => Err(UpdateError::UnsupportedInstall(reason)),
    }
}

fn cleanup_consumed_archive_dir_in(cache_dir: &Path, staged_archive: &Path) {
    if let Some(parent) = staged_archive.parent()
        && parent
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("run-"))
        && is_within_updates_cache(cache_dir, parent)
    {
        let _ = fs::remove_dir_all(parent);
        return;
    }
    if is_within_updates_cache(cache_dir, staged_archive) {
        let _ = fs::remove_file(staged_archive);
    }
}

fn record_last_update_error(message: &str) {
    let state_dir = crate::app_paths().state;
    record_last_update_error_in(&state_dir, message);
}

fn record_last_update_error_in(state_dir: &Path, message: &str) {
    let _ = write_last_update_error_in(state_dir, message);
}

/// Finalizes a prepared update after all GUI, OpenGL, media, and core resources have been dropped.
pub fn finalize_and_restart(prepared: PreparedUpdate) -> Result<(), UpdateError> {
    match prepared.payload {
        PreparedUpdatePayload::Linux { canonical_exe } => finalize_linux_exec(&canonical_exe),
        PreparedUpdatePayload::Windows {
            helper_exe, args, ..
        } => spawn_helper_with_exit_pipe(&helper_exe, &args),
        PreparedUpdatePayload::MacOsApp {
            helper_exe,
            new_app,
            app_bundle,
        } => {
            let args = vec![
                OsString::from("--apply-update"),
                OsString::from("--wait-stdin"),
                OsString::from("--source-dir"),
                new_app.into_os_string(),
                OsString::from("--target-dir"),
                app_bundle.into_os_string(),
                OsString::from("--relaunch"),
            ];
            spawn_helper_with_exit_pipe(&helper_exe, &args)
        }
    }
}

fn spawn_helper_with_exit_pipe(helper_exe: &Path, args: &[OsString]) -> Result<(), UpdateError> {
    let (read_end, write_end) = std::io::pipe().map_err(|error| {
        let message = format!("failed to create update helper pipe: {error}");
        record_last_update_error(&message);
        UpdateError::HelperFailed(message)
    })?;

    let mut command = Command::new(helper_exe);
    command.args(args);

    match crate::spawn_detached_with_stdin(&mut command, Stdio::from(read_end)) {
        Ok(_pid) => {
            // Keep write_end alive until this process exits so the OS delivers EOF to the helper
            // strictly after the parent terminates. Only forget after spawn succeeds.
            std::mem::forget(write_end);
            Ok(())
        }
        Err(error) => {
            drop(write_end);
            let message = format!(
                "failed to launch update helper {}: {error}",
                helper_exe.display()
            );
            record_last_update_error(&message);
            Err(UpdateError::HelperFailed(message))
        }
    }
}

#[cfg(unix)]
fn finalize_linux_exec(canonical_exe: &Path) -> Result<(), UpdateError> {
    use std::os::unix::process::CommandExt;

    set_cloexec_from_fd3();
    let error = Command::new(canonical_exe).exec();
    let message = format!(
        "failed to exec updated binary {}: {error}",
        canonical_exe.display()
    );
    record_last_update_error(&message);
    Err(UpdateError::Io(message))
}

#[cfg(not(unix))]
fn finalize_linux_exec(_canonical_exe: &Path) -> Result<(), UpdateError> {
    let message = "Linux exec restart is only supported on Unix platforms".to_string();
    record_last_update_error(&message);
    Err(UpdateError::UnsupportedInstall(message))
}

#[cfg(unix)]
fn set_cloexec_from_fd3() {
    #[cfg(target_os = "linux")]
    {
        // CLOSE_RANGE_CLOEXEC = 1 << 2 = 4. Using raw syscall for compatibility with glibc < 2.34.
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                !0u32 as libc::c_uint,
                CLOSE_RANGE_CLOEXEC,
            )
        };
        if rc == 0 {
            return;
        }
    }

    let fd_dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    let Ok(entries) = fs::read_dir(fd_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(fd) = name.parse::<libc::c_int>() else {
            continue;
        };
        if fd < 3 {
            continue;
        }
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Atomically replaces `rudis-media-worker` and `main_name` inside `install_dir` on Linux/Unix,
/// using hard-link backups (with copy fallback) and rolling back the first rename if the second fails.
pub fn swap_linux_binaries_in_dir(
    install_dir: &Path,
    main_name: &OsStr,
    new_main: &Path,
    new_worker: &Path,
) -> Result<(), UpdateError> {
    swap_linux_binaries_in_dir_with_rename(
        install_dir,
        main_name,
        new_main,
        new_worker,
        |src, dst| fs::rename(src, dst),
    )
}

fn swap_linux_binaries_in_dir_with_rename<F>(
    install_dir: &Path,
    main_name: &OsStr,
    new_main: &Path,
    new_worker: &Path,
    mut rename: F,
) -> Result<(), UpdateError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let pid = std::process::id();
    let target_main = install_dir.join(main_name);
    let target_worker = install_dir.join("rudis-media-worker");
    let staged_worker = install_dir.join(format!(".rudis-media-worker.new.{pid}"));
    let staged_main = install_dir.join(format!(".rudis-desktop.new.{pid}"));
    let backup_worker = install_dir.join(format!(".rudis-media-worker.bak.{pid}"));
    let backup_main = install_dir.join(format!(".rudis-desktop.bak.{pid}"));

    let _ = fs::remove_file(&staged_worker);
    let _ = fs::remove_file(&staged_main);
    let _ = fs::remove_file(&backup_worker);
    let _ = fs::remove_file(&backup_main);

    if let Err(error) = copy_executable_and_sync(new_worker, &staged_worker) {
        let _ = fs::remove_file(&staged_worker);
        return Err(error);
    }
    if let Err(error) = copy_executable_and_sync(new_main, &staged_main) {
        let _ = fs::remove_file(&staged_worker);
        let _ = fs::remove_file(&staged_main);
        return Err(error);
    }

    let had_old_worker = match create_file_backup_no_rename(&target_worker, &backup_worker) {
        Ok(existed) => existed,
        Err(error) => {
            let _ = fs::remove_file(&staged_worker);
            let _ = fs::remove_file(&staged_main);
            let _ = fs::remove_file(&backup_worker);
            return Err(error);
        }
    };

    // Only back up target_main when it is an existing regular file; if it is a non-file
    // (e.g. directory), let the second rename fail and exercise worker rollback.
    let had_main_backup = match fs::symlink_metadata(&target_main) {
        Ok(meta) if meta.file_type().is_file() => {
            match create_file_backup_no_rename(&target_main, &backup_main) {
                Ok(existed) => existed,
                Err(error) => {
                    let _ = fs::remove_file(&staged_worker);
                    let _ = fs::remove_file(&staged_main);
                    let _ = fs::remove_file(&backup_worker);
                    let _ = fs::remove_file(&backup_main);
                    return Err(error);
                }
            }
        }
        _ => false,
    };

    if let Err(error) = rename(&staged_worker, &target_worker) {
        let _ = fs::remove_file(&staged_worker);
        let _ = fs::remove_file(&staged_main);
        let _ = fs::remove_file(&backup_worker);
        if had_main_backup {
            let _ = fs::remove_file(&backup_main);
        }
        return Err(UpdateError::Io(format!(
            "failed to replace rudis-media-worker: {error}"
        )));
    }

    if let Err(error) = rename(&staged_main, &target_main) {
        let _ = fs::remove_file(&staged_main);
        if had_main_backup {
            let _ = fs::remove_file(&backup_main);
        }
        // Roll back the first rename immediately. If rollback fails, preserve backup_worker
        // under an emergency `.rollback-backup.<pid>` name excluded from startup cleanup
        // and surface the rollback error instead of silently deleting the backup.
        if had_old_worker {
            if let Err(rollback_error) = rename(&backup_worker, &target_worker) {
                let emergency_backup =
                    install_dir.join(format!(".rudis-media-worker.rollback-backup.{pid}"));
                let preserved = match rename(&backup_worker, &emergency_backup) {
                    Ok(()) => emergency_backup,
                    Err(_) => backup_worker,
                };
                return Err(UpdateError::Io(format!(
                    "failed to replace main executable: {error}; rollback of rudis-media-worker from {} failed: {rollback_error}",
                    preserved.display()
                )));
            }
        } else if let Err(rollback_error) = fs::remove_file(&target_worker)
            && rollback_error.kind() != io::ErrorKind::NotFound
        {
            return Err(UpdateError::Io(format!(
                "failed to replace main executable: {error}; rollback removal of rudis-media-worker failed: {rollback_error}"
            )));
        }
        let _ = fs::remove_file(&backup_worker);
        return Err(UpdateError::Io(format!(
            "failed to replace main executable: {error}"
        )));
    }

    let _ = fs::remove_file(&backup_worker);
    if had_main_backup {
        let _ = fs::remove_file(&backup_main);
    }
    sync_directory_best_effort(install_dir);
    Ok(())
}

fn copy_executable_and_sync(source: &Path, destination: &Path) -> Result<(), UpdateError> {
    let mut src = File::open(source).map_err(|error| UpdateError::Io(error.to_string()))?;
    let mut dst = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)
        .map_err(|error| UpdateError::Io(error.to_string()))?;
    io::copy(&mut src, &mut dst).map_err(|error| UpdateError::Io(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dst.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|error| UpdateError::Io(error.to_string()))?;
    }
    dst.sync_all()
        .map_err(|error| UpdateError::Io(error.to_string()))?;
    Ok(())
}

fn create_file_backup_no_rename(source: &Path, backup: &Path) -> Result<bool, UpdateError> {
    match fs::hard_link(source, backup) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => match fs::copy(source, backup) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(UpdateError::Io(format!(
                "failed to back up {} to {}: {error}",
                source.display(),
                backup.display()
            ))),
        },
    }
}

#[cfg(unix)]
fn sync_directory_best_effort(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_directory_best_effort(_dir: &Path) {}

/// Blocks until `reader` reaches EOF or `timeout` elapses.
pub fn wait_for_stdin_eof(
    mut reader: impl Read + Send + 'static,
    timeout: Duration,
) -> Result<(), UpdateError> {
    let (tx, rx) = mpsc::channel::<io::Result<()>>();
    let _handle = thread::Builder::new()
        .name("rudis-update-stdin-wait".to_string())
        .spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Ok(()));
                        break;
                    }
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        break;
                    }
                }
            }
        })
        .map_err(|error| {
            UpdateError::HelperFailed(format!("failed to spawn stdin waiter thread: {error}"))
        })?;

    match rx.recv_timeout(timeout) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(UpdateError::HelperFailed(format!(
            "error waiting for parent stdin EOF: {error}"
        ))),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(UpdateError::HelperFailed(format!(
            "timed out after {} ms waiting for parent process to exit",
            timeout.as_millis()
        ))),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(UpdateError::HelperFailed(
            "stdin waiter thread disconnected before EOF".to_string(),
        )),
    }
}

/// Validates `--apply-update` paths strictly according to §6.3 of the design spec.
pub fn validate_apply_update_paths(
    target_os: TargetPlatformOs,
    current_exe: &Path,
    cache_dir: &Path,
    source_dir: &Path,
    target_dir: &Path,
) -> Result<(), UpdateError> {
    ensure_no_parent_dir_component(source_dir, "source_dir")?;
    ensure_no_parent_dir_component(target_dir, "target_dir")?;
    ensure_non_symlink_dir(source_dir, "source_dir")?;
    ensure_non_symlink_dir(target_dir, "target_dir")?;

    match target_os {
        TargetPlatformOs::WindowsX86_64 | TargetPlatformOs::WindowsAarch64 => {
            if !is_within_updates_cache(cache_dir, source_dir) {
                return Err(UpdateError::PermissionDenied(format!(
                    "source_dir is outside updates cache: {}",
                    source_dir.display()
                )));
            }
            let exe_parent = current_exe.parent().ok_or_else(|| {
                UpdateError::PermissionDenied("current_exe has no parent directory".to_string())
            })?;
            let canonical_source =
                fs::canonicalize(source_dir).map_err(|error| UpdateError::Io(error.to_string()))?;
            let canonical_exe_parent =
                fs::canonicalize(exe_parent).map_err(|error| UpdateError::Io(error.to_string()))?;
            if canonical_source != canonical_exe_parent {
                return Err(UpdateError::PermissionDenied(
                    "source_dir must match current_exe parent directory".to_string(),
                ));
            }
            ensure_non_symlink_file(&target_dir.join("rudis-desktop.exe"), "target executable")?;
            validate_staged_payload(source_dir, target_os)?;
            Ok(())
        }
        TargetPlatformOs::MacOsAarch64 | TargetPlatformOs::MacOsX86_64 => {
            let target_is_app = target_dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".app"));
            if !target_is_app {
                return Err(UpdateError::PermissionDenied(
                    "macOS target_dir must be a .app bundle".to_string(),
                ));
            }
            ensure_non_symlink_dir(&target_dir.join("Contents"), "target Contents")?;
            ensure_non_symlink_file(
                &target_dir.join("Contents").join("Info.plist"),
                "target Contents/Info.plist",
            )?;

            let source_name = source_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !source_name.starts_with(".Rudis.app.new.") {
                return Err(UpdateError::PermissionDenied(
                    "macOS source_dir must start with .Rudis.app.new.".to_string(),
                ));
            }

            let source_parent = source_dir.parent().ok_or_else(|| {
                UpdateError::PermissionDenied("source_dir has no parent".to_string())
            })?;
            let target_parent = target_dir.parent().ok_or_else(|| {
                UpdateError::PermissionDenied("target_dir has no parent".to_string())
            })?;
            let canonical_source_parent = fs::canonicalize(source_parent)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            let canonical_target_parent = fs::canonicalize(target_parent)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
            if canonical_source_parent != canonical_target_parent {
                return Err(UpdateError::PermissionDenied(
                    "macOS source_dir and target_dir must share the same parent directory"
                        .to_string(),
                ));
            }

            ensure_non_symlink_dir(&source_dir.join("Contents"), "source Contents")?;
            ensure_non_symlink_file(
                &source_dir.join("Contents").join("Info.plist"),
                "source Contents/Info.plist",
            )?;
            ensure_non_symlink_dir(
                &source_dir.join("Contents").join("MacOS"),
                "source Contents/MacOS",
            )?;
            validate_macos_app_bundle_symlinks(source_dir)?;
            let expected_cputype = if target_os == TargetPlatformOs::MacOsAarch64 {
                MACHO_CPU_TYPE_ARM64
            } else {
                MACHO_CPU_TYPE_X86_64
            };
            let source_main = source_dir.join("Contents").join("MacOS").join("Rudis");
            let source_worker = source_dir
                .join("Contents")
                .join("MacOS")
                .join("rudis-media-worker");
            let main_bytes = read_binary_header(&source_main)?;
            validate_macho_header(&main_bytes, expected_cputype)?;
            let worker_bytes = read_binary_header(&source_worker)?;
            validate_macho_header(&worker_bytes, expected_cputype)?;
            Ok(())
        }
        TargetPlatformOs::LinuxX86_64 | TargetPlatformOs::LinuxAarch64 => {
            Err(UpdateError::UnsupportedInstall(
                "Linux updates do not use --apply-update helper".to_string(),
            ))
        }
    }
}

/// Validates `--apply-installer` paths strictly according to §6.3 of the design spec.
pub fn validate_apply_installer_paths(
    current_exe: &Path,
    cache_dir: &Path,
    installer: &Path,
    target_dir: &Path,
) -> Result<(), UpdateError> {
    ensure_no_parent_dir_component(installer, "installer")?;
    ensure_no_parent_dir_component(target_dir, "target_dir")?;
    ensure_non_symlink_file(installer, "installer")?;
    ensure_non_symlink_dir(target_dir, "target_dir")?;

    let is_exe = installer
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(UpdateError::InvalidBinary(
            "installer path must have .exe extension".to_string(),
        ));
    }

    if !is_within_updates_cache(cache_dir, installer) {
        return Err(UpdateError::PermissionDenied(format!(
            "installer is outside updates cache: {}",
            installer.display()
        )));
    }

    let installer_parent = installer.parent().ok_or_else(|| {
        UpdateError::PermissionDenied("installer has no parent directory".to_string())
    })?;
    let exe_parent = current_exe.parent().ok_or_else(|| {
        UpdateError::PermissionDenied("current_exe has no parent directory".to_string())
    })?;
    let canonical_installer_parent =
        fs::canonicalize(installer_parent).map_err(|error| UpdateError::Io(error.to_string()))?;
    let canonical_exe_parent =
        fs::canonicalize(exe_parent).map_err(|error| UpdateError::Io(error.to_string()))?;
    if canonical_installer_parent != canonical_exe_parent {
        return Err(UpdateError::PermissionDenied(
            "installer must be inside current_exe parent directory".to_string(),
        ));
    }

    ensure_non_symlink_file(&target_dir.join("rudis-desktop.exe"), "target executable")?;

    let allowed = match TargetPlatformOs::current() {
        Some(target @ (TargetPlatformOs::WindowsX86_64 | TargetPlatformOs::WindowsAarch64)) => {
            target.allowed_pe_machines(StagedArtifactKind::WindowsInstaller)
        }
        _ => &[PE_MACHINE_I386, PE_MACHINE_AMD64, PE_MACHINE_ARM64],
    };
    let header = read_binary_header(installer)?;
    validate_pe_header(&header, allowed)?;
    Ok(())
}

fn validate_windows_installer_file(
    installer: &Path,
    target: TargetPlatformOs,
) -> Result<(), UpdateError> {
    let is_exe = installer
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(UpdateError::InvalidBinary(
            "Windows installer must have .exe extension".to_string(),
        ));
    }
    let header = read_binary_header(installer)?;
    let allowed = target.allowed_pe_machines(StagedArtifactKind::WindowsInstaller);
    validate_pe_header(&header, allowed)
}

fn ensure_no_parent_dir_component(path: &Path, label: &str) -> Result<(), UpdateError> {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(UpdateError::PermissionDenied(format!(
            "{label} must not contain '..' components"
        )));
    }
    Ok(())
}

fn ensure_non_symlink_dir(path: &Path, label: &str) -> Result<(), UpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        UpdateError::PermissionDenied(format!("{label} is inaccessible: {error}"))
    })?;
    if crate::metadata_is_link(&meta) {
        return Err(UpdateError::PermissionDenied(format!(
            "{label} must not be a symlink"
        )));
    }
    if !meta.is_dir() {
        return Err(UpdateError::PermissionDenied(format!(
            "{label} must be a directory"
        )));
    }
    Ok(())
}

fn ensure_non_symlink_file(path: &Path, label: &str) -> Result<(), UpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        UpdateError::PermissionDenied(format!("{label} is missing or inaccessible: {error}"))
    })?;
    if crate::metadata_is_link(&meta) {
        return Err(UpdateError::PermissionDenied(format!(
            "{label} must not be a symlink"
        )));
    }
    if !meta.file_type().is_file() {
        return Err(UpdateError::PermissionDenied(format!(
            "{label} must be a regular file"
        )));
    }
    Ok(())
}

/// Removes `stage_dir` (strictly inside `<cache_dir>/updates/`, retrying up to 5 s)
/// and leftover `.rudis-*.bak.*` / `.Rudis.*.bak.*` backups in `install_dir`.
pub fn run_cleanup_update_in(
    cache_dir: &Path,
    install_dir: Option<&Path>,
    stage_dir: &Path,
) -> Result<(), UpdateError> {
    if !is_within_updates_cache(cache_dir, stage_dir) {
        return Err(UpdateError::PermissionDenied(format!(
            "cleanup path is outside updates cache or traverses a symlink: {}",
            stage_dir.display()
        )));
    }

    remove_path_with_retry(stage_dir, CLEANUP_RETRY_WINDOW, CLEANUP_RETRY_STEP)?;

    if let Some(install_dir) = install_dir
        && let Ok(entries) = fs::read_dir(install_dir)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !is_rudis_backup_name(name_str) {
                continue;
            }
            let _ = remove_path_with_retry(&entry.path(), CLEANUP_RETRY_WINDOW, CLEANUP_RETRY_STEP);
        }
    }

    Ok(())
}

fn remove_path_with_retry(
    path: &Path,
    window: Duration,
    step: Duration,
) -> Result<(), UpdateError> {
    let deadline = Instant::now() + window;
    loop {
        match crate::remove_path_entry(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(UpdateError::Io(format!(
                        "failed to remove {} after retry window: {error}",
                        path.display()
                    )));
                }
                thread::sleep(step);
            }
        }
    }
}

/// CLI entrypoint for `--cleanup-update <stage_dir>`.
pub fn run_cleanup_update_cli(stage_dir: &Path) -> Result<(), UpdateError> {
    let paths = crate::app_paths();
    let install_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    run_cleanup_update_in(&paths.cache, install_dir.as_deref(), stage_dir)
}

/// CLI entrypoint for `--apply-update`.
pub fn run_apply_update_cli(
    source_dir: &Path,
    target_dir: &Path,
    wait_stdin: bool,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe()
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let paths = crate::app_paths();
    let target_os = TargetPlatformOs::current().ok_or_else(|| {
        UpdateError::UnsupportedInstall("unsupported platform for --apply-update".to_string())
    })?;

    validate_apply_update_paths(
        target_os,
        &current_exe,
        &paths.cache,
        source_dir,
        target_dir,
    )?;

    if wait_stdin && let Err(error) = wait_for_stdin_eof(io::stdin(), STDIN_EOF_TIMEOUT) {
        record_last_update_error(&error.to_string());
        return Err(error);
    }

    #[cfg(windows)]
    {
        apply_windows_portable_update(source_dir, target_dir, relaunch)
    }

    #[cfg(target_os = "macos")]
    {
        apply_macos_bundle_update(source_dir, target_dir, relaunch)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (source_dir, target_dir, relaunch);
        Err(UpdateError::UnsupportedInstall(
            "--apply-update is only supported on Windows and macOS".to_string(),
        ))
    }
}

#[cfg(windows)]
fn apply_windows_portable_update(
    source_dir: &Path,
    target_dir: &Path,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let state_dir = crate::app_paths().state;
    apply_windows_portable_update_in(source_dir, target_dir, &state_dir, relaunch)
}

#[cfg(windows)]
fn apply_windows_portable_update_in(
    source_dir: &Path,
    target_dir: &Path,
    state_dir: &Path,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let pid = std::process::id();
    let src_main = source_dir.join("rudis-desktop.exe");
    let src_worker = source_dir.join("rudis-media-worker.exe");
    let dst_main = target_dir.join("rudis-desktop.exe");
    let dst_worker = target_dir.join("rudis-media-worker.exe");
    let new_main = target_dir.join(format!(".rudis-desktop.new.{pid}"));
    let new_worker = target_dir.join(format!(".rudis-media-worker.new.{pid}"));
    let bak_main = target_dir.join(format!(".rudis-desktop.bak.{pid}"));
    let bak_worker = target_dir.join(format!(".rudis-media-worker.bak.{pid}"));

    // Copy staged executables into target_dir ONCE before the retry loop.
    let copy_result = (|| -> io::Result<()> {
        let _ = fs::remove_file(&new_main);
        let _ = fs::remove_file(&new_worker);
        fs::copy(&src_main, &new_main)?;
        fs::copy(&src_worker, &new_worker)?;
        Ok(())
    })();
    if let Err(error) = copy_result {
        let _ = fs::remove_file(&new_main);
        let _ = fs::remove_file(&new_worker);
        let message = format!("failed to copy staged Windows executables: {error}");
        record_last_update_error_in(state_dir, &message);
        if relaunch {
            relaunch_windows_binary(&dst_main, None);
        }
        return Err(UpdateError::Io(message));
    }

    let swap_result = swap_windows_staged_files(
        &WindowsSwapPaths {
            dst_main: &dst_main,
            dst_worker: &dst_worker,
            new_main: &new_main,
            new_worker: &new_worker,
            bak_main: &bak_main,
            bak_worker: &bak_worker,
        },
        WINDOWS_SWAP_RETRY_WINDOW,
        WINDOWS_SWAP_RETRY_STEP,
        |src, dst| fs::rename(src, dst),
    );
    match swap_result {
        Ok(()) => {
            if relaunch {
                relaunch_windows_binary(&dst_main, Some(source_dir));
            }
            Ok(())
        }
        Err(mut message) => {
            if crate::path_entry_exists(&bak_main) {
                let emergency_main =
                    target_dir.join(format!(".rudis-desktop.rollback-backup.{pid}"));
                if fs::rename(&bak_main, &emergency_main).is_ok() {
                    message.push_str(&format!(
                        " (main backup preserved at {})",
                        emergency_main.display()
                    ));
                }
            }
            if crate::path_entry_exists(&bak_worker) {
                let emergency_worker =
                    target_dir.join(format!(".rudis-media-worker.rollback-backup.{pid}"));
                if fs::rename(&bak_worker, &emergency_worker).is_ok() {
                    message.push_str(&format!(
                        " (worker backup preserved at {})",
                        emergency_worker.display()
                    ));
                }
            }
            record_last_update_error_in(state_dir, &message);
            if relaunch {
                relaunch_windows_binary(&dst_main, None);
            }
            Err(UpdateError::HelperFailed(message))
        }
    }
}

#[cfg(any(windows, test))]
struct WindowsSwapPaths<'a> {
    dst_main: &'a Path,
    dst_worker: &'a Path,
    new_main: &'a Path,
    new_worker: &'a Path,
    bak_main: &'a Path,
    bak_worker: &'a Path,
}

#[cfg(any(windows, test))]
fn swap_windows_staged_files<F>(
    p: &WindowsSwapPaths<'_>,
    retry_window: Duration,
    retry_step: Duration,
    mut rename: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let deadline = Instant::now() + retry_window;
    let (mut main_bak, mut worker_bak_done, mut worker_had_bak) = (false, false, false);
    let (mut main_placed, mut worker_placed) = (false, false);
    let mut last_error;

    loop {
        let step_result = (|| -> io::Result<()> {
            if !main_bak {
                let _ = fs::remove_file(p.bak_main);
                rename(p.dst_main, p.bak_main)?;
                main_bak = true;
            }
            if !worker_bak_done {
                let _ = fs::remove_file(p.bak_worker);
                match rename(p.dst_worker, p.bak_worker) {
                    Ok(()) => worker_had_bak = true,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                worker_bak_done = true;
            }
            if !worker_placed {
                rename(p.new_worker, p.dst_worker)?;
                worker_placed = true;
            }
            if !main_placed {
                rename(p.new_main, p.dst_main)?;
                main_placed = true;
            }
            Ok(())
        })();

        match step_result {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = format!("failed to swap Windows executables: {error}");
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(retry_step);
            }
        }
    }

    // Roll back in reverse order with retry.
    let rollback_deadline = Instant::now() + retry_window;
    loop {
        let mut ok = true;
        let mut step = |active: bool, flag: &mut bool, from: &Path, to: &Path| {
            if active && *flag {
                if rename(from, to).is_ok() {
                    *flag = false;
                } else {
                    ok = false;
                }
            }
        };
        step(true, &mut main_placed, p.dst_main, p.new_main);
        step(true, &mut worker_placed, p.dst_worker, p.new_worker);
        step(
            !worker_placed,
            &mut worker_had_bak,
            p.bak_worker,
            p.dst_worker,
        );
        step(!main_placed, &mut main_bak, p.bak_main, p.dst_main);
        if ok || Instant::now() >= rollback_deadline {
            break;
        }
        thread::sleep(retry_step);
    }

    let _ = fs::remove_file(p.new_main);
    let _ = fs::remove_file(p.new_worker);
    Err(last_error)
}

#[cfg(windows)]
fn relaunch_windows_binary(exe: &Path, cleanup_stage: Option<&Path>) {
    let mut cmd = Command::new(exe);
    if let Some(stage) = cleanup_stage {
        cmd.arg("--cleanup-update").arg(stage);
    }
    let _ = crate::spawn_detached(&mut cmd);
}

#[cfg(target_os = "macos")]
fn apply_macos_bundle_update(
    source_dir: &Path,
    target_dir: &Path,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let state_dir = crate::app_paths().state;
    apply_macos_bundle_update_in(source_dir, target_dir, &state_dir, relaunch)
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
struct MacosBundleSwapError {
    message: String,
    rollback_failed: bool,
}

#[cfg(any(target_os = "macos", test))]
fn swap_macos_bundle_dirs<F>(
    source_dir: &Path,
    target_dir: &Path,
    bak_app: &Path,
    mut rename: F,
) -> Result<(), MacosBundleSwapError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let _ = fs::remove_dir_all(bak_app);

    if let Err(error) = rename(target_dir, bak_app) {
        return Err(MacosBundleSwapError {
            message: format!("failed to move existing app bundle to backup: {error}"),
            rollback_failed: false,
        });
    }

    if let Err(error) = rename(source_dir, target_dir) {
        if let Err(rollback_error) = rename(bak_app, target_dir) {
            return Err(MacosBundleSwapError {
                message: format!(
                    "failed to move new app bundle into place: {error}; rollback from {} failed: {rollback_error}",
                    bak_app.display()
                ),
                rollback_failed: true,
            });
        }
        return Err(MacosBundleSwapError {
            message: format!("failed to move new app bundle into place: {error}"),
            rollback_failed: false,
        });
    }

    // Best-effort removal of .bak: failure after the second rename must NOT roll back the update.
    let _ = fs::remove_dir_all(bak_app);
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_macos_bundle_update_in(
    source_dir: &Path,
    target_dir: &Path,
    state_dir: &Path,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let parent = target_dir.parent().ok_or_else(|| {
        UpdateError::UnsupportedInstall("macOS target_dir has no parent".to_string())
    })?;
    let bak_app = parent.join(format!(".Rudis.app.bak.{}", std::process::id()));

    match swap_macos_bundle_dirs(source_dir, target_dir, &bak_app, |from, to| {
        fs::rename(from, to)
    }) {
        Ok(()) => {
            if relaunch {
                relaunch_macos_bundle(target_dir);
            }
            Ok(())
        }
        Err(swap_err) => {
            let mut message = swap_err.message;
            if swap_err.rollback_failed {
                let emergency_bak =
                    parent.join(format!(".Rudis.app.rollback-backup.{}", std::process::id()));
                if fs::rename(&bak_app, &emergency_bak).is_ok() {
                    message.push_str(&format!(" (preserved at {})", emergency_bak.display()));
                }
            }
            record_last_update_error_in(state_dir, &message);
            if relaunch && !swap_err.rollback_failed {
                relaunch_macos_bundle(target_dir);
            }
            Err(UpdateError::Io(message))
        }
    }
}

#[cfg(target_os = "macos")]
fn relaunch_macos_bundle(app_bundle: &Path) {
    for attempt in 0..MACOS_OPEN_ATTEMPTS {
        let mut open_cmd = Command::new("/usr/bin/open");
        open_cmd.arg(app_bundle);
        if let Ok(output) = crate::run_command_output(&mut open_cmd, Duration::from_secs(10))
            && output.status.success()
        {
            return;
        }
        if attempt + 1 < MACOS_OPEN_ATTEMPTS {
            thread::sleep(MACOS_OPEN_RETRY_DELAY);
        }
    }

    let direct_exe = app_bundle.join("Contents").join("MacOS").join("Rudis");
    let mut direct_cmd = Command::new(direct_exe);
    let _ = crate::spawn_detached(&mut direct_cmd);
}

/// CLI entrypoint for `--apply-installer` (Windows elevated Inno Setup runner).
pub fn run_apply_installer_cli(
    installer: &Path,
    target_dir: &Path,
    wait_stdin: bool,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe()
        .map_err(|error| UpdateError::Io(format!("failed to resolve current_exe: {error}")))?;
    let paths = crate::app_paths();

    validate_apply_installer_paths(&current_exe, &paths.cache, installer, target_dir)?;

    if wait_stdin && let Err(error) = wait_for_stdin_eof(io::stdin(), STDIN_EOF_TIMEOUT) {
        record_last_update_error(&error.to_string());
        return Err(error);
    }

    #[cfg(windows)]
    {
        run_windows_elevated_installer(installer, target_dir, relaunch)
    }

    #[cfg(not(windows))]
    {
        let _ = (installer, target_dir, relaunch);
        Err(UpdateError::UnsupportedInstall(
            "--apply-installer is only supported on Windows".to_string(),
        ))
    }
}

#[cfg(any(windows, test))]
const WINDOWS_INSTALLER_TIMEOUT_MS: u32 = 15 * 60 * 1000;
#[cfg(any(windows, test))]
const WIN32_WAIT_OBJECT_0: u32 = 0;
#[cfg(any(windows, test))]
const WIN32_WAIT_TIMEOUT: u32 = 0x0000_0102;
#[cfg(any(windows, test))]
const WIN32_ERROR_CANCELLED: u32 = 1223;

#[cfg(any(windows, test))]
fn escape_windows_quoted_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut backslashes = 0usize;
    for ch in value.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out
}

#[cfg(any(windows, test))]
fn build_windows_installer_params(target_dir: &Path) -> String {
    let raw = target_dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let normalized = if trimmed.len() == 2 && trimmed.ends_with(':') {
        // Preserve drive root (e.g. "C:\") so Windows does not treat "C:" as CWD on C:.
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    };
    let escaped = escape_windows_quoted_arg(&normalized);
    format!("/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR=\"{escaped}\" /CLOSEAPPLICATIONS")
}

#[cfg(any(windows, test))]
fn classify_windows_installer_shell_error(win32_error: u32) -> UpdateError {
    if win32_error == WIN32_ERROR_CANCELLED {
        UpdateError::PermissionDenied(
            "Windows UAC elevation was cancelled by user (error 1223)".to_string(),
        )
    } else {
        UpdateError::HelperFailed(format!(
            "ShellExecuteExW failed with Win32 error {win32_error}"
        ))
    }
}

#[cfg(any(windows, test))]
fn classify_windows_installer_wait_and_exit(
    wait_rc: u32,
    exit_code: Option<u32>,
) -> Result<(), UpdateError> {
    if wait_rc == WIN32_WAIT_TIMEOUT {
        return Err(UpdateError::HelperFailed(format!(
            "Windows installer timed out after {} seconds",
            WINDOWS_INSTALLER_TIMEOUT_MS / 1000
        )));
    }
    if wait_rc != WIN32_WAIT_OBJECT_0 {
        return Err(UpdateError::HelperFailed(format!(
            "WaitForSingleObject failed with code {wait_rc}"
        )));
    }
    let Some(code) = exit_code else {
        return Err(UpdateError::HelperFailed(
            "Windows installer exit code unavailable".to_string(),
        ));
    };
    match code {
        0 => Ok(()),
        WIN32_ERROR_CANCELLED => Err(UpdateError::PermissionDenied(
            "Windows UAC elevation was cancelled by user (status code 1223)".to_string(),
        )),
        other => Err(UpdateError::HelperFailed(format!(
            "Windows installer exited with status code {other}"
        ))),
    }
}

#[cfg(windows)]
fn run_windows_elevated_installer(
    installer: &Path,
    target_dir: &Path,
    relaunch: bool,
) -> Result<(), UpdateError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let stage_dir = installer.parent();
    let target_exe = target_dir.join("rudis-desktop.exe");
    let params = build_windows_installer_params(target_dir);

    let to_wide_nul =
        |value: &OsStr| -> Vec<u16> { value.encode_wide().chain(std::iter::once(0)).collect() };

    let verb_wide = to_wide_nul(OsStr::new("runas"));
    let file_wide = to_wide_nul(installer.as_os_str());
    let params_wide = to_wide_nul(OsStr::new(&params));

    let com_hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };

    let exec_result = (|| -> Result<(), UpdateError> {
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb_wide.as_ptr();
        info.lpFile = file_wide.as_ptr();
        info.lpParameters = params_wide.as_ptr();
        info.nShow = SW_SHOWNORMAL;

        let ok = unsafe { ShellExecuteExW(&mut info) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(classify_windows_installer_shell_error(code));
        }
        if info.hProcess.is_null() {
            return Err(UpdateError::HelperFailed(
                "ShellExecuteExW returned null process handle".to_string(),
            ));
        }

        let wait_rc = unsafe { WaitForSingleObject(info.hProcess, WINDOWS_INSTALLER_TIMEOUT_MS) };
        let exit_code = if wait_rc == WIN32_WAIT_OBJECT_0 {
            let mut code: u32 = 1;
            let got_exit = unsafe { GetExitCodeProcess(info.hProcess, &mut code) };
            let last_err = if got_exit == 0 {
                Some(unsafe { GetLastError() })
            } else {
                None
            };
            unsafe {
                CloseHandle(info.hProcess);
            }
            if let Some(err_code) = last_err {
                return Err(UpdateError::HelperFailed(format!(
                    "GetExitCodeProcess failed with Win32 error {err_code}"
                )));
            }
            Some(code)
        } else {
            unsafe {
                CloseHandle(info.hProcess);
            }
            None
        };

        classify_windows_installer_wait_and_exit(wait_rc, exit_code)
    })();

    if com_hr >= 0 {
        unsafe { CoUninitialize() };
    }

    match exec_result {
        Ok(()) => {
            if relaunch {
                relaunch_windows_binary(&target_exe, stage_dir);
            }
            Ok(())
        }
        Err(error) => {
            record_last_update_error(&error.to_string());
            if relaunch {
                relaunch_windows_binary(&target_exe, stage_dir);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
#[path = "updater_os_tests.rs"]
mod tests;
