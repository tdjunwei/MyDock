//! Which top-level windows belong on a taskbar, and their icons.

use windows::core::PWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_SYSICONINDEX, SHIL_EXTRALARGE};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Windows that should get a taskbar button, in z-order.
pub fn enumerate() -> Vec<HWND> {
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut out as *mut Vec<HWND> as isize));
    }
    out
}

unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
    if is_task(hwnd) {
        (*(lp.0 as *mut Vec<HWND>)).push(hwnd);
    }
    TRUE
}

pub(crate) fn is_task(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let app_window = ex & WS_EX_APPWINDOW.0 != 0;
        if ex & WS_EX_TOOLWINDOW.0 != 0 && !app_window {
            return false;
        }
        if ex & WS_EX_NOACTIVATE.0 != 0 && !app_window {
            return false;
        }
        let owned = GetWindow(hwnd, GW_OWNER).map(|o| !o.0.is_null()).unwrap_or(false);
        if owned && !app_window {
            return false;
        }
        if GetWindowTextLengthW(hwnd) == 0 {
            return false;
        }
        // Cloaked = on another virtual desktop, suspended UWP frame, etc.
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        true
    }
}

/// An icon handle plus whether we must destroy it.
pub struct Icon {
    pub handle: HICON,
    owned: bool,
}

impl Drop for Icon {
    fn drop(&mut self) {
        if self.owned {
            unsafe {
                let _ = DestroyIcon(self.handle);
            }
        }
    }
}

/// Best icon for a taskbar button: the executable's 48px icon (sharp when magnified),
/// falling back to the icon the window reports.
pub fn window_icon(hwnd: HWND) -> Option<Icon> {
    exe_icon(hwnd).or_else(|| reported_icon(hwnd))
}

fn reported_icon(hwnd: HWND) -> Option<Icon> {
    unsafe {
        for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result = 0usize;
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                50,
                Some(&mut result),
            );
            if result != 0 {
                return Some(Icon { handle: HICON(result as _), owned: false });
            }
        }
        for index in [GCLP_HICON, GCLP_HICONSM] {
            let h = GetClassLongPtrW(hwnd, index);
            if h != 0 {
                return Some(Icon { handle: HICON(h as _), owned: false });
            }
        }
        None
    }
}

/// The 48px ("extra large") shell icon of the window's executable.
fn exe_icon(hwnd: HWND) -> Option<Icon> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        // UWP apps all run in ApplicationFrameHost; its icon would be wrong for every app.
        if path.to_ascii_lowercase().ends_with("applicationframehost.exe") {
            return None;
        }
        let mut info = SHFILEINFOW::default();
        SHGetFileInfoW(
            windows::core::PCWSTR(buf.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX,
        );
        let list: IImageList = SHGetImageList(SHIL_EXTRALARGE as i32).ok()?;
        let icon = list.GetIcon(info.iIcon, ILD_TRANSPARENT.0).ok()?;
        (!icon.0.is_null()).then_some(Icon { handle: icon, owned: true })
    }
}

/// Full path of the window's executable (None for UWP frames / inaccessible processes).
pub fn exe_path(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        (!path.to_ascii_lowercase().ends_with("applicationframehost.exe")).then_some(path)
    }
}

/// What starts the app a window belongs to. Some apps draw their windows from a helper
/// process in a subfolder of their install (Steam's windows belong to
/// `Steam\bin\cef\cef.win64\steamwebhelper.exe`, started by `Steam\steam.exe`); running
/// that helper on its own opens nothing. So walk up the parent processes while the parent's
/// program sits in a folder above the child's, and take the topmost one.
pub fn launcher_path(hwnd: HWND) -> Option<String> {
    use std::path::Path;
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let mut path = process_path(pid)?;
    // Each process's parent, from one snapshot.
    let parents: Vec<(u32, u32)> = unsafe {
        let mut out = Vec::new();
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            if Process32FirstW(snap, &mut e).is_ok() {
                loop {
                    out.push((e.th32ProcessID, e.th32ParentProcessID));
                    if Process32NextW(snap, &mut e).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        out
    };
    let windows_dir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_lowercase();
    for _ in 0..4 {
        let Some(&(_, parent)) = parents.iter().find(|(p, _)| *p == pid) else { break };
        let Some(up) = process_path(parent) else { break };
        let (child_dir, up_dir) = (Path::new(&path).parent(), Path::new(&up).parent());
        let (Some(child_dir), Some(up_dir)) = (child_dir, up_dir) else { break };
        let (c, u) = (child_dir.to_string_lossy().to_lowercase(), up_dir.to_string_lossy().to_lowercase());
        let below = c.len() > u.len() && c.starts_with(&u) && c[u.len()..].starts_with('\\');
        if !below || u.starts_with(&windows_dir) {
            break;
        }
        path = up;
        pid = parent;
    }
    Some(path)
}

/// The program file of a process.
fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// The window's AppUserModelID (how the shell groups and brands it); set for Store/UWP apps
/// and many packaged desktop apps.
pub fn app_id(hwnd: HWND) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY};
    const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
        pid: 5,
    };
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let value = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let p = PropVariantToStringAlloc(&value).ok()?;
        let id = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        id.filter(|s| !s.is_empty())
    }
}
