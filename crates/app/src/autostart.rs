//! Start with Windows, as one value under the per-user Run key. Nothing is
//! installed and nothing needs elevation: writing HKCU is a user choice.

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE: &str = "island";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open(access: u32) -> Option<HKEY> {
    let mut key: HKEY = std::ptr::null_mut();
    let sub = wide(RUN_KEY);
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, access, &mut key) };
    (rc == ERROR_SUCCESS).then_some(key)
}

/// The command line Windows should run at login: the quoted path, so a space
/// in the install directory is not read as an argument.
pub fn run_value(exe: &str) -> String {
    format!("\"{exe}\"")
}

/// Is there an entry, and does it point at this executable?
pub fn enabled(exe: &str) -> bool {
    let Some(key) = open(KEY_QUERY_VALUE) else {
        return false;
    };
    let name = wide(VALUE);
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let mut kind = 0u32;
    let rc = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    unsafe { RegCloseKey(key) };
    if rc != ERROR_SUCCESS || kind != REG_SZ {
        return false;
    }
    let units = (size as usize / 2).min(buf.len());
    let stored = String::from_utf16_lossy(&buf[..units]);
    stored.trim_end_matches('\0') == run_value(exe)
}

pub fn set(exe: &str, on: bool) -> bool {
    let Some(key) = open(KEY_SET_VALUE) else {
        return false;
    };
    let name = wide(VALUE);
    let rc = if on {
        let value = wide(&run_value(exe));
        unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr() as *const u8,
                (value.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteValueW(key, name.as_ptr()) }
    };
    unsafe { RegCloseKey(key) };
    rc == ERROR_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_entry_quotes_the_path() {
        assert_eq!(run_value(r"C:\Apps\island.exe"), "\"C:\\Apps\\island.exe\"");
        assert_eq!(
            run_value(r"C:\Program Files\island.exe"),
            "\"C:\\Program Files\\island.exe\"",
        );
    }
}
