//! The dock's right end, as on macOS: the Downloads stack and the Trash, and files dropped on
//! dock icons (open with that app, or recycle on the Trash).

use std::cell::RefCell;
use std::path::PathBuf;

use windows::core::{implement, w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{IDataObject, CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::jumplist;
use crate::util::log;

/// The Recycle Bin as a shell parsing name (its icon shows full / empty).
pub const BIN: &str = "shell:::{645FF040-5081-101B-9F08-00AA002F954E}";

/// Whether the Recycle Bin holds anything.
pub fn bin_full() -> bool {
    unsafe {
        let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
        SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() && info.i64NumItems > 0
    }
}

pub fn open_bin() {
    super::launch_target("shell:RecycleBinFolder");
}

/// Move files to the Recycle Bin (undoable, with Windows' own progress / prompts).
pub fn recycle(owner: HWND, files: &[String]) {
    if files.is_empty() {
        return;
    }
    // Double-NUL-terminated list.
    let mut from: Vec<u16> = Vec::new();
    for f in files {
        from.extend(f.encode_utf16());
        from.push(0);
    }
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0) as u16,
        ..Default::default()
    };
    unsafe {
        let _ = SHFileOperationW(&mut op);
    }
}

/// The user's Downloads folder.
pub fn downloads_dir() -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, HANDLE::default()).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The newest files and folders in Downloads (no hidden ones or unfinished downloads).
fn recent_downloads(dir: &PathBuf, n: usize) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut items: Vec<(std::time::SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.starts_with('.') || name == "desktop.ini" || [".crdownload", ".part", ".partial", ".tmp", ".download"].iter().any(|x| name.ends_with(x)) {
                return None;
            }
            let meta = e.metadata().ok()?;
            {
                use std::os::windows::fs::MetadataExt;
                // FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
                if meta.file_attributes() & 0x6 != 0 {
                    return None;
                }
            }
            let when = meta.created().or_else(|_| meta.modified()).ok()?;
            Some((when, path))
        })
        .collect();
    items.sort_by(|a, b| b.0.cmp(&a.0));
    items.into_iter().take(n).map(|(_, p)| p).collect()
}

/// Click on the Downloads stack: the newest downloads (with their icons), then the folder.
pub fn downloads_menu(owner: HWND) {
    const OPEN_FOLDER: usize = 1;
    const BASE: usize = 100;
    let Some(dir) = downloads_dir() else { return };
    let files = recent_downloads(&dir, 15);
    let mut bitmaps = Vec::new();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if files.is_empty() {
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &crate::i18n::h("没有下载的文件"));
        }
        for (k, f) in files.iter().enumerate() {
            let name = f.file_name().map(|n| n.to_string_lossy().replace('&', "&&")).unwrap_or_default();
            let label = crate::util::wide(name);
            let id = BASE + k;
            let _ = AppendMenuW(menu, MF_STRING, id, PCWSTR(label.as_ptr()));
            if let Some(b) = jumplist::icon_for_parsing_name(&f.to_string_lossy()) {
                let info = MENUITEMINFOW { cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32, fMask: MIIM_BITMAP, hbmpItem: b, ..Default::default() };
                let _ = SetMenuItemInfoW(menu, id as u32, false, &info);
                bitmaps.push(b);
            }
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, OPEN_FOLDER, &crate::i18n::h("在资源管理器中打开“下载”"));
        let cmd = track(owner, menu);
        let _ = DestroyMenu(menu);
        for b in bitmaps {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(b);
        }
        match cmd {
            OPEN_FOLDER => super::launch_target(&dir.to_string_lossy()),
            c if c >= BASE => {
                if let Some(f) = files.get(c - BASE) {
                    super::launch_target(&f.to_string_lossy());
                }
            }
            _ => {}
        }
    }
}

/// Right-click on the Trash: open it, or empty it (Windows asks first).
pub fn trash_menu(owner: HWND) {
    const OPEN: usize = 1;
    const EMPTY: usize = 2;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, OPEN, &crate::i18n::h("打开"));
        let flags = if bin_full() { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, flags, EMPTY, &crate::i18n::h("清空废纸篓…"));
        let cmd = track(owner, menu);
        let _ = DestroyMenu(menu);
        match cmd {
            OPEN => open_bin(),
            EMPTY => {
                let _ = SHEmptyRecycleBinW(owner, PCWSTR::null(), 0);
            }
            _ => {}
        }
    }
}

