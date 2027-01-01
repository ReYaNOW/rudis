use crate::{CURRENT_PLATFORM, PlatformKind};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const APP_DIR_NAME: &str = "Rudis";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
}

impl AppPaths {
    pub fn logs_dir(&self) -> PathBuf {
        self.state.join("logs")
    }

    pub fn ensure_logs_dir(&self) -> io::Result<PathBuf> {
        let dir = self.logs_dir();
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

static APP_ROOT_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Headless or test profile root: all four app directories live under it, and
/// environment variables are ignored. First call wins; set before spawning
/// worker threads.
pub fn set_app_root_override(root: PathBuf) -> Result<(), PathBuf> {
    APP_ROOT_OVERRIDE.set(root)
}

pub fn app_root_override() -> Option<&'static Path> {
    APP_ROOT_OVERRIDE.get().map(PathBuf::as_path)
}

pub fn app_paths_for_root(root: &Path) -> AppPaths {
    AppPaths {
        config: root.join("config"),
        data: root.join("data"),
        cache: root.join("cache"),
        state: root.join("state"),
    }
}

pub fn app_paths() -> AppPaths {
    if let Some(root) = app_root_override() {
        return app_paths_for_root(root);
    }
    app_paths_with(CURRENT_PLATFORM, |name| std::env::var_os(name))
}

pub fn config_dir() -> PathBuf {
    app_paths().config
}

pub fn data_dir() -> PathBuf {
    app_paths().data
}

pub fn cache_dir() -> PathBuf {
    app_paths().cache
}

pub fn state_dir() -> PathBuf {
    app_paths().state
}

pub fn logs_dir() -> PathBuf {
    if let Some(root) = app_root_override() {
        return app_paths_for_root(root).logs_dir();
    }
    logs_dir_with(CURRENT_PLATFORM, |name| std::env::var_os(name))
}

pub fn ensure_logs_dir() -> io::Result<PathBuf> {
    let dir = logs_dir();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn user_home_dir() -> Option<PathBuf> {
    user_home_dir_with(CURRENT_PLATFORM, |name| std::env::var_os(name))
}

pub fn user_cache_root() -> PathBuf {
    user_cache_root_with(CURRENT_PLATFORM, |name| std::env::var_os(name))
}

pub(crate) fn user_home_dir_with(
    platform: PlatformKind,
    mut env_value: impl FnMut(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let home = match platform {
        PlatformKind::Windows => env_value("USERPROFILE").or_else(|| env_value("HOME")),
        PlatformKind::Linux | PlatformKind::Macos | PlatformKind::Other => {
            env_value("HOME").or_else(|| env_value("USERPROFILE"))
        }
    };
    home.map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

pub(crate) fn user_cache_root_with(
    platform: PlatformKind,
    mut env_value: impl FnMut(&str) -> Option<OsString>,
) -> PathBuf {
    let home = non_empty_path(env_value("HOME"))
        .or_else(|| non_empty_path(env_value("USERPROFILE")))
        .unwrap_or_else(fallback_home_dir);

    match platform {
        PlatformKind::Windows => non_empty_path(env_value("LOCALAPPDATA"))
            .unwrap_or_else(|| home.join("AppData").join("Local")),
        PlatformKind::Macos => home.join("Library").join("Caches"),
        PlatformKind::Linux | PlatformKind::Other => {
            non_empty_xdg_path(env_value("XDG_CACHE_HOME")).unwrap_or_else(|| home.join(".cache"))
        }
    }
}

fn non_empty_path(value: Option<OsString>) -> Option<PathBuf> {
    value
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn non_empty_xdg_path(value: Option<OsString>) -> Option<PathBuf> {
    // Per XDG Base Directory Specification, relative paths in XDG_* variables
    // must be ignored. Check leading `/` as well so cross-OS tests running on
    // Windows treat Unix-style `/cfg` paths as absolute for PlatformKind::Linux.
    non_empty_path(value)
        .filter(|path| path.is_absolute() || path.as_os_str().as_encoded_bytes().starts_with(b"/"))
}

fn fallback_home_dir() -> PathBuf {
    std::env::temp_dir().join("rudis-fallback")
}

pub(crate) fn app_paths_with(
    platform: PlatformKind,
    mut env_value: impl FnMut(&str) -> Option<OsString>,
) -> AppPaths {
    let home = non_empty_path(env_value("HOME"))
        .or_else(|| non_empty_path(env_value("USERPROFILE")))
        .unwrap_or_else(fallback_home_dir);

    let mut paths = match platform {
        PlatformKind::Windows => {
            let roaming = non_empty_path(env_value("APPDATA"))
                .unwrap_or_else(|| home.join("AppData").join("Roaming"));
            let local = non_empty_path(env_value("LOCALAPPDATA"))
                .unwrap_or_else(|| home.join("AppData").join("Local"));
            let local_app = local.join(APP_DIR_NAME);
            AppPaths {
                config: roaming.join(APP_DIR_NAME),
                data: local_app.clone(),
                cache: local_app.join("cache"),
                state: local_app.join("state"),
            }
        }
        PlatformKind::Macos => {
            let app_support = home.join("Library").join("Application Support");
            AppPaths {
                config: app_support.join(APP_DIR_NAME),
                data: app_support.join(APP_DIR_NAME),
                cache: home.join("Library").join("Caches").join(APP_DIR_NAME),
                state: app_support.join(APP_DIR_NAME).join("state"),
            }
        }
        PlatformKind::Linux | PlatformKind::Other => {
            let config_root = non_empty_xdg_path(env_value("XDG_CONFIG_HOME"))
                .unwrap_or_else(|| home.join(".config"));
            let data_root = non_empty_xdg_path(env_value("XDG_DATA_HOME"))
                .unwrap_or_else(|| home.join(".local").join("share"));
            let cache_root = non_empty_xdg_path(env_value("XDG_CACHE_HOME"))
                .unwrap_or_else(|| home.join(".cache"));
            let state_root = non_empty_xdg_path(env_value("XDG_STATE_HOME"))
                .unwrap_or_else(|| home.join(".local").join("state"));
            AppPaths {
                config: config_root.join(APP_DIR_NAME),
                data: data_root.join(APP_DIR_NAME),
                cache: cache_root.join(APP_DIR_NAME),
                state: state_root.join(APP_DIR_NAME),
            }
        }
    };

    if let Some(config) = non_empty_path(env_value("RUDIS_CONFIG_DIR")) {
        paths.config = config;
    }
    if let Some(data) = non_empty_path(env_value("RUDIS_DATA_DIR")) {
        paths.data = data;
    }
    if let Some(cache) = non_empty_path(env_value("RUDIS_CACHE_DIR")) {
        paths.cache = cache;
    }
    if let Some(state) = non_empty_path(env_value("RUDIS_STATE_DIR")) {
        paths.state = state;
    }

    paths
}

pub(crate) fn logs_dir_with(
    platform: PlatformKind,
    mut env_value: impl FnMut(&str) -> Option<OsString>,
) -> PathBuf {
    if let Some(logs) = non_empty_path(env_value("RUDIS_LOG_DIR")) {
        return logs;
    }
    app_paths_with(platform, env_value).logs_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn paths_for(platform: PlatformKind, values: &[(&str, &str)]) -> AppPaths {
        let values = values
            .iter()
            .map(|(key, value)| ((*key).to_string(), OsString::from(value)))
            .collect::<HashMap<_, _>>();
        app_paths_with(platform, |name| values.get(name).cloned())
    }

    #[test]
    fn platform_directories_follow_native_conventions() {
        let linux = paths_for(
            PlatformKind::Linux,
            &[
                ("HOME", "/home/user"),
                ("XDG_CONFIG_HOME", "/cfg"),
                ("XDG_DATA_HOME", "/data"),
                ("XDG_CACHE_HOME", "/cache"),
                ("XDG_STATE_HOME", "/state"),
            ],
        );
        assert_eq!(linux.config, PathBuf::from("/cfg/Rudis"));
        assert_eq!(linux.data, PathBuf::from("/data/Rudis"));
        assert_eq!(linux.cache, PathBuf::from("/cache/Rudis"));
        assert_eq!(linux.state, PathBuf::from("/state/Rudis"));

        let windows = paths_for(
            PlatformKind::Windows,
            &[
                ("USERPROFILE", r"C:\Users\Reyan"),
                ("APPDATA", r"C:\Users\Reyan\AppData\Roaming"),
                ("LOCALAPPDATA", r"C:\Users\Reyan\AppData\Local"),
            ],
        );
        assert_eq!(
            windows.config,
            PathBuf::from(r"C:\Users\Reyan\AppData\Roaming").join("Rudis")
        );
        assert_eq!(
            windows.data,
            PathBuf::from(r"C:\Users\Reyan\AppData\Local").join("Rudis")
        );
        assert_eq!(
            windows.cache,
            PathBuf::from(r"C:\Users\Reyan\AppData\Local")
                .join("Rudis")
                .join("cache")
        );
        assert_eq!(
            windows.state,
            PathBuf::from(r"C:\Users\Reyan\AppData\Local")
                .join("Rudis")
                .join("state")
        );

        let macos = paths_for(PlatformKind::Macos, &[("HOME", "/Users/reyan")]);
        assert_eq!(
            macos.config,
            PathBuf::from("/Users/reyan/Library/Application Support/Rudis")
        );
        assert_eq!(
            macos.data,
            PathBuf::from("/Users/reyan/Library/Application Support/Rudis")
        );
        assert_eq!(
            macos.cache,
            PathBuf::from("/Users/reyan/Library/Caches/Rudis")
        );
        assert_eq!(
            macos.state,
            PathBuf::from("/Users/reyan/Library/Application Support/Rudis/state")
        );
    }

    #[test]
    fn rudis_env_overrides_take_precedence_over_platform_defaults() {
        let linux = paths_for(
            PlatformKind::Linux,
            &[
                ("HOME", "/home/user"),
                ("XDG_CONFIG_HOME", "/cfg"),
                ("XDG_DATA_HOME", "/data"),
                ("RUDIS_CONFIG_DIR", "/override/config"),
                ("RUDIS_DATA_DIR", "/override/data"),
                ("RUDIS_CACHE_DIR", "/override/cache"),
                ("RUDIS_STATE_DIR", "/override/state"),
            ],
        );
        assert_eq!(linux.config, PathBuf::from("/override/config"));
        assert_eq!(linux.data, PathBuf::from("/override/data"));
        assert_eq!(linux.cache, PathBuf::from("/override/cache"));
        assert_eq!(linux.state, PathBuf::from("/override/state"));
    }

    #[test]
    fn empty_rudis_env_overrides_fall_back_to_platform_defaults() {
        let linux = paths_for(
            PlatformKind::Linux,
            &[
                ("HOME", "/home/user"),
                ("RUDIS_CONFIG_DIR", ""),
                ("RUDIS_DATA_DIR", ""),
            ],
        );
        assert_eq!(linux.config, PathBuf::from("/home/user/.config/Rudis"));
        assert_eq!(linux.data, PathBuf::from("/home/user/.local/share/Rudis"));
    }

    #[test]
    fn app_paths_for_root_groups_all_four_directories() {
        let root = PathBuf::from("/tmp/rudis-profile");
        let paths = app_paths_for_root(&root);
        assert_eq!(paths.config, root.join("config"));
        assert_eq!(paths.data, root.join("data"));
        assert_eq!(paths.cache, root.join("cache"));
        assert_eq!(paths.state, root.join("state"));
        assert_eq!(paths.logs_dir(), root.join("state").join("logs"));
    }

    #[test]
    fn logs_dir_defaults_under_state_and_honors_env_override() {
        let values = HashMap::from([
            ("HOME".to_string(), OsString::from("/home/user")),
            (
                "RUDIS_STATE_DIR".to_string(),
                OsString::from("/custom/state"),
            ),
        ]);
        assert_eq!(
            logs_dir_with(PlatformKind::Linux, |name| values.get(name).cloned()),
            PathBuf::from("/custom/state/logs")
        );

        let override_values = HashMap::from([
            ("HOME".to_string(), OsString::from("/home/user")),
            (
                "RUDIS_STATE_DIR".to_string(),
                OsString::from("/custom/state"),
            ),
            (
                "RUDIS_LOG_DIR".to_string(),
                OsString::from("/override/logs"),
            ),
        ]);
        assert_eq!(
            logs_dir_with(PlatformKind::Linux, |name| {
                override_values.get(name).cloned()
            }),
            PathBuf::from("/override/logs")
        );

        let empty_override = HashMap::from([
            ("HOME".to_string(), OsString::from("/home/user")),
            ("RUDIS_LOG_DIR".to_string(), OsString::from("")),
        ]);
        assert_eq!(
            logs_dir_with(PlatformKind::Linux, |name| {
                empty_override.get(name).cloned()
            }),
            PathBuf::from("/home/user/.local/state/Rudis/logs")
        );
    }

    #[test]
    fn ensure_logs_dir_creates_logs_directory() {
        let root = std::env::temp_dir().join(format!(
            "rudis-platform-logs-dir-test-{}",
            crate::next_operation_id()
        ));
        let paths = app_paths_for_root(&root);
        let created = paths.ensure_logs_dir().expect("create logs dir");
        assert_eq!(created, root.join("state").join("logs"));
        assert!(created.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn user_home_and_cache_root_follow_platform_conventions() {
        let values = HashMap::from([
            ("HOME".to_string(), OsString::from("/home/linux")),
            ("XDG_CACHE_HOME".to_string(), OsString::from("/cache")),
            (
                "USERPROFILE".to_string(),
                OsString::from(r"C:\Users\Windows"),
            ),
            (
                "LOCALAPPDATA".to_string(),
                OsString::from(r"C:\Users\Windows\AppData\Local"),
            ),
        ]);
        assert_eq!(
            user_home_dir_with(PlatformKind::Linux, |name| values.get(name).cloned()),
            Some(PathBuf::from("/home/linux"))
        );
        assert_eq!(
            user_home_dir_with(PlatformKind::Windows, |name| values.get(name).cloned()),
            Some(PathBuf::from(r"C:\Users\Windows"))
        );
        assert_eq!(
            user_cache_root_with(PlatformKind::Linux, |name| values.get(name).cloned()),
            PathBuf::from("/cache")
        );
        assert_eq!(
            user_cache_root_with(PlatformKind::Windows, |name| values.get(name).cloned()),
            PathBuf::from(r"C:\Users\Windows\AppData\Local")
        );
        assert_eq!(
            user_cache_root_with(PlatformKind::Macos, |name| values.get(name).cloned()),
            PathBuf::from("/home/linux/Library/Caches")
        );
    }

    #[test]
    fn empty_env_produces_absolute_paths_for_all_platforms() {
        for platform in [
            PlatformKind::Linux,
            PlatformKind::Macos,
            PlatformKind::Windows,
        ] {
            let paths = paths_for(platform, &[]);
            assert!(
                paths.config.is_absolute(),
                "{platform:?} config should be absolute: {:?}",
                paths.config
            );
            assert!(
                paths.data.is_absolute(),
                "{platform:?} data should be absolute: {:?}",
                paths.data
            );
            assert!(
                paths.cache.is_absolute(),
                "{platform:?} cache should be absolute: {:?}",
                paths.cache
            );
            assert!(
                paths.state.is_absolute(),
                "{platform:?} state should be absolute: {:?}",
                paths.state
            );

            let cache_root = user_cache_root_with(platform, |_| None);
            assert!(
                cache_root.is_absolute(),
                "{platform:?} cache_root should be absolute: {cache_root:?}"
            );
        }
    }

    #[test]
    fn relative_xdg_vars_are_ignored_in_favor_of_home() {
        let linux = paths_for(
            PlatformKind::Linux,
            &[
                ("HOME", "/home/user"),
                ("XDG_CONFIG_HOME", "relative/dir"),
                ("XDG_DATA_HOME", "./relative/data"),
                ("XDG_CACHE_HOME", "relative/cache"),
                ("XDG_STATE_HOME", "../relative/state"),
            ],
        );
        assert_eq!(linux.config, PathBuf::from("/home/user/.config/Rudis"));
        assert_eq!(linux.data, PathBuf::from("/home/user/.local/share/Rudis"));
        assert_eq!(linux.cache, PathBuf::from("/home/user/.cache/Rudis"));
        assert_eq!(linux.state, PathBuf::from("/home/user/.local/state/Rudis"));

        let values = HashMap::from([
            ("HOME".to_string(), OsString::from("/home/user")),
            (
                "XDG_CACHE_HOME".to_string(),
                OsString::from("relative/cache"),
            ),
        ]);
        assert_eq!(
            user_cache_root_with(PlatformKind::Linux, |name| values.get(name).cloned()),
            PathBuf::from("/home/user/.cache")
        );
    }
}
