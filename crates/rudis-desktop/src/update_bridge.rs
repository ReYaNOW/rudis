//! Auto-update CLI parsing, close/tray policy, and [`UpdateInstaller`] bridge for `rudis-desktop`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rudis_core::traits::{
    CorePreparedUpdate, CoreStagedArtifactKind, CoreUpdateError, CoreUpdateTargetAccess,
    UpdateInstaller,
};
use rudis_core::ui_contract::{AuthPhase, UpdateUiState};
use rudis_platform::updater::{
    PreparedUpdate, StagedArtifactKind, UpdateTargetAccess, check_current_install_target,
    cleanup_stale_staging_in, prepare_update, staging_root, take_last_update_error_in,
};
use winit::event_loop::EventLoopProxy;

use crate::platform_bridges::DesktopUserEvent;

pub const DEFAULT_WIDTH: f64 = 1120.0;
pub const DEFAULT_HEIGHT: f64 = 720.0;

#[derive(Clone, Debug, PartialEq)]
pub struct DesktopConfig {
    pub smoke_exit_ms: Option<u64>,
    pub width: f64,
    pub height: f64,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            smoke_exit_ms: None,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
        }
    }
}

/// Top-level launch mode parsed from CLI arguments before GUI initialization.
#[derive(Clone, Debug, PartialEq)]
pub enum DesktopLaunchMode {
    Normal {
        config: DesktopConfig,
        cleanup_update: Option<PathBuf>,
    },
    ApplyUpdate {
        source_dir: PathBuf,
        target_dir: PathBuf,
        wait_stdin: bool,
        relaunch: bool,
    },
    ApplyInstaller {
        installer: PathBuf,
        target_dir: PathBuf,
        wait_stdin: bool,
        relaunch: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HelperMode {
    ApplyUpdate,
    ApplyInstaller,
}

#[cfg(unix)]
fn strip_ascii_prefix_os(arg: &OsStr, prefix: &str) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    arg.as_bytes()
        .strip_prefix(prefix.as_bytes())
        .map(|rest| OsStr::from_bytes(rest).to_os_string())
}

#[cfg(windows)]
fn strip_ascii_prefix_os(arg: &OsStr, prefix: &str) -> Option<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = arg.encode_wide().collect();
    let prefix_wide: Vec<u16> = prefix.encode_utf16().collect();
    wide.strip_prefix(prefix_wide.as_slice())
        .map(OsString::from_wide)
}

#[cfg(not(any(unix, windows)))]
fn strip_ascii_prefix_os(arg: &OsStr, prefix: &str) -> Option<OsString> {
    arg.to_str()
        .and_then(|s| s.strip_prefix(prefix))
        .map(OsString::from)
}

fn require_non_empty_path(flag: &str, value: Option<OsString>) -> Result<PathBuf, String> {
    let raw = value.ok_or_else(|| format!("{flag} requires a path value"))?;
    if raw.is_empty() {
        return Err(format!("{flag} path cannot be empty"));
    }
    Ok(PathBuf::from(raw))
}

