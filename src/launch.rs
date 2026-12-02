//! If MyDock runs elevated (admin), apps it starts must not inherit that, so while elevated they
//! are started by Explorer (the desktop's `IShellDispatch2::ShellExecute`), exactly as if the
//! user had opened them from the desktop. Also lets normal-integrity apps reach our windows
//! (tray icons, "TaskbarCreated"), which Windows otherwise blocks for an elevated process.

use std::sync::OnceLock;

use windows::core::{Interface, BSTR, VARIANT};
use windows::Win32::Foundation::*;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::log;

/// Whether this process runs elevated.
pub fn is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenElevation, Some(&mut e as *mut _ as *mut _), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len).is_ok();
        let _ = CloseHandle(token);
        ok && e.TokenIsElevated != 0
    })
}

/// The folder a program or file should start in: its own folder when `target` is a file on
/// disk (as Explorer does on a double-click), else "" (URLs, `shell:` names). Without it the
/// app inherits MyDock's working folder, and some (Steam, for one) write their files there.
pub fn work_dir(target: &str) -> String {
    let p = std::path::Path::new(target.trim().trim_matches('"'));
    if p.is_absolute() && p.is_file() {
        p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        String::new()
    }
}

/// While elevated: start `file` (path, URL, `shell:AppsFolder\…`) through Explorer so it runs
/// with normal rights. Returns false when not elevated or Explorer could not do it — the
/// caller then launches it itself.
pub fn unelevated(file: &str, args: &str, dir: &str) -> bool {
    if !is_elevated() {
        return false;
    }
    let own = work_dir(file);
    let dir = if dir.is_empty() { own.as_str() } else { dir };
    match unsafe { via_explorer(file, args, dir) } {
        Ok(()) => true,
        Err(e) => {
            log!("explorer launch of {file} failed: {e}");
            false
        }
    }
}

/// [`unelevated`] for a shell item given by its ID list.
pub fn unelevated_pidl(pidl: *const ITEMIDLIST, args: &str, dir: &str) -> bool {
    if !is_elevated() || pidl.is_null() {
        return false;
    }
    let name = unsafe {
        match SHGetNameFromIDList(pidl, SIGDN_DESKTOPABSOLUTEPARSING) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => return false,
        }
    };
    if name.is_empty() {
        return false;
    }
    // Virtual folders ("::{GUID}…") open through the shell: protocol.
    let name = if name.starts_with("::") { format!("shell:{name}") } else { name };
    unelevated(&name, args, dir)
}

unsafe fn via_explorer(file: &str, args: &str, dir: &str) -> windows::core::Result<()> {
    let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
    let loc = VARIANT::from(0i32); // CSIDL_DESKTOP
    let root = VARIANT::default();
    let mut hwnd = 0i32;
    let disp = windows.FindWindowSW(&loc, &root, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
    let provider: IServiceProvider = disp.cast()?;
    let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
    let view = browser.QueryActiveShellView()?;
    let background: IDispatch = view.GetItemObject(SVGIO_BACKGROUND)?;
    let folder_view: IShellFolderViewDual = background.cast()?;
    let shell: IShellDispatch2 = folder_view.Application()?.cast()?;
    shell.ShellExecute(
        &BSTR::from(file),
        &VARIANT::from(BSTR::from(args)),
        &VARIANT::from(BSTR::from(dir)),
        &VARIANT::from(BSTR::from("open")),
        &VARIANT::from(SW_SHOWNORMAL.0),
    )
}

/// Let normal-integrity processes send `msgs` to `hwnd` (no-op when not elevated).
pub fn allow_messages(hwnd: HWND, msgs: &[u32]) {
    if !is_elevated() {
        return;
    }
    for &m in msgs {
        unsafe {
            let _ = ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, None);
        }
    }
}
