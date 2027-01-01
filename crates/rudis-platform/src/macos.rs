use std::ffi::{OsString, c_char, c_int, c_uint, c_void};
use std::io;
use std::path::Path;
use std::process::{Child, Command};

const KEYCHAIN_SERVICE: &str = "com.rudis.Rudis";
const ERR_SEC_DUPLICATE_ITEM: i32 = -25_299;
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25_300;
const MAX_KEYCHAIN_STORE_ATTEMPTS: usize = 4;

type SecKeychainItemRef = *mut c_void;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainFindGenericPassword(
        keychain_or_array: *const c_void,
        service_name_length: c_uint,
        service_name: *const c_char,
        account_name_length: c_uint,
        account_name: *const c_char,
        password_length: *mut c_uint,
        password_data: *mut *mut c_void,
        item_ref: *mut SecKeychainItemRef,
    ) -> c_int;
    fn SecKeychainAddGenericPassword(
        keychain: *const c_void,
        service_name_length: c_uint,
        service_name: *const c_char,
        account_name_length: c_uint,
        account_name: *const c_char,
        password_length: c_uint,
        password_data: *const c_void,
        item_ref: *mut SecKeychainItemRef,
    ) -> c_int;
    fn SecKeychainItemModifyAttributesAndData(
        item_ref: SecKeychainItemRef,
        attr_list: *const c_void,
        length: c_uint,
        data: *const c_void,
    ) -> c_int;
    fn SecKeychainItemDelete(item_ref: SecKeychainItemRef) -> c_int;
    fn SecKeychainItemFreeContent(attr_list: *const c_void, data: *mut c_void) -> c_int;
    #[cfg(test)]
    fn SecKeychainSetUserInteractionAllowed(state: u8) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MachTimeValue {
    seconds: i32,
    microseconds: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MachTaskBasicInfo {
    virtual_size: u64,
    resident_size: u64,
    resident_size_max: u64,
    user_time: MachTimeValue,
    system_time: MachTimeValue,
    policy: i32,
    suspend_count: i32,
}

#[link(name = "System")]
unsafe extern "C" {
    static mach_task_self_: c_uint;
    fn task_info(
        target_task: c_uint,
        flavor: c_uint,
        task_info_out: *mut c_int,
        task_info_out_count: *mut c_uint,
    ) -> c_int;
}

fn os_status(status: i32, operation: &str) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "macOS {operation} failed with OSStatus {status}"
        )))
    }
}

fn keychain_length(value: usize, field: &str) -> io::Result<u32> {
    u32::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Keychain {field} is too large"),
        )
    })
}

pub(crate) fn store_keychain_secret(purpose: &str, bytes: &[u8]) -> io::Result<()> {
    let service = KEYCHAIN_SERVICE.as_bytes();
    let account = purpose.as_bytes();
    let service_length = keychain_length(service.len(), "service name")?;
    let account_length = keychain_length(account.len(), "account name")?;
    let secret_length = keychain_length(bytes.len(), "secret")?;

    for attempt in 0..MAX_KEYCHAIN_STORE_ATTEMPTS {
        let mut password_length = 0_u32;
        let mut password_data = std::ptr::null_mut();
        let mut item_ref = std::ptr::null_mut();
        let status = unsafe {
            SecKeychainFindGenericPassword(
                std::ptr::null(),
                service_length,
                service.as_ptr().cast(),
                account_length,
                account.as_ptr().cast(),
                &mut password_length,
                &mut password_data,
                &mut item_ref,
            )
        };
        if !password_data.is_null() {
            unsafe {
                let _ = SecKeychainItemFreeContent(std::ptr::null(), password_data);
            }
        }

        if status == 0 {
            if item_ref.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Keychain returned an empty item reference",
                ));
            }
            let update_status = unsafe {
                SecKeychainItemModifyAttributesAndData(
                    item_ref,
                    std::ptr::null(),
                    secret_length,
                    bytes.as_ptr().cast(),
                )
            };
            unsafe { CFRelease(item_ref) };
            if update_status == ERR_SEC_ITEM_NOT_FOUND && attempt + 1 < MAX_KEYCHAIN_STORE_ATTEMPTS
            {
                continue;
            }
            return os_status(update_status, "Keychain update");
        }
        if !item_ref.is_null() {
            unsafe { CFRelease(item_ref) };
        }
        if status != ERR_SEC_ITEM_NOT_FOUND {
            return os_status(status, "Keychain lookup");
        }

        let add_status = unsafe {
            SecKeychainAddGenericPassword(
                std::ptr::null(),
                service_length,
                service.as_ptr().cast(),
                account_length,
                account.as_ptr().cast(),
                secret_length,
                bytes.as_ptr().cast(),
                std::ptr::null_mut(),
            )
        };
        if add_status == ERR_SEC_DUPLICATE_ITEM && attempt + 1 < MAX_KEYCHAIN_STORE_ATTEMPTS {
            continue;
        }
        return os_status(add_status, "Keychain insert");
    }

    Err(io::Error::other(
        "macOS Keychain store exceeded retry attempts due to concurrent modifications",
    ))
}

pub(crate) fn is_keychain_item_not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