unsafe fn track(owner: HWND, menu: HMENU) -> usize {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(owner);
    let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_CENTERALIGN, pt.x, pt.y, 0, owner, None);
    let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
    cmd.0 as usize
}

/// The files being dragged (Explorer and most apps offer them as CF_HDROP).
pub(crate) fn dropped_files(data: &IDataObject) -> Vec<String> {
    let format = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let mut out = Vec::new();
    unsafe {
        let Ok(mut medium) = data.GetData(&format) else { return out };
        let drop = HDROP(medium.u.hGlobal.0);
        let n = DragQueryFileW(drop, u32::MAX, None);
        for k in 0..n {
            let len = DragQueryFileW(drop, k, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, k, Some(&mut buf));
            out.push(String::from_utf16_lossy(&buf[..len]));
        }
        ReleaseStgMedium(&mut medium);
    }
    out
}

/// What a drop on the dock does, run once the dock state is no longer borrowed.
pub enum DropAction {
    /// Open the files with this program.
    Open { program: String, files: Vec<String> },
    /// Move them to the Recycle Bin.
    Recycle(Vec<String>),
}

impl DropAction {
    pub fn run(self, owner: HWND) {
        match self {
            DropAction::Open { program, files } => {
                let args: Vec<String> = files.iter().map(|f| format!("\"{f}\"")).collect();
                let args = args.join(" ");
                if crate::launch::unelevated(&program, &args, "") {
                    return;
                }
                let (p, a, d) = (crate::util::wide(&program), crate::util::wide(&args), crate::util::wide(crate::launch::work_dir(&program)));
                unsafe {
                    let _ = ShellExecuteW(HWND::default(), w!("open"), PCWSTR(p.as_ptr()), PCWSTR(a.as_ptr()), PCWSTR(d.as_ptr()), SW_SHOWNORMAL);
                }
            }
            DropAction::Recycle(files) => recycle(owner, &files),
        }
    }
}

/// Where a drag over the dock is.
#[derive(Clone, Copy, PartialEq)]
pub enum DropPhase {
    Over,
    Leave,
    Drop,
}

/// Each bar window takes file drops.
#[implement(IDropTarget)]
struct DropTarget {
    hwnd: HWND,
    files: RefCell<Vec<String>>,
}

impl DropTarget {
    fn ask(&self, phase: DropPhase, pt: &POINTL, effect: *mut DROPEFFECT) {
        let files = self.files.borrow().clone();
        let (e, action) = crate::app::bar_drop(self.hwnd, phase, POINT { x: pt.x, y: pt.y }, &files).unwrap_or((DROPEFFECT_NONE, None));
        if !effect.is_null() {
            unsafe {
                *effect = e;
            }
        }
        if let Some(a) = action {
            a.run(self.hwnd);
        }
    }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(&self, data: Option<&IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        *self.files.borrow_mut() = data.map(dropped_files).unwrap_or_default();
        self.ask(DropPhase::Over, pt, effect);
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.ask(DropPhase::Over, pt, effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.ask(DropPhase::Leave, &POINTL::default(), std::ptr::null_mut());
        self.files.borrow_mut().clear();
        Ok(())
    }

    fn Drop(&self, data: Option<&IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        if self.files.borrow().is_empty() {
            *self.files.borrow_mut() = data.map(dropped_files).unwrap_or_default();
        }
        self.ask(DropPhase::Drop, pt, effect);
        self.files.borrow_mut().clear();
        Ok(())
    }
}

/// Let a bar window take dropped files.
pub fn register(hwnd: HWND) {
    let target: IDropTarget = DropTarget { hwnd, files: RefCell::new(Vec::new()) }.into();
    unsafe {
        if let Err(e) = RegisterDragDrop(hwnd, &target) {
            log!("drop target failed: {e}");
        }
    }
}

pub fn revoke(hwnd: HWND) {
    unsafe {
        let _ = RevokeDragDrop(hwnd);
    }
}

/// The program a dropped file can be opened with for this item (None: it doesn't take files).
pub fn program_for(exe: Option<String>) -> Option<String> {
    exe.filter(|p| {
        let l = p.to_lowercase();
        (l.ends_with(".exe") || l.ends_with(".lnk")) && !l.contains(r"\windowsapps\") && !l.ends_with(r"\applicationframehost.exe") && !l.ends_with(r"\explorer.exe")
    })
}
