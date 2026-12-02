//! The system's own right-click menu for an app ("Pin to Start", "Open file location",
//! "Run as administrator", "Uninstall", …), as Start and the taskbar show it.
//!
//! The menu comes from the item's IContextMenu (for `shell:AppsFolder\<AppID>` that is the clean
//! Start-menu set). Desktop apps also get "属性", which opens the Properties of the app's Start
//! menu shortcut (or of the exe if there is none), like the taskbar's app-name menu.
//! Owner-drawn parts (icons, "Send to") need menu messages forwarded: owners call [`forward`].

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, HSTRING, PCSTR, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const PKEY_LINK_TARGET: PROPERTYKEY =
    PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xB9B4B3FC_2B51_4A42_B5D8_324146AFCF25), pid: 2 };
const FIRST: u32 = 1;
const LAST: u32 = 0x7FFF;
const PROPERTIES: u32 = LAST + 1;

thread_local! {
    /// The context menu being shown, for message forwarding.
    static ACTIVE: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
    /// exe path (lowercase) -> Start menu shortcut, built on first use.
    static LINKS: RefCell<Option<HashMap<String, String>>> = const { RefCell::new(None) };
    /// The menu being shown is for an app MyDock shows as pinned: (menu, pinned).
    static PIN_MENU: std::cell::Cell<Option<(HMENU, bool)>> = const { std::cell::Cell::new(None) };
}

/// Forward owner-draw / submenu messages to the menu being shown. Call first in the owner's
/// window procedure; Some(result) means handled.
pub fn forward(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        return None;
    }
    let menu = ACTIVE.with(|a| a.borrow().clone())?;
    unsafe {
        let mut out = None;
        if let Ok(cm3) = menu.cast::<IContextMenu3>() {
            let mut result = LRESULT(0);
            if cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut result)).is_ok() {
                out = Some(result);
            }
        } else if let Ok(cm2) = menu.cast::<IContextMenu2>() {
            if cm2.HandleMenuMsg(msg, wp, lp).is_ok() {
                out = Some(LRESULT(0));
            }
        }
        // The shell fills in some items (Pin to Start) only as the menu pops up.
        if msg == WM_INITMENUPOPUP {
            if let Some((m, pinned)) = PIN_MENU.with(|p| p.get()) {
                if m.0 as usize == wp.0 {
                    adjust_pins(&menu, m, pinned);
                }
            }
        }
        out
    }
}

/// Make the menu's Start pin items match MyDock's pinned list: when pinned, hide the shell's
/// "Pin to Start" and offer our own unpin unless Windows offers one. Safe to call repeatedly.
unsafe fn adjust_pins(cm: &IContextMenu, menu: HMENU, pinned: bool) {
    if !pinned {
        return;
    }
    let mut has_unpin = false;
    let mut pin_at = None;
    for i in (0..GetMenuItemCount(menu).max(0)).rev() {
        let id = GetMenuItemID(menu, i);
        if id == u32::MAX || id < FIRST || id > LAST {
            continue;
        }
        match verb_of(cm, id - FIRST).to_ascii_lowercase().as_str() {
            "pintostartscreen" => {
                let _ = DeleteMenu(menu, i as u32, MF_BYPOSITION);
                pin_at = Some(i as u32);
            }
            "unpinfromstart" => has_unpin = true,
            _ => {}
        }
    }
    let ours = GetMenuState(menu, UNPIN_OWN, MF_BYCOMMAND) != u32::MAX;
    if has_unpin && ours {
        let _ = DeleteMenu(menu, UNPIN_OWN, MF_BYCOMMAND);
    } else if !has_unpin && !ours {
        let _ = InsertMenuW(menu, pin_at.unwrap_or(0), MF_BYPOSITION | MF_STRING, UNPIN_OWN as usize, &crate::i18n::h("从“开始”屏幕取消固定"));
    }
}

const UNPIN_OWN: u32 = LAST + 2;

/// What was picked in [`show_pins`].
pub enum Choice {
    Nothing,
    /// A shell command; carries its canonical verb ("pintostartscreen", "unpinfromstart", ...).
    Verb(String),
    /// Our own "Unpin from Start" (for a pin Windows does not know about).
    UnpinOwn,
    /// One of the entries given to [`show_with_extra`].
    Extra(u32),
}

/// Ids of [`show_with_extra`]'s entries (after the shell's own and ours).
const EXTRA_BASE: u32 = LAST + 100;

thread_local! {
    /// A submenu to add on top for the next menu: (title, entries).
    static EXTRA: RefCell<Option<(String, Vec<(u32, String)>)>> = const { RefCell::new(None) };
}

/// The shell's menu for `parsing_name` (see [`show_pins`]) with a submenu of our own on top (`title` ▸ `entries`): picking one of those
/// returns `Choice::Extra(its id)`.
pub fn show_with_extra(owner: HWND, parsing_name: &str, pt: POINT, title: &str, entries: &[(u32, String)]) -> Choice {
    EXTRA.with(|e| *e.borrow_mut() = Some((title.to_string(), entries.to_vec())));
    let choice = show_pins(owner, parsing_name, pt, false, None);
    EXTRA.with(|e| *e.borrow_mut() = None);
    choice
}

/// Canonical verb of a context-menu command (id offset already removed).
unsafe fn verb_of(cm: &IContextMenu, offset: u32) -> String {
    let mut buf = [0u16; 128];
    if cm
        .GetCommandString(offset as usize, GCS_VERBW, None, windows::core::PSTR(buf.as_mut_ptr() as *mut u8), buf.len() as u32)
        .is_ok()
    {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        return String::from_utf16_lossy(&buf[..n]);
    }
    String::new()
}

