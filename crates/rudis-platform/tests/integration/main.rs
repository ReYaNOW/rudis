mod evo_platform_process_and_notify_real;
mod evo_platform_storage_and_keychain_real;
mod evo_updater_edge_cases_real;
mod fs_atomic_and_secrets_real;
#[cfg(target_os = "macos")]
mod macos_keychain;
mod stage1_platform;
mod updater_apply;
mod updater_extract;
mod updater_zip_security_real;
#[cfg(target_os = "windows")]
mod windows_secrets;
