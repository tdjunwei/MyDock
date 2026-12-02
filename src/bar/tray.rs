//! Notification area ("system tray") for our taskbar.
//!
//! Apps add tray icons with `Shell_NotifyIcon`, which finds the top-most window of class
//! `Shell_TrayWnd` and sends it `WM_COPYDATA`. We register our own (invisible, top-most)
//! `Shell_TrayWnd`, record the icons, and forward every message unchanged to Explorer's
//! taskbar — so Explorer stays in sync and nothing is lost when MyDock exits. This is the
//! approach used by the open-source ManagedShell / RetroBar.

use std::cell::{Cell, RefCell};

use windows::core::{w, Error, Result, GUID, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::log;

const SIGNATURE: u32 = 0x3475_3423;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x1;
const NIF_ICON: u32 = 0x2;
const NIF_TIP: u32 = 0x4;
const NIF_STATE: u32 = 0x8;
const NIF_GUID: u32 = 0x20;
const NIS_HIDDEN: u32 = 0x1;
const NIN_SELECT: u32 = WM_USER;

/// Wire format of NOTIFYICONDATAW as sent by Shell_NotifyIcon (handles as 32-bit values).
#[repr(C)]
struct NotifyIconData32 {
    cb_size: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback: u32,
    icon: u32,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: GUID,
    balloon_icon: u32,
}

#[repr(C)]
struct ShellTrayData {
    signature: u32,
    message: u32,
    nid: NotifyIconData32,
}

pub struct TrayIcon {
    pub owner: HWND,
    pub uid: u32,
    pub guid: Option<GUID>,
    pub callback: u32,
    pub icon: HICON, // our own copy
    /// The app's icon handle we copied from (unchanged handle → same picture).
    src: isize,
    pub tip: String,
    pub version: u32,
    pub hidden: bool,
    pub exe: String,
}

/// A black one-color icon (made for light taskbars, like Claude's) drawn white on our dark
/// bars, as macOS does with template images. Icons with real color are left alone. Takes
/// `icon` (a copy we own) and returns it or its white replacement.
fn whiten_template(icon: HICON) -> HICON {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(icon, &mut info).is_err() {
            return icon;
        }
        let cleanup = |info: &ICONINFO| {
            let _ = DeleteObject(info.hbmColor);
            let _ = DeleteObject(info.hbmMask);
        };
        if info.hbmColor.0.is_null() {
            cleanup(&info);
            return icon;
        }
        let mut bm = BITMAP::default();
        GetObjectW(info.hbmColor, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        if w <= 0 || h <= 0 || w > 256 || h > 256 {
            cleanup(&info);
            return icon;
        }
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(HWND::default());
        let got = GetDIBits(dc, info.hbmColor, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
        ReleaseDC(HWND::default(), dc);
        if got == 0 {
            cleanup(&info);
            return icon;
        }
        // Only icons with an alpha channel whose visible pixels are (nearly) all dark grey.
        let (mut seen, mut dark) = (0u32, 0u32);
        for p in px.chunks_exact(4) {
            if p[3] < 40 {
                continue;
            }
            seen += 1;
            let (b, g, r) = (p[0] as i32, p[1] as i32, p[2] as i32);
            let (hi, lo) = (b.max(g).max(r), b.min(g).min(r));
            if hi < 80 && hi - lo < 24 {
                dark += 1;
            }
        }
        if seen < 8 || dark * 100 < seen * 95 {
            cleanup(&info);
            return icon;
        }
        for p in px.chunks_exact_mut(4) {
            p[0] = 255;
            p[1] = 255;
            p[2] = 255;
        }
        let color = CreateBitmap(w, h, 1, 32, Some(px.as_ptr() as *const _));
        let white = CreateIconIndirect(&ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: info.hbmMask, hbmColor: color });
        let _ = DeleteObject(color);
        cleanup(&info);
        match white {
            Ok(white) => {
                let _ = DestroyIcon(icon);
                white
            }
            Err(_) => icon,
        }
    }
}

impl TrayIcon {
    /// Explorer's own volume / network / power icons (GUIDs 7820AE73-…, 7820AE74-…, …): they
    /// ignore clicks we forward, and our bars have their own volume, network and battery.
    pub fn is_shell_system(&self) -> bool {
        self.exe.ends_with("\\explorer.exe") && self.guid.is_some_and(|g| (0x7820AE70..=0x7820AE7F).contains(&g.data1))
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if !self.icon.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

thread_local! {
    static ICONS: RefCell<Vec<TrayIcon>> = const { RefCell::new(Vec::new()) };
    static EXPLORER_TRAY: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static NOTIFY: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static NOTIFY_MSG: Cell<u32> = const { Cell::new(0) };
    /// Screen rectangles of the icons shown on the primary bar, and the "^" button.
    static RECTS: RefCell<(Vec<(usize, RECT)>, RECT)> = RefCell::new((Vec::new(), RECT::default()));
    /// The last left click forwarded (owner, uid, when): a second one soon after on the same
    /// icon is a double click.
    static LAST_CLICK: Cell<Option<(isize, u32, std::time::Instant)>> = const { Cell::new(None) };
}

/// Record where each icon is on screen (for Shell_NotifyIconGetRect).
pub fn set_rects(icons: Vec<(usize, RECT)>, fallback: RECT) {
    RECTS.with(|r| *r.borrow_mut() = (icons, fallback));
}

/// Wire format of the Shell_NotifyIconGetRect request (COPYDATASTRUCT dwData = 3).
#[repr(C)]
struct IconIdentifier {
    magic: u32,
    message: u32, // 1 = top-left wanted, 2 = bottom-right
    cb_size: u32,
    _padding: u32,
    hwnd: u64,
    uid: u32,
    guid: GUID,
}

/// Answer an icon-rect query, or None if we don't know the icon.
fn icon_rect(id: &IconIdentifier) -> Option<LRESULT> {
    let owner = HWND(id.hwnd as isize as *mut _);
    let index = with_icons(|icons| {
        icons.iter().position(|i| match i.guid {
            Some(g) if id.guid != GUID::zeroed() => g == id.guid,
            _ => i.owner == owner && i.uid == id.uid,
        })
    })?;
    let rect = RECTS.with(|r| {
        let r = r.borrow();
        r.0.iter().find(|(i, _)| *i == index).map(|(_, rc)| *rc).unwrap_or(r.1)
    });
    if rect.right <= rect.left {
        return None;
    }
    let pack = |x: i32, y: i32| LRESULT(((x as u16 as u32) | ((y as u16 as u32) << 16)) as isize);
    match id.message {
        1 => Some(pack(rect.left, rect.top)),
        2 => Some(pack(rect.right, rect.bottom)),
        _ => None,
    }
}

/// Run `f` over the current icons.
pub fn with_icons<R>(f: impl FnOnce(&[TrayIcon]) -> R) -> R {
    ICONS.with(|i| f(&i.borrow()))
}

/// Explorer's real taskbar (the `Shell_TrayWnd` not owned by us).
pub fn explorer_tray() -> Option<HWND> {
    unsafe {
        let me = GetCurrentProcessId();
        let mut after = HWND::default();
        while let Ok(h) = FindWindowExW(HWND::default(), after, w!("Shell_TrayWnd"), PCWSTR::null()) {
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid != me {
                return Some(h);
            }
            after = h;
        }
        None
    }
}

pub struct Tray {
    hwnd: HWND,
}

impl Tray {
    /// Create our `Shell_TrayWnd`. `notify`/`notify_msg`: posted whenever icons change.
    pub fn new(hinstance: HINSTANCE, notify: HWND, notify_msg: u32) -> Result<Self> {
        NOTIFY.with(|n| n.set(notify));
        NOTIFY_MSG.with(|n| n.set(notify_msg));
        EXPLORER_TRAY.with(|e| e.set(explorer_tray().unwrap_or_default()));
        unsafe {
            let class = w!("Shell_TrayWnd");
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance, lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc); // may already exist from a previous enable
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class,
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;
            if hwnd.0.is_null() {
                return Err(Error::from_win32());
            }
            let tray = Self { hwnd };
            // Apps (normal rights) talk to the tray with WM_COPYDATA.
            crate::launch::allow_messages(hwnd, &[WM_COPYDATA]);
            tray.keep_on_top();
            // Ask every app to (re-)add its icons; they now reach us first.
            let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            let _ = SendNotifyMessageW(HWND_BROADCAST, msg, WPARAM(0), LPARAM(0));
            // Apps that answered while we were still starting up (our message loop not yet
            // running) timed out and dropped their icons (Steam, WhatsApp, ...): ask again
            // once we are up.
            std::thread::spawn(move || {
                for wait in [2500, 6000] {
                    std::thread::sleep(std::time::Duration::from_millis(wait));
                    let _ = SendNotifyMessageW(HWND_BROADCAST, msg, WPARAM(0), LPARAM(0));
                }
            });
            log!("tray host created");
            Ok(tray)
        }
    }

    /// Stay above Explorer's `Shell_TrayWnd` so `FindWindow` returns ours.
    pub fn keep_on_top(&self) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        EXPLORER_TRAY.with(|e| {
            if e.get().0.is_null() {
                e.set(explorer_tray().unwrap_or_default());
            }
        });
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
        ICONS.with(|i| i.borrow_mut().clear());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
}

/// Forward a click on icon `index` to its owner, the way Explorer does.
///
/// `host` (our bar window, or null) first becomes the foreground window, as Explorer's taskbar
/// does when clicked: a menu another tray app still has open closes (it loses activation),
/// and we are then entitled to hand the foreground to the icon's app so its own menu/window
/// can come up in front. Without this, with our non-activating bar, menus stayed stuck open
/// and the next app's menu could not appear.
pub fn click(host: HWND, index: usize, button: Button, anchor: POINT) {
    let Some((owner, uid, callback, version)) =
        with_icons(|icons| icons.get(index).map(|i| (i.owner, i.uid, i.callback, i.version)))
    else {
        return;
    };
    if callback == 0 || unsafe { !IsWindow(owner).as_bool() } {
        return;
    }
    unsafe {
        if !host.0.is_null() {
            let _ = SetForegroundWindow(host);
        }
        let mut pid = 0;
        GetWindowThreadProcessId(owner, Some(&mut pid));
        // Let the app bring up its menu/window in front.
        let _ = AllowSetForegroundWindow(pid);
        // Many apps (Steam, …) open their window on a double click: our bar sees two single
        // clicks, so pair them up here and send what Explorer sends for a double click.
        let double = button == Button::Left
            && LAST_CLICK.with(|c| {
                c.get().is_some_and(|(o, u, t)| {
                    o == owner.0 as isize && u == uid && t.elapsed().as_millis() <= windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() as u128
                })
            });
        LAST_CLICK.with(|c| c.set((button == Button::Left && !double).then(|| (owner.0 as isize, uid, std::time::Instant::now()))));
        let (down, up) = match button {
            Button::Left if double => (WM_LBUTTONDBLCLK, WM_LBUTTONUP),
            Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP),
            Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP),
        };
        let post = |msg: u32| {
            let (wp, lp) = if version >= 4 {
                let xy = ((anchor.y as u16 as usize) << 16) | (anchor.x as u16 as usize);
                (WPARAM(xy), LPARAM((((uid as u16 as u32) << 16) | (msg & 0xFFFF)) as isize))
            } else {
                (WPARAM(uid as usize), LPARAM(msg as isize))
            };
            if PostMessageW(owner, callback, wp, lp).is_err() {
                log!("tray click to {owner:?} refused: {:?}", Error::from_win32());
            }
        };
        post(down);
        post(up);
        // Documented for version 4, but Explorer sends it for version 3 too (as does
        // ManagedShell); v3 apps that show their menu on WM_CONTEXTMENU need it.
        if version >= 3 && !double {
            post(if button == Button::Left { NIN_SELECT } else { WM_CONTEXTMENU });
        }
    }
}