pub fn parse_cli_args<S>(args: impl IntoIterator<Item = S>) -> Result<DesktopLaunchMode, String>
where
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    let _program = iter.next();

    let mut config = DesktopConfig::default();
    let mut cleanup_update: Option<PathBuf> = None;
    let mut helper_mode: Option<HelperMode> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut target_dir: Option<PathBuf> = None;
    let mut installer: Option<PathBuf> = None;
    let mut wait_stdin = false;
    let mut relaunch = false;

    while let Some(arg) = iter.next() {
        if let Some(value) = strip_ascii_prefix_os(&arg, "--source-dir=") {
            source_dir = Some(require_non_empty_path("--source-dir", Some(value))?);
            continue;
        }
        if let Some(value) = strip_ascii_prefix_os(&arg, "--target-dir=") {
            target_dir = Some(require_non_empty_path("--target-dir", Some(value))?);
            continue;
        }
        if let Some(value) = strip_ascii_prefix_os(&arg, "--installer=") {
            installer = Some(require_non_empty_path("--installer", Some(value))?);
            continue;
        }
        if let Some(value) = strip_ascii_prefix_os(&arg, "--cleanup-update=") {
            cleanup_update = Some(require_non_empty_path("--cleanup-update", Some(value))?);
            continue;
        }

        let Some(flag) = arg.to_str() else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        };

        if flag == "--apply-update" {
            if helper_mode.is_some() {
                return Err(
                    "--apply-update cannot be combined with another helper mode".to_string()
                );
            }
            helper_mode = Some(HelperMode::ApplyUpdate);
        } else if flag == "--apply-installer" {
            if helper_mode.is_some() {
                return Err(
                    "--apply-installer cannot be combined with another helper mode".to_string(),
                );
            }
            helper_mode = Some(HelperMode::ApplyInstaller);
        } else if flag == "--wait-stdin" {
            wait_stdin = true;
        } else if flag == "--relaunch" {
            relaunch = true;
        } else if flag == "--source-dir" {
            source_dir = Some(require_non_empty_path("--source-dir", iter.next())?);
        } else if flag == "--target-dir" {
            target_dir = Some(require_non_empty_path("--target-dir", iter.next())?);
        } else if flag == "--installer" {
            installer = Some(require_non_empty_path("--installer", iter.next())?);
        } else if flag == "--cleanup-update" {
            cleanup_update = Some(require_non_empty_path("--cleanup-update", iter.next())?);
        } else if flag == "--smoke-exit-ms" {
            let value = iter
                .next()
                .ok_or_else(|| "--smoke-exit-ms requires a millisecond value".to_string())?;
            let text = value.to_string_lossy();
            let ms = text
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {text}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if let Some(value) = flag.strip_prefix("--smoke-exit-ms=") {
            let ms = value
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {value}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if flag == "--help" || flag == "-h" {
            return Err(
                "Usage: rudis-desktop [--smoke-exit-ms <milliseconds>] [--cleanup-update <path>]"
                    .to_string(),
            );
        } else {
            return Err(format!("unknown argument: {flag}"));
        }
    }

    match helper_mode {
        Some(HelperMode::ApplyUpdate) => {
            if config.smoke_exit_ms.is_some() || cleanup_update.is_some() || installer.is_some() {
                return Err(
                    "--apply-update cannot be combined with normal launch or --installer flags"
                        .to_string(),
                );
            }
            if !wait_stdin {
                return Err("--apply-update requires --wait-stdin".to_string());
            }
            let source_dir =
                source_dir.ok_or_else(|| "--apply-update requires --source-dir".to_string())?;
            let target_dir =
                target_dir.ok_or_else(|| "--apply-update requires --target-dir".to_string())?;
            Ok(DesktopLaunchMode::ApplyUpdate {
                source_dir,
                target_dir,
                wait_stdin,
                relaunch,
            })
        }
        Some(HelperMode::ApplyInstaller) => {
            if config.smoke_exit_ms.is_some() || cleanup_update.is_some() || source_dir.is_some() {
                return Err(
                    "--apply-installer cannot be combined with normal launch or --source-dir flags"
                        .to_string(),
                );
            }
            if !wait_stdin {
                return Err("--apply-installer requires --wait-stdin".to_string());
            }
            let installer =
                installer.ok_or_else(|| "--apply-installer requires --installer".to_string())?;
            let target_dir =
                target_dir.ok_or_else(|| "--apply-installer requires --target-dir".to_string())?;
            Ok(DesktopLaunchMode::ApplyInstaller {
                installer,
                target_dir,
                wait_stdin,
                relaunch,
            })
        }
        None => {
            if wait_stdin
                || relaunch
                || source_dir.is_some()
                || target_dir.is_some()
                || installer.is_some()
            {
                return Err(
                    "helper-only update flags require --apply-update or --apply-installer"
                        .to_string(),
                );
            }
            Ok(DesktopLaunchMode::Normal {
                config,
                cleanup_update,
            })
        }
    }
}

/// Decision made on `WindowEvent::CloseRequested`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    Ignore,
    MinimizeToTray,
    Exit,
}

fn is_update_locked(update_state: &UpdateUiState) -> bool {
    matches!(
        update_state,
        UpdateUiState::Verifying { .. } | UpdateUiState::Installing { .. }
    )
}

