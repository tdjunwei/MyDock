//! Hiding and restoring the Windows taskbar.
//!
//! Hiding alone leaves its work area reserved, so we also switch it to auto-hide. The user's
//! original auto-hide setting is saved in the config *before* we change it, so it can be
//! restored on exit — or on the next start if MyDock was killed.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, APPBARDATA, ABS_AUTOHIDE};
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn taskbars() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        // Explorer's taskbar, not the Shell_TrayWnd we host for the notification area.
        if let Some(h) = super::tray::explorer_tray() {
            out.push(h);
        }
        let mut after = HWND::default();
        while let Ok(h) =
            FindWindowExW(HWND::default(), after, w!("Shell_SecondaryTrayWnd"), PCWSTR::null())
        {
            out.push(h);
            after = h;
        }
    }
    out
}

fn primary() -> Option<HWND> {
    super::tray::explorer_tray()
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: hwnd, ..Default::default() }
}

/// Is auto-hide currently on?
pub fn autohide() -> bool {
    let Some(tray) = primary() else { return false };
    let mut abd = appbar_data(tray);
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) as u32 & ABS_AUTOHIDE != 0 }
}

fn set_autohide(on: bool) {
    let Some(tray) = primary() else { return };
    let mut abd = appbar_data(tray);
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) as u32 };
    let state = if on { state | ABS_AUTOHIDE } else { state & !ABS_AUTOHIDE };
    abd.lParam = LPARAM(state as isize);
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut abd);
    }
}

pub fn hide() {
    if !autohide() {
        set_autohide(true);
    }
    for h in taskbars() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// True if Explorer brought a taskbar back (e.g. after the Start menu opened).
pub fn any_visible() -> bool {
    taskbars().into_iter().any(|h| unsafe { IsWindowVisible(h).as_bool() })
}

pub fn restore(was_autohide: bool) {
    set_autohide(was_autohide);
    for h in taskbars() {
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNA);
        }
    }
}