/// Executables the user "promoted" (show on taskbar) in Settings → Taskbar → Other system
/// tray icons; others go to the overflow. Missing info → treat as promoted.
pub fn promoted_exes() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!("Control Panel\\NotifyIconSettings"), 0, KEY_READ, &mut key).is_err() {
            return out;
        }
        let mut index = 0;
        loop {
            let mut name = [0u16; 64];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, index, windows::core::PWSTR(name.as_mut_ptr()), &mut len, None, windows::core::PWSTR::null(), None, None).is_err() {
                break;
            }
            index += 1;
            let sub = PCWSTR(name.as_ptr());
            let mut path = [0u16; 520];
            let mut size = (path.len() * 2) as u32;
            if RegGetValueW(key, sub, w!("ExecutablePath"), RRF_RT_REG_SZ, None, Some(path.as_mut_ptr() as *mut _), Some(&mut size)).is_err() {
                continue;
            }
            let mut promoted = 0u32;
            let mut size = 4u32;
            let _ = RegGetValueW(key, sub, w!("IsPromoted"), RRF_RT_REG_DWORD, None, Some(&mut promoted as *mut u32 as *mut _), Some(&mut size));
            let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            out.push((String::from_utf16_lossy(&path[..n]).to_ascii_lowercase(), promoted != 0));
        }
        let _ = RegCloseKey(key);
    }
    out
}