fn is_mandatory_update(update_state: &UpdateUiState) -> bool {
    match update_state {
        UpdateUiState::Idle => false,
        UpdateUiState::MandatoryUnsupported { .. } => true,
        UpdateUiState::Available { info, .. }
        | UpdateUiState::Downloading { info, .. }
        | UpdateUiState::Verifying { info }
        | UpdateUiState::Installing { info }
        | UpdateUiState::ReadyToRestart { info }
        | UpdateUiState::ManualActionRequired { info, .. }
        | UpdateUiState::Failed { info, .. } => info.mandatory,
    }
}

/// Returns `true` when `TrayCommand::Quit` must be ignored to protect an in-flight update swap.
#[must_use]
pub fn should_ignore_tray_quit(update_state: &UpdateUiState) -> bool {
    is_update_locked(update_state)
}

/// Decides what happens when the user clicks the window close button (`WindowEvent::CloseRequested`).
///
/// Always exits cleanly except during `Verifying` / `Installing`, when closing is ignored to
/// avoid interrupting an in-flight update swap.
#[must_use]
pub fn decide_window_close_action(update_state: &UpdateUiState) -> CloseAction {
    if is_update_locked(update_state) {
        CloseAction::Ignore
    } else {
        CloseAction::Exit
    }
}

/// Decides whether closing the window is ignored, hides to tray, or exits cleanly.
///
/// - During `Verifying` / `Installing`, closing is ignored to avoid interrupting staging/swap.
/// - During a mandatory update while `LoggedOut`, closing exits directly without hiding to tray.
/// - Otherwise, respects `minimize_to_tray && tray_available`.
#[must_use]
pub fn decide_close_action(
    minimize_to_tray: bool,
    tray_available: bool,
    auth_phase: AuthPhase,
    update_state: &UpdateUiState,
) -> CloseAction {
    if is_update_locked(update_state) {
        return CloseAction::Ignore;
    }
    if auth_phase == AuthPhase::LoggedOut && is_mandatory_update(update_state) {
        return CloseAction::Exit;
    }
    if minimize_to_tray && tray_available {
        CloseAction::MinimizeToTray
    } else {
        CloseAction::Exit
    }
}

pub fn map_target_access(access: UpdateTargetAccess) -> CoreUpdateTargetAccess {
    match access {
        UpdateTargetAccess::Writable => CoreUpdateTargetAccess::Writable,
        UpdateTargetAccess::ReadOnlyRequiresElevation { install_dir } => {
            CoreUpdateTargetAccess::ReadOnlyRequiresElevation { install_dir }
        }
        UpdateTargetAccess::Unsupported { reason } => {
            CoreUpdateTargetAccess::Unsupported { reason }
        }
    }
}

pub fn map_artifact_kind(kind: CoreStagedArtifactKind) -> StagedArtifactKind {
    match kind {
        CoreStagedArtifactKind::ZipArchive => StagedArtifactKind::ZipArchive,
        CoreStagedArtifactKind::WindowsInstaller => StagedArtifactKind::WindowsInstaller,
    }
}

pub fn wrap_prepared_update(prepared: PreparedUpdate) -> CorePreparedUpdate {
    CorePreparedUpdate(Arc::new(prepared))
}

pub fn unwrap_prepared_update(prepared: &CorePreparedUpdate) -> Option<PreparedUpdate> {
    prepared.0.downcast_ref::<PreparedUpdate>().cloned()
}

enum RestartEventSink {
    EventLoop(EventLoopProxy<DesktopUserEvent>),
    #[cfg(test)]
    Channel(std::sync::Mutex<std::sync::mpsc::Sender<DesktopUserEvent>>),
}

impl RestartEventSink {
    fn send(&self, event: DesktopUserEvent) {
        match self {
            Self::EventLoop(proxy) => {
                let _ = proxy.send_event(event);
            }
            #[cfg(test)]
            Self::Channel(tx) => {
                if let Ok(guard) = tx.lock() {
                    let _ = guard.send(event);
                }
            }
        }
    }
}

