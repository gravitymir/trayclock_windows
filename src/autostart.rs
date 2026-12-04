//! Автозапуск при входе в Windows через Планировщик заданий (задание «trayclock»).
//!
//! Раньше использовался ключ HKCU\...\CurrentVersion\Run, но Explorer при входе
//! пропускал эту запись без всяких ошибок в журналах. Задание планировщика от Explorer
//! не зависит и создаётся без прав администратора. Старую запись в Run убираем.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::null_mut;

use windows_sys::Win32::System::Registry::*;

use crate::wide;

const TASK: &str = "trayclock";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn schtasks(args: &[&str]) -> bool {
    Command::new("schtasks.exe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Описание задания: запуск при входе текущего пользователя, без ограничения по времени,
/// и на батарее тоже.
fn task_xml(exe: &str, dir: &str, user: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Часы и погода в трее (trayclock)</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{exe}</Command><WorkingDirectory>{dir}</WorkingDirectory></Exec>
  </Actions>
</Task>
"#,
        exe = xml_escape(exe),
        dir = xml_escape(dir),
        user = xml_escape(user),
    )
}

/// Есть ли задание автозапуска.
pub fn is_enabled() -> bool {
    schtasks(&["/Query", "/TN", TASK])
}

pub fn set(enabled: bool) -> bool {
    remove_run_value();
    if !enabled {
        return !is_enabled() || schtasks(&["/Delete", "/TN", TASK, "/F"]);
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let dir = exe.parent().map(|d| d.display().to_string()).unwrap_or_default();
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => return false,
    };
    // schtasks читает XML в UTF-16 с BOM.
    let xml = task_xml(&exe.display().to_string(), &dir, &user);
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(|c| c.to_le_bytes()));
    let path = std::env::temp_dir().join("trayclock-task.xml");
    if std::fs::write(&path, bytes).is_err() {
        return false;
    }
    let ok = schtasks(&["/Create", "/TN", TASK, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&path);
    ok
}

/// Убирает прежнюю запись автозапуска из HKCU\...\Run, если она осталась.
fn remove_run_value() {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = wide(TASK);
    unsafe {
        let mut hkey: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) == 0 {
            RegDeleteValueW(hkey, name.as_ptr());
            RegCloseKey(hkey);
        }
    }
}
