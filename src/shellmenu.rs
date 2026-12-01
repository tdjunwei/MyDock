//! The system's own right-click menu for an app ("Pin to Start", "Open file location",
//! "Run as administrator", "Uninstall", …), as Start and the taskbar show it.
//!
//! The menu comes from the item's IContextMenu (for `shell:AppsFolder\<AppID>` that is the clean
//! Start-menu set). Desktop apps also get "属性", which opens the Properties of the app's Start
//! menu shortcut (or of the exe if there is none), like the taskbar's app-name menu.
//! Owner-drawn parts (icons, "Send to") need menu messages forwarded: owners call [`forward`].

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{w, Interface, HSTRING, PCSTR, PCWSTR};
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
}

/// Forward owner-draw / submenu messages to the menu being shown. Call first in the owner's
/// window procedure; Some(result) means handled.
pub fn forward(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        return None;
    }
    let menu = ACTIVE.with(|a| a.borrow().clone())?;
    unsafe {
        if let Ok(cm3) = menu.cast::<IContextMenu3>() {
            let mut result = LRESULT(0);
            if cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut result)).is_ok() {
                return Some(result);
            }
        } else if let Ok(cm2) = menu.cast::<IContextMenu2>() {
            if cm2.HandleMenuMsg(msg, wp, lp).is_ok() {
                return Some(LRESULT(0));
            }
        }
    }
    None
}

/// Show the menu for `parsing_name` at `pt`, owned by `owner`. `nested`: shown from inside
/// another menu. Returns true if a command was chosen.
pub fn show(owner: HWND, parsing_name: &str, pt: POINT, nested: bool) -> bool {
    unsafe {
        let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(parsing_name), None) else { return false };
        let Ok(cm) = item.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else { return false };
        let Ok(menu) = CreatePopupMenu() else { return false };
        if cm.QueryContextMenu(menu, 0, FIRST, LAST, CMF_NORMAL).is_err() {
            let _ = DestroyMenu(menu);
            return false;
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
            let _ = AppendMenuW(menu, MF_STRING, PROPERTIES as usize, w!("属性"));
        }

        ACTIVE.with(|a| *a.borrow_mut() = Some(cm.clone()));
        if !nested {
            let _ = SetForegroundWindow(owner);
        }
        let mut flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        if nested {
            flags |= TPM_RECURSE;
        }
        let cmd = TrackPopupMenuEx(menu, flags.0, pt.x, pt.y, owner, None).0 as u32;
        ACTIVE.with(|a| *a.borrow_mut() = None);
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));

        match cmd {
            0 => false,
            PROPERTIES => {
                if let Some(t) = target {
                    let path = shortcut_for(&t).unwrap_or(t);
                    let _ = SHObjectProperties(owner, SHOP_FILEPATH, &HSTRING::from(path), PCWSTR::null());
                }
                true
            }
            c => {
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
                let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
                true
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
