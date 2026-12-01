//! "Start with Windows" via HKCU\...\Run, and a watchdog that restores the system taskbar
//! if MyDock is killed (Task Manager, crash) while its own taskbar is active.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};

use crate::config::Config;
use crate::util::wide;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: PCWSTR = w!("MyDock");

fn exe() -> Option<String> {
    std::env::current_exe().ok().map(|p| p.display().to_string())
}

pub fn is_enabled() -> bool {
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, RRF_RT_REG_SZ, None, None, None).is_ok()
    }
}

pub fn set_enabled(on: bool) {
    unsafe {
        if on {
            let Some(exe) = exe() else { return };
            let data = wide(format!("\"{exe}\""));
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                REG_SZ.0,
                Some(bytes.as_ptr() as *const _),
                bytes.len() as u32,
            );
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
        }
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