/// Show the shell's menu for `parsing_name` at `pt`, owned by `owner` (`nested`: shown from
/// inside another menu), aware of the Start pins as MyDock shows them: `pinned` Some(true) hides the
/// shell's "Pin to Start" and, if Windows has no "Unpin from Start" for it, adds ours.
pub fn show_pins(owner: HWND, parsing_name: &str, pt: POINT, nested: bool, pinned: Option<bool>) -> Choice {
    unsafe {
        let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(parsing_name), None) else { return Choice::Nothing };
        let Ok(cm) = item.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else { return Choice::Nothing };
        let Ok(menu) = CreatePopupMenu() else { return Choice::Nothing };
        if cm.QueryContextMenu(menu, 0, FIRST, LAST, CMF_NORMAL).is_err() {
            let _ = DestroyMenu(menu);
            return Choice::Nothing;
        }
        if let Some(p) = pinned {
            adjust_pins(&cm, menu, p);
            PIN_MENU.with(|m| m.set(Some((menu, p))));
        }
        // Desktop apps listed in AppsFolder: add Properties of their shortcut / exe.
        let target = parsing_name
            .starts_with("shell:AppsFolder\\")
            .then(|| item.cast::<IShellItem2>().ok())
            .flatten()
            .and_then(|i| i.GetString(&PKEY_LINK_TARGET).ok())
            .and_then(|p| {
                let s = p.to_string().ok();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            })
            .filter(|t| !t.is_empty());
        if target.is_some() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, PROPERTIES as usize, &crate::i18n::h("属性"));
        }

        // Our submenu on top.
        if let Some((title, entries)) = EXTRA.with(|e| e.borrow().clone()) {
            if let Ok(sub) = CreatePopupMenu() {
                for (id, label) in &entries {
                    let w = HSTRING::from(label.replace('&', "&&"));
                    let _ = AppendMenuW(sub, MF_STRING, (EXTRA_BASE + id) as usize, &w);
                }
                let t = HSTRING::from(title);
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_POPUP, sub.0 as usize, &t);
                let _ = InsertMenuW(menu, 1, MF_BYPOSITION | MF_SEPARATOR, 0, PCWSTR::null());
            }
        }
        ACTIVE.with(|a| *a.borrow_mut() = Some(cm.clone()));
        if !nested {
            let _ = SetForegroundWindow(owner);
        }
        let mut flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        if nested {
            flags |= TPM_RECURSE;
        }
        let cmd = crate::menu::track_hmenu(menu, flags, pt.x, pt.y, owner) as u32;
        ACTIVE.with(|a| *a.borrow_mut() = None);
        PIN_MENU.with(|m| m.set(None));
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));

        match cmd {
            0 => Choice::Nothing,
            UNPIN_OWN => Choice::UnpinOwn,
            c if c >= EXTRA_BASE => Choice::Extra(c - EXTRA_BASE),
            PROPERTIES => {
                if let Some(t) = target {
                    let path = shortcut_for(&t).unwrap_or(t);
                    let _ = SHObjectProperties(owner, SHOP_FILEPATH, &HSTRING::from(path), PCWSTR::null());
                }
                Choice::Verb(String::new())
            }
            c => {
                let name = verb_of(&cm, c - FIRST);
                if name.eq_ignore_ascii_case("open") && crate::launch::unelevated(parsing_name, "", "") {
                    return Choice::Verb(name);
                }
                let verb = (c - FIRST) as usize;
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: 0x4000 /* CMIC_MASK_UNICODE */ | CMIC_MASK_PTINVOKE,
                    hwnd: owner,
                    lpVerb: PCSTR(verb as *const u8),
                    lpVerbW: PCWSTR(verb as *const u16),
                    nShow: SW_SHOWNORMAL.0,
                    ptInvoke: pt,
                    ..Default::default()
                };
                // Windows 11 ignores Pin/Unpin to Start from other apps; the caller keeps its
                // own list for those. Still ask, in case this system honours it.
                let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
                Choice::Verb(name)
            }
        }
    }
}

/// The Start menu shortcut that launches `exe`, if any.
fn shortcut_for(exe: &str) -> Option<String> {
    let key = exe.to_lowercase();
    LINKS.with(|cell| {
        let mut links = cell.borrow_mut();
        let map = links.get_or_insert_with(scan_start_menu);
        map.get(&key).cloned()
    })
}

fn scan_start_menu() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(link) = (unsafe { CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) }) else { return map };
    let Ok(file) = link.cast::<IPersistFile>() else { return map };
    for id in [FOLDERID_Programs, FOLDERID_CommonPrograms] {
        let Ok(dir) = (unsafe { SHGetKnownFolderPath(&id, KNOWN_FOLDER_FLAG(0), None) }) else { continue };
        let root = unsafe { dir.to_string().unwrap_or_default() };
        unsafe { CoTaskMemFree(Some(dir.0 as *const _)) };
        let mut stack = vec![std::path::PathBuf::from(root)];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                    let name = HSTRING::from(p.as_os_str());
                    unsafe {
                        if file.Load(&name, STGM_READ).is_ok() {
                            let mut buf = [0u16; 520];
                            if link.GetPath(&mut buf, std::ptr::null_mut(), 0).is_ok() {
                                let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
                                if n > 0 {
                                    map.entry(String::from_utf16_lossy(&buf[..n]).to_lowercase())
                                        .or_insert_with(|| p.to_string_lossy().into_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    map
}