fn exe_of(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        if ok.is_err() {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase()
    }
}

/// Apply one Shell_NotifyIcon message. Returns true if what we display changed.
fn apply(message: u32, nid: &NotifyIconData32) -> bool {
    let owner = HWND(nid.hwnd as isize as *mut _);
    let guid = (nid.flags & NIF_GUID != 0).then_some(nid.guid);
    ICONS.with(|cell| {
        let mut icons = cell.borrow_mut();
        let pos = icons.iter().position(|i| match (guid, i.guid) {
            (Some(g), Some(h)) => g == h,
            _ => i.owner == owner && i.uid == nid.uid,
        });
        match message {
            NIM_ADD | NIM_MODIFY => {
                let index = match pos {
                    Some(p) => p,
                    None => {
                        icons.push(TrayIcon {
                            owner,
                            uid: nid.uid,
                            guid,
                            callback: 0,
                            icon: HICON::default(),
                            src: 0,
                            tip: String::new(),
                            version: 0,
                            hidden: false,
                            exe: exe_of(owner),
                        });
                        icons.len() - 1
                    }
                };
                let added = pos.is_none();
                let icon = &mut icons[index];
                // Only icon / visibility changes are visible; tooltip updates (some apps
                // refresh theirs every second) must not trigger a redraw.
                let mut visible_change = added;
                if nid.flags & NIF_MESSAGE != 0 {
                    icon.callback = nid.callback;
                }
                if nid.flags & NIF_ICON != 0 {
                    let src = nid.icon as i32 as isize;
                    if src != icon.src || icon.icon.0.is_null() {
                        unsafe {
                            if !icon.icon.0.is_null() {
                                let _ = DestroyIcon(icon.icon);
                            }
                            let h = HICON(src as *mut _);
                            icon.icon = if h.0.is_null() { HICON::default() } else { CopyIcon(h).map(whiten_template).unwrap_or_default() };
                        }
                        icon.src = src;
                        visible_change = true;
                    }
                }
                if nid.flags & NIF_TIP != 0 {
                    let n = nid.tip.iter().position(|&c| c == 0).unwrap_or(nid.tip.len());
                    icon.tip = String::from_utf16_lossy(&nid.tip[..n]);
                }
                if nid.flags & NIF_STATE != 0 && nid.state_mask & NIS_HIDDEN != 0 {
                    let hidden = nid.state & NIS_HIDDEN != 0;
                    visible_change |= hidden != icon.hidden;
                    icon.hidden = hidden;
                }
                visible_change
            }
            NIM_DELETE => match pos {
                Some(p) => {
                    icons.remove(p);
                    true
                }
                None => false,
            },
            NIM_SETVERSION => {
                if let Some(p) = pos {
                    icons[p].version = nid.version;
                }
                false
            }
            _ => false,
        }
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let cds = &*(lp.0 as *const COPYDATASTRUCT);
        if cds.dwData == 3 && cds.cbData as usize >= std::mem::size_of::<IconIdentifier>() {
            let id = &*(cds.lpData as *const IconIdentifier);
            if id.magic == SIGNATURE {
                if let Some(r) = icon_rect(id) {
                    return r;
                }
            }
        }
        // Forward first (tray icons, AppBar messages, icon-rect queries) so Explorer keeps
        // working exactly as before; its answer is what the caller gets back.
        let explorer = EXPLORER_TRAY.with(|e| e.get());
        let mut result = 1usize;
        if !explorer.0.is_null() {
            let _ = SendMessageTimeoutW(explorer, WM_COPYDATA, wp, lp, SMTO_ABORTIFHUNG, 2000, Some(&mut result));
        }
        let cds = &*(lp.0 as *const COPYDATASTRUCT);
        if cds.dwData == 1 && cds.cbData as usize >= std::mem::size_of::<ShellTrayData>() - 4 {
            let data = &*(cds.lpData as *const ShellTrayData);
            if data.signature == SIGNATURE && apply(data.message, &data.nid) {
                let notify = NOTIFY.with(|n| n.get());
                let _ = PostMessageW(notify, NOTIFY_MSG.with(|n| n.get()), WPARAM(0), LPARAM(0));
            }
            return LRESULT(1);
        }
        return LRESULT(result as isize);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}
