//! "Start with Windows" via HKCU\...\Run, and a watchdog that restores the system taskbar
//! if MyDock is killed (Task Manager, crash) while its own taskbar is active.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};

use crate::config::Config;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: PCWSTR = w!("MyDock");

fn exe() -> Option<String> {
    std::env::current_exe().ok().map(|p| p.display().to_string())
}

// Normally "start with Windows" is the HKCU Run key. When MyDock runs as administrator it is a
// scheduled task (at logon, highest privileges) instead, since Windows does not start elevated
// apps from the Run key.
const TASK: &str = "MyDock";

fn schtasks(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("schtasks.exe")
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_value_exists() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

pub fn is_enabled() -> bool {
    run_value_exists() || schtasks(&["/Query", "/TN", TASK])
}

pub fn set_enabled(on: bool) {
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
    }
    if !on {
        schtasks(&["/Delete", "/TN", TASK, "/F"]);
        return;
    }
    let Some(exe) = exe() else { return };
    if !crate::launch::is_elevated() {
        set_run_value(&exe);
        return;
    }
    let user = format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap_or_default(),
        std::env::var("USERNAME").unwrap_or_default()
    );
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let dir = std::path::Path::new(&exe).parent().map(|p| p.display().to_string()).unwrap_or_default();
    // No battery restrictions, no time limit, normal priority (a UI app, not a batch job).
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>MyDock</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions>
</Task>"#,
        user = esc(&user),
        exe = esc(&exe),
        dir = esc(&dir),
    );
    let Some(path) = std::env::var_os("TEMP").map(|t| std::path::PathBuf::from(t).join("mydock_task.xml")) else { return };
    // UTF-16 LE with BOM, as schtasks expects.
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    if std::fs::write(&path, bytes).is_ok() {
        let p = path.display().to_string();
        if !schtasks(&["/Create", "/TN", TASK, "/XML", &p, "/F"]) {
            crate::util::log!("autostart: creating the scheduled task failed");
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn set_run_value(exe: &str) {
    let data = crate::util::wide(format!("\"{exe}\""));
    unsafe {
        let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, REG_SZ.0, Some(bytes.as_ptr() as *const _), bytes.len() as u32);
    }
}

/// Start `mydock.exe --watchdog <our pid>` (a tiny process that only waits).
pub fn spawn_watchdog() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe)
            .arg("--watchdog")
            .arg(std::process::id().to_string())
            .spawn();
    }
}

/// Body of the watchdog process: wait for MyDock to exit; if it did not clean up, do it.
pub fn run_watchdog(pid: u32) {
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return };
        WaitForSingleObject(process, INFINITE);
        let _ = CloseHandle(process);
    }
    let mut cfg = Config::load();
    if let Some(was_autohide) = cfg.taskbar_autohide_backup.take() {
        crate::bar::restore_system_taskbar(was_autohide);
        cfg.save();
    }
}