pub(crate) fn load_keychain_secret(purpose: &str) -> io::Result<Vec<u8>> {
    let service = KEYCHAIN_SERVICE.as_bytes();
    let account = purpose.as_bytes();
    let service_length = keychain_length(service.len(), "service name")?;
    let account_length = keychain_length(account.len(), "account name")?;
    let mut password_length = 0_u32;
    let mut password_data = std::ptr::null_mut();
    let status = unsafe {
        SecKeychainFindGenericPassword(
            std::ptr::null(),
            service_length,
            service.as_ptr().cast(),
            account_length,
            account.as_ptr().cast(),
            &mut password_length,
            &mut password_data,
            std::ptr::null_mut(),
        )
    };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Keychain item not found",
        ));
    }
    os_status(status, "Keychain lookup")?;
    if password_data.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Keychain returned an empty data pointer",
        ));
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(password_data.cast::<u8>(), password_length as usize).to_vec()
    };
    unsafe {
        let _ = SecKeychainItemFreeContent(std::ptr::null(), password_data);
    }
    Ok(bytes)
}

pub(crate) fn delete_keychain_secret(purpose: &str) -> io::Result<()> {
    let service = KEYCHAIN_SERVICE.as_bytes();
    let account = purpose.as_bytes();
    let service_length = keychain_length(service.len(), "service name")?;
    let account_length = keychain_length(account.len(), "account name")?;
    let mut item_ref = std::ptr::null_mut();
    let status = unsafe {
        SecKeychainFindGenericPassword(
            std::ptr::null(),
            service_length,
            service.as_ptr().cast(),
            account_length,
            account.as_ptr().cast(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut item_ref,
        )
    };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Ok(());
    }
    os_status(status, "Keychain lookup")?;
    if item_ref.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Keychain returned an empty item reference",
        ));
    }
    let delete_status = unsafe { SecKeychainItemDelete(item_ref) };
    unsafe { CFRelease(item_ref) };
    os_status(delete_status, "Keychain delete")
}

pub(crate) fn current_process_memory_kb() -> Option<usize> {
    const MACH_TASK_BASIC_INFO: u32 = 20;
    let mut info = MachTaskBasicInfo::default();
    let mut count =
        (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<c_int>()) as u32;
    let status = unsafe {
        task_info(
            mach_task_self_,
            MACH_TASK_BASIC_INFO,
            (&raw mut info).cast(),
            &mut count,
        )
    };
    (status == 0).then_some((info.resident_size / 1024) as usize)
}

pub(crate) fn open_url(url: &str) -> io::Result<()> {
    let status = Command::new("/usr/bin/open").arg(url).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "open exited with status {status}"
        )))
    }
}

pub(crate) fn open_path(path: &Path) -> io::Result<Child> {
    Command::new("/usr/bin/open").arg(path).spawn()
}

pub(crate) fn macos_reveal_args(path: &Path, always_select: bool) -> Vec<OsString> {
    let mut args = Vec::with_capacity(2);
    if always_select || path.is_file() {
        args.push(OsString::from("-R"));
    }
    args.push(path.as_os_str().to_os_string());
    args
}

pub(crate) fn reveal_path(path: &Path, always_select: bool) -> io::Result<Child> {
    let mut command = Command::new("/usr/bin/open");
    command.args(macos_reveal_args(path, always_select));
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    struct KeychainCleanup {
        purpose: String,
    }

    #[cfg(target_os = "macos")]
    impl Drop for KeychainCleanup {
        fn drop(&mut self) {
            let _ = delete_keychain_secret(&self.purpose);
        }
    }

    #[cfg(target_os = "macos")]
    fn is_locked_keychain_error(error: &io::Error) -> bool {
        let message = error.to_string();
        message.contains("-25308") || message.contains("-25293")
    }

    #[test]
    fn macos_reveal_args_selects_bundles_when_always_select_is_set() {
        let dir =
            std::env::temp_dir().join(format!("rudis-reveal-args-{}", crate::next_operation_id()));
        let app = dir.join("Demo.app");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(
            macos_reveal_args(&app, true),
            vec![OsString::from("-R"), app.as_os_str().to_os_string()]
        );
        assert_eq!(
            macos_reveal_args(&app, false),
            vec![app.as_os_str().to_os_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_keychain_roundtrip_overwrite_and_delete() {
        unsafe {
            let _ = SecKeychainSetUserInteractionAllowed(0);
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let purpose = format!("rudis-test-{}-{nanos}", std::process::id());
        let _cleanup = KeychainCleanup {
            purpose: purpose.clone(),
        };

        let first = b"initial-keychain-secret-\x00\xff";
        let second = b"updated-keychain-secret-\x01\xfe";
        let strict = std::env::var_os("RUDIS_TEST_MACOS_KEYCHAIN").is_some();

        if let Err(error) = store_keychain_secret(&purpose, first) {
            if !strict && is_locked_keychain_error(&error) {
                eprintln!("skipping macOS keychain test on locked keychain: {error}");
                return;
            }
            panic!("store_keychain_secret failed: {error}");
        }

        assert_eq!(load_keychain_secret(&purpose).unwrap(), first);

        store_keychain_secret(&purpose, second).unwrap();
        assert_eq!(load_keychain_secret(&purpose).unwrap(), second);

        delete_keychain_secret(&purpose).unwrap();
        let missing = load_keychain_secret(&purpose)
            .expect_err("deleted keychain secret must report NotFound");
        assert!(
            is_keychain_item_not_found(&missing),
            "expected keychain NotFound error, got {missing:?}"
        );

        delete_keychain_secret(&purpose).expect("deleting an absent keychain item must succeed");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rss_reports_nonzero_memory() {
        let kb = current_process_memory_kb().expect("macOS process memory must be available");
        assert!(kb > 0, "expected non-zero resident memory, got {kb} KiB");
    }
}
