//! Locating the window that sits between the desktop background and the desktop icons.
//!
//! Two shell layouts exist:
//! * **Legacy** (Win10 / Win11 before 24H2): sending 0x052C to `Progman` spawns a top-level
//!   `WorkerW` behind the one hosting `SHELLDLL_DefView` (the icons). We become its child.
//! * **Raised desktop** (Win11 24H2+): `WorkerW` and `SHELLDLL_DefView` are both *children* of
//!   `Progman`. We become a layered child of `Progman`, z-ordered between the icon view (above)
//!   and `WorkerW` (below).

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, RedrawWindow, HDC, HMONITOR, HRGN, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
    RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::log;

#[derive(Clone, Copy, Debug)]
pub enum Host {
    Legacy { workerw: HWND },
    Raised { progman: HWND, defview: HWND, workerw: HWND },
}

impl Host {
    pub fn parent(&self) -> HWND {
        match *self {
            Host::Legacy { workerw } => workerw,
            Host::Raised { progman, .. } => progman,
        }
    }

    /// Content comes from DirectComposition, so no GDI redirection surface is needed.
    pub fn ex_style(&self) -> WINDOW_EX_STYLE {
        WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP
    }

    /// Fix z-order after the child window has been created.
    pub fn place(&self, hwnd: HWND) {
        unsafe {
            if let Host::Raised { defview, workerw, .. } = *self {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                if !defview.0.is_null() {
                    // Insert directly below the icon view.
                    let _ = SetWindowPos(hwnd, defview, 0, 0, 0, 0, flags);
                }
                if !workerw.0.is_null() {
                    // Keep the shell's own background below *all* our windows (one per monitor).
                    let _ = SetWindowPos(workerw, HWND_BOTTOM, 0, 0, 0, 0, flags);
                }
            }
        }
    }
}

impl Host {
    /// Force the whole desktop (icon view included) to repaint.
    ///
    /// On 24H2 the icon view keeps the old wallpaper pixels it painted before we were inserted;
    /// only regions it later repaints (selection, drag rectangle) become transparent and reveal
    /// our window. Invalidating everything once makes it repaint transparently everywhere.
    pub fn redraw(&self) {
        let root = match *self {
            Host::Legacy { workerw } => workerw,
            Host::Raised { progman, .. } => progman,
        };
        unsafe {
            let _ = RedrawWindow(
                root,
                None,
                HRGN::default(),
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }
}

pub fn find_host() -> Option<Host> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), PCWSTR::null()).ok()?;
        // Ask Explorer to create the WorkerW behind the icons.
        let mut result = 0usize;
        SendMessageTimeoutW(
            progman,
            0x052C,
            WPARAM(0xD),
            LPARAM(0x1),
            SMTO_NORMAL,
            1000,
            Some(&mut result),
        );

        if let Ok(workerw) = FindWindowExW(progman, HWND::default(), w!("WorkerW"), PCWSTR::null()) {
            let defview =
                FindWindowExW(progman, HWND::default(), w!("SHELLDLL_DefView"), PCWSTR::null())
                    .unwrap_or_default();
            log!("desktop layout: raised (24H2+)");
            return Some(Host::Raised { progman, defview, workerw });
        }

        let mut workerw = HWND::default();
        let _ = EnumWindows(Some(find_legacy_workerw), LPARAM(&mut workerw as *mut HWND as isize));
        if workerw.0.is_null() {
            log!("desktop host not found");
            None
        } else {
            log!("desktop layout: legacy");
            Some(Host::Legacy { workerw })
        }
    }
}

unsafe extern "system" fn find_legacy_workerw(hwnd: HWND, lp: LPARAM) -> BOOL {
    if FindWindowExW(hwnd, HWND::default(), w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok() {
        // The WorkerW we want is the next top-level sibling after the icon host.
        if let Ok(w) = FindWindowExW(HWND::default(), hwnd, w!("WorkerW"), PCWSTR::null()) {
            *(lp.0 as *mut HWND) = w;
            return FALSE;
        }
    }
    TRUE
}

/// Monitor rectangles in virtual-screen coordinates.
pub fn monitors() -> Vec<RECT> {
    let mut out: Vec<RECT> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(collect_monitor),
            LPARAM(&mut out as *mut Vec<RECT> as isize),
        );
    }
    out
}

unsafe extern "system" fn collect_monitor(_: HMONITOR, _: HDC, rc: *mut RECT, lp: LPARAM) -> BOOL {
    (*(lp.0 as *mut Vec<RECT>)).push(*rc);
    TRUE
}

/// The current system wallpaper image, if it is a file.
pub fn system_wallpaper() -> Option<std::path::PathBuf> {
    unsafe {
        let mut buf = [0u16; 260];
        SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr().cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        path.is_file().then_some(path)
    }
}

/// Re-apply the user's current system wallpaper so the shell repaints the area we covered.
pub fn refresh_system_wallpaper() {
    unsafe {
        let mut buf = [0u16; 260];
        if SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr().cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            let _ = SystemParametersInfoW(
                SPI_SETDESKWALLPAPER,
                0,
                Some(buf.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
    }
}