impl fmt::Debug for RestartEventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EventLoop(_) => f.write_str("RestartEventSink::EventLoop"),
            #[cfg(test)]
            Self::Channel(_) => f.write_str("RestartEventSink::Channel"),
        }
    }
}

/// [`UpdateInstaller`] implementation delegating staging/install checks to `rudis-platform`
/// and notifying the desktop event loop when a prepared update is ready for restart.
#[derive(Debug)]
pub struct PlatformUpdateInstaller {
    sink: RestartEventSink,
}

impl PlatformUpdateInstaller {
    #[must_use]
    pub fn new(proxy: EventLoopProxy<DesktopUserEvent>) -> Self {
        Self {
            sink: RestartEventSink::EventLoop(proxy),
        }
    }

    #[cfg(test)]
    fn with_channel(tx: std::sync::mpsc::Sender<DesktopUserEvent>) -> Self {
        Self {
            sink: RestartEventSink::Channel(std::sync::Mutex::new(tx)),
        }
    }
}

impl UpdateInstaller for PlatformUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        map_target_access(check_current_install_target())
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        staging_root().map_err(|error| CoreUpdateError::new(error.to_string()))
    }

    fn prepare_update(
        &self,
        staged_archive: &Path,
        kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        let prepared = prepare_update(staged_archive, map_artifact_kind(kind), version)
            .map_err(|error| CoreUpdateError::new(error.to_string()))?;
        Ok(wrap_prepared_update(prepared))
    }

    fn take_last_update_error(&self) -> Option<String> {
        let paths = rudis_platform::app_paths();
        take_last_update_error_in(&paths.state)
    }

    fn cleanup_stale_staging(&self) {
        let paths = rudis_platform::app_paths();
        let install_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        cleanup_stale_staging_in(&paths.cache, install_dir.as_deref());
    }

    fn notify_restart_ready(&self, prepared: CorePreparedUpdate) {
        let Some(prepared) = unwrap_prepared_update(&prepared) else {
            tracing::error!("received CorePreparedUpdate with unexpected payload type");
            return;
        };
        self.sink.send(DesktopUserEvent::RestartForUpdate(prepared));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_platform::updater::PreparedUpdatePayload;
    use std::sync::mpsc;

    #[test]
    fn platform_update_installer_converts_types_and_forwards_restart_event() {
        assert_eq!(
            map_artifact_kind(CoreStagedArtifactKind::ZipArchive),
            StagedArtifactKind::ZipArchive
        );
        assert_eq!(
            map_artifact_kind(CoreStagedArtifactKind::WindowsInstaller),
            StagedArtifactKind::WindowsInstaller
        );

        assert_eq!(
            map_target_access(UpdateTargetAccess::Writable),
            CoreUpdateTargetAccess::Writable
        );
        assert_eq!(
            map_target_access(UpdateTargetAccess::ReadOnlyRequiresElevation {
                install_dir: PathBuf::from("C:\\Program Files\\Rudis"),
            }),
            CoreUpdateTargetAccess::ReadOnlyRequiresElevation {
                install_dir: PathBuf::from("C:\\Program Files\\Rudis"),
            }
        );
        assert_eq!(
            map_target_access(UpdateTargetAccess::Unsupported {
                reason: "appimage".to_string(),
            }),
            CoreUpdateTargetAccess::Unsupported {
                reason: "appimage".to_string(),
            }
        );

        let prepared = PreparedUpdate {
            version: "0.2.0".to_string(),
            payload: PreparedUpdatePayload::Linux {
                canonical_exe: PathBuf::from("/opt/rudis/rudis-desktop"),
            },
        };
        let core_prepared = wrap_prepared_update(prepared);
        let roundtripped = unwrap_prepared_update(&core_prepared).expect("PreparedUpdate downcast");
        assert_eq!(roundtripped.version, "0.2.0");

        let wrong_payload = CorePreparedUpdate(Arc::new(42u32));
        assert!(unwrap_prepared_update(&wrong_payload).is_none());

        let (tx, rx) = mpsc::channel();
        let installer = PlatformUpdateInstaller::with_channel(tx);
        installer.notify_restart_ready(wrong_payload);
        assert!(rx.try_recv().is_err());

        installer.notify_restart_ready(core_prepared);
        let event = rx.try_recv().expect("RestartForUpdate event");
        match event {
            DesktopUserEvent::RestartForUpdate(forwarded) => {
                assert_eq!(forwarded.version, "0.2.0");
                match forwarded.payload {
                    PreparedUpdatePayload::Linux { canonical_exe } => {
                        assert_eq!(canonical_exe, PathBuf::from("/opt/rudis/rudis-desktop"));
                    }
                    other => panic!("unexpected payload: {other:?}"),
                }
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn parse_cli_args_preserves_non_utf8_unix_paths() {
        use std::os::unix::ffi::OsStringExt;

        let raw_source = OsString::from_vec(b"/tmp/stage-\xff\xfe".to_vec());
        let raw_target = OsString::from_vec(b"/opt/rudis-\x80\x81".to_vec());

        let separate = parse_cli_args([
            OsString::from("rudis-desktop"),
            OsString::from("--apply-update"),
            OsString::from("--wait-stdin"),
            OsString::from("--source-dir"),
            raw_source.clone(),
            OsString::from("--target-dir"),
            raw_target.clone(),
        ])
        .expect("separate non-UTF-8 paths must parse on Unix");
        assert_eq!(
            separate,
            DesktopLaunchMode::ApplyUpdate {
                source_dir: PathBuf::from(raw_source.clone()),
                target_dir: PathBuf::from(raw_target.clone()),
                wait_stdin: true,
                relaunch: false,
            }
        );

        let mut inline_source = OsString::from("--source-dir=");
        inline_source.push(&raw_source);
        let mut inline_target = OsString::from("--target-dir=");
        inline_target.push(&raw_target);

        let inline = parse_cli_args([
            OsString::from("rudis-desktop"),
            OsString::from("--apply-update"),
            OsString::from("--wait-stdin"),
            inline_source,
            inline_target,
            OsString::from("--relaunch"),
        ])
        .expect("inline non-UTF-8 paths must parse on Unix");
        assert_eq!(
            inline,
            DesktopLaunchMode::ApplyUpdate {
                source_dir: PathBuf::from(raw_source),
                target_dir: PathBuf::from(raw_target),
                wait_stdin: true,
                relaunch: true,
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_cli_args_preserves_unpaired_utf16_windows_paths() {
        use std::os::windows::ffi::OsStringExt;

        let mut source_wide: Vec<u16> = "C:\\Temp\\stage-".encode_utf16().collect();
        source_wide.push(0xD800);
        let raw_source = OsString::from_wide(&source_wide);

        let mut target_wide: Vec<u16> = "C:\\Program Files\\Rudis-".encode_utf16().collect();
        target_wide.push(0xDC00);
        let raw_target = OsString::from_wide(&target_wide);

        let separate = parse_cli_args([
            OsString::from("rudis-desktop"),
            OsString::from("--apply-update"),
            OsString::from("--wait-stdin"),
            OsString::from("--source-dir"),
            raw_source.clone(),
            OsString::from("--target-dir"),
            raw_target.clone(),
        ])
        .expect("separate unpaired UTF-16 paths must parse on Windows");
        assert_eq!(
            separate,
            DesktopLaunchMode::ApplyUpdate {
                source_dir: PathBuf::from(raw_source.clone()),
                target_dir: PathBuf::from(raw_target.clone()),
                wait_stdin: true,
                relaunch: false,
            }
        );

        let mut inline_source = OsString::from("--source-dir=");
        inline_source.push(&raw_source);
        let mut inline_target = OsString::from("--target-dir=");
        inline_target.push(&raw_target);

        let inline = parse_cli_args([
            OsString::from("rudis-desktop"),
            OsString::from("--apply-update"),
            OsString::from("--wait-stdin"),
            inline_source,
            inline_target,
            OsString::from("--relaunch"),
        ])
        .expect("inline unpaired UTF-16 paths must parse on Windows");
        assert_eq!(
            inline,
            DesktopLaunchMode::ApplyUpdate {
                source_dir: PathBuf::from(raw_source),
                target_dir: PathBuf::from(raw_target),
                wait_stdin: true,
                relaunch: true,
            }
        );
    }
}
