//! Автозапуск при входе в Windows: значение в HKCU\...\CurrentVersion\Run.

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::*;

use crate::wide;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE: &str = "trayclock";

/// Командная строка для автозапуска: путь к текущему exe в кавычках.
fn command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

/// Включён ли автозапуск именно этого exe.
pub fn is_enabled() -> bool {
    let (key, name) = (wide(RUN_KEY), wide(VALUE));
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ,
            null_mut(), buf.as_mut_ptr() as _, &mut size,
        )
    };
    if rc != ERROR_SUCCESS {
        return false;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let current = String::from_utf16_lossy(&buf[..len]);
    command().is_some_and(|c| c.eq_ignore_ascii_case(&current))
}

pub fn set(enabled: bool) -> bool {
    let key = wide(RUN_KEY);
    let name = wide(VALUE);
    unsafe {
        let mut hkey: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) != ERROR_SUCCESS {
            return false;
        }
        let rc = if enabled {
            match command() {
                Some(cmd) => {
                    let data = wide(&cmd);
                    RegSetValueExW(hkey, name.as_ptr(), 0, REG_SZ, data.as_ptr() as _, (data.len() * 2) as u32)
                }
                None => 1,
            }
        } else {
            let rc = RegDeleteValueW(hkey, name.as_ptr());
            if rc == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND { ERROR_SUCCESS } else { rc }
        };
        RegCloseKey(hkey);
        rc == ERROR_SUCCESS
    }
}
