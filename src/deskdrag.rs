//! Dragging with the desktop boxes. An item pulled out of a box is a real shell drag: drop it
//! in a folder or an app like a file from Explorer, or on another box to file it there. Files
//! dragged in from Explorer (or any app) land in the box under the pointer.
//!
//! The boxes sit under the desktop's windows, so they can't be drop targets themselves. While
//! a drag from elsewhere is over a box, a nearly invisible "catcher" window follows the pointer
//! and takes the drop (see `hover`).

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::core::{implement, w, Result, HRESULT, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MODIFIERKEYS_FLAGS, MK_CONTROL, MK_SHIFT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// The left button is held for a press that began on a card. The mouse hook swallows that
/// press, so Windows' own button state never knows: the drag source asks this instead.
pub static HELD: AtomicBool = AtomicBool::new(false);
/// The catcher window is showing (the hook keeps reporting the pointer while it is).
pub static CATCHING: AtomicBool = AtomicBool::new(false);
/// One of our shell drags is running (see `drag_item`).
pub static SHELL_DRAG: AtomicBool = AtomicBool::new(false);
/// The button press handed to Windows for that drag (see `QueryContinueDrag`).
pub static PRESS_SENT: AtomicBool = AtomicBool::new(false);
/// Marks the input we send ourselves, so the mouse hook lets it through untouched.
pub const MARK: usize = 0x4D59_444B;

/// The catcher window (made on first use).
static CATCHER: AtomicIsize = AtomicIsize::new(0);

fn catcher_hwnd() -> HWND {
    HWND(CATCHER.load(Ordering::Relaxed) as *mut _)
}

thread_local! {
    /// Released over one of our cards (where the drag source let nobody else take it).
    static ON_CARD: Cell<Option<POINT>> = const { Cell::new(None) };
    /// Files dropped on the catcher, waiting for the host (see `take_drop`).
    static DROPPED: RefCell<Option<(POINT, Vec<String>, bool)>> = const { RefCell::new(None) };
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

#[implement(IDropSource)]
struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if HELD.load(Ordering::Relaxed) {
            return S_OK;
        }
        // Let go over one of our cards: ours to handle (the desktop below must not take it).
        let p = cursor();
        if super::over_card(p) {
            ON_CARD.with(|c| c.set(Some(p)));
            return DRAGDROP_S_CANCEL;
        }
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Drag a box item (its file or shell path) the way Explorer does. Returns where it was let
/// go if that was on one of our cards; a drop anywhere else was done by its target.
pub fn drag_item(host: HWND, path: &Path) -> Option<POINT> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    ON_CARD.with(|c| c.set(None));
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None) }.ok()?;
    let data: IDataObject = unsafe { item.BindToHandler(None, &BHID_DataObject) }.ok()?;
    let source: IDropSource = Source.into();
    let mouse = |flags: MOUSE_EVENT_FLAGS| {
        let input = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, dwExtraInfo: MARK, ..Default::default() } } };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    };
    let down = || unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
    // The hook kept the press from Windows (it began on a card), so drop targets would see a
    // drag without a button (Explorer then asks "Copy / Move here"). Hand Windows a press
    // first, onto our own catcher under the pointer (so no other window takes it); the real
    // release then goes through and ends the drag as usual.
    if HELD.load(Ordering::Relaxed) && !down() {
        show_catcher(Some((host, cursor(), 8)));
        PRESS_SENT.store(true, Ordering::Relaxed);
        mouse(MOUSEEVENTF_LEFTDOWN);
        for _ in 0..100 {
            if down() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        show_catcher(None);
    }
    SHELL_DRAG.store(true, Ordering::Relaxed);
    unsafe {
        let _ = SHDoDragDrop(HWND::default(), &data, &source, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
    }
    SHELL_DRAG.store(false, Ordering::Relaxed);
    // Never leave Windows holding our press: let go of it unless the user still holds the
    // button (then their release, passed through by the hook, does).
    if !HELD.load(Ordering::Relaxed) && PRESS_SENT.swap(false, Ordering::Relaxed) && down() {
        mouse(MOUSEEVENTF_LEFTUP);
    }
    HELD.store(false, Ordering::Relaxed);
    ON_CARD.with(|c| c.take())
}

/// The files of a finished drop on a box: (where, paths, move rather than copy).
pub fn take_drop() -> Option<(POINT, Vec<String>, bool)> {
    DROPPED.with(|d| d.borrow_mut().take())
}

#[implement(IDropTarget)]
struct Target {
    host: HWND,
    files: RefCell<Vec<String>>,
    /// Shows the dragged files' image over the catcher, as Explorer does.
    helper: Option<IDropTargetHelper>,
    hwnd: Cell<HWND>,
}

impl Target {
    /// Move or copy: Ctrl copies, Shift moves; otherwise move on the Desktop's drive and copy
    /// from other drives, like Explorer.
    fn effect(&self, keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT) -> DROPEFFECT {
        let files = self.files.borrow();
        if files.is_empty() {
            return DROPEFFECT_NONE;
        }
        let want = if keys.0 & MK_CONTROL.0 != 0 {
            DROPEFFECT_COPY
        } else if keys.0 & MK_SHIFT.0 != 0 {
            DROPEFFECT_MOVE
        } else {
            let drive = |p: &str| p.get(..2).map(|d| d.to_ascii_lowercase());
            let desk = super::desktop_dirs().first().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            if files.iter().all(|f| drive(f) == drive(&desk)) {
                DROPEFFECT_MOVE
            } else {
                DROPEFFECT_COPY
            }
        };
        if allowed.0 & want.0 != 0 {
            want
        } else if allowed.0 & DROPEFFECT_COPY.0 != 0 {
            DROPEFFECT_COPY
        } else if allowed.0 & DROPEFFECT_MOVE.0 != 0 {
            DROPEFFECT_MOVE
        } else {
            DROPEFFECT_NONE
        }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Option<&IDataObject>, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        *self.files.borrow_mut() = data.map(crate::bar::stacks::dropped_files).unwrap_or_default();
        unsafe {
            if !effect.is_null() {
                *effect = self.effect(keys, *effect);
            }
            if let (Some(h), Some(d)) = (&self.helper, data) {
                let p = POINT { x: pt.x, y: pt.y };
                let _ = h.DragEnter(self.hwnd.get(), d, &p, if effect.is_null() { DROPEFFECT_NONE } else { *effect });
            }
        }
        Ok(())
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe {
            if !effect.is_null() {
                *effect = self.effect(keys, *effect);
            }
            if let Some(h) = &self.helper {
                let _ = h.DragOver(&POINT { x: pt.x, y: pt.y }, if effect.is_null() { DROPEFFECT_NONE } else { *effect });
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.files.borrow_mut().clear();
        if let Some(h) = &self.helper {
            unsafe {
                let _ = h.DragLeave();
            }
        }
        Ok(())
    }

    fn Drop(&self, data: Option<&IDataObject>, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        if self.files.borrow().is_empty() {
            *self.files.borrow_mut() = data.map(crate::bar::stacks::dropped_files).unwrap_or_default();
        }
        let allowed = if effect.is_null() { DROPEFFECT_COPY | DROPEFFECT_MOVE } else { unsafe { *effect } };
        let e = self.effect(keys, allowed);
        unsafe {
            if !effect.is_null() {
                *effect = e;
            }
        }
        if let (Some(h), Some(d)) = (&self.helper, data) {
            unsafe {
                let _ = h.Drop(d, &POINT { x: pt.x, y: pt.y }, e);
            }
        }
        let files = std::mem::take(&mut *self.files.borrow_mut());
        if e != DROPEFFECT_NONE {
            DROPPED.with(|d| *d.borrow_mut() = Some((POINT { x: pt.x, y: pt.y }, files, e == DROPEFFECT_MOVE)));
            unsafe {
                let _ = PostMessageW(self.host, super::WM_DESK_DROP, WPARAM(0), LPARAM(0));
            }
        }
        show_catcher(None);
        Ok(())
    }
}

/// Hide the catcher a moment after the button is let go (once the drop has landed).
const HIDE_LATER: usize = 1;

unsafe extern "system" fn catcher_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == HIDE_LATER => {
            let _ = KillTimer(hwnd, HIDE_LATER);
            show_catcher(None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn catcher(host: HWND) -> Option<HWND> {
    let have = catcher_hwnd();
    if !have.0.is_null() {
        return Some(have);
    }
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(catcher_proc), hInstance: hinstance, lpszClassName: w!("MyDockDeskDrop"), ..Default::default() };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("MyDockDeskDrop"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .ok()?;
        // Alpha 1: invisible, but still under the pointer for the drag.
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
        let helper: Option<IDropTargetHelper> = windows::Win32::System::Com::CoCreateInstance(&CLSID_DragDropHelper, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER).ok();
        let target: IDropTarget = Target { host, files: RefCell::new(Vec::new()), helper, hwnd: Cell::new(hwnd) }.into();
        let _ = RegisterDragDrop(hwnd, &target);
        CATCHER.store(hwnd.0 as isize, Ordering::Relaxed);
        Some(hwnd)
    }
}

/// Put the catcher under the pointer at `at` (None: hide it).
pub fn show_catcher(at: Option<(HWND, POINT, i32)>) {
    let shown = catcher_hwnd();
    unsafe {
        match at {
            Some((host, p, size)) => {
                let Some(hwnd) = catcher(host) else { return };
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, p.x - size / 2, p.y - size / 2, size, size, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                CATCHING.store(true, Ordering::Relaxed);
            }
            None if !shown.0.is_null() => {
                let _ = ShowWindow(shown, SW_HIDE);
                CATCHING.store(false, Ordering::Relaxed);
            }
            None => {}
        }
    }
}

/// The catcher's window class (the hook treats it as part of the desktop).
pub const CATCHER_CLASS: &str = "MyDockDeskDrop";

/// The button was let go during a drag from elsewhere: hide the catcher soon.
pub fn released() {
    let hwnd = catcher_hwnd();
    if !hwnd.0.is_null() {
        unsafe {
            SetTimer(hwnd, HIDE_LATER, 400, None);
        }
    }
}
