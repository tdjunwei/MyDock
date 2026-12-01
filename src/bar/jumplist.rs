//! Jump lists: the per-app menu Windows shows when a taskbar button is right-clicked
//! (custom categories such as Chrome's "Most visited", Recent / Frequent, and Tasks such as
//! Edge's "New InPrivate window").
//!
//! * The app's AppUserModelID is the window's explicit one, or else the *implicit* one the shell
//!   derives from the exe path (leading known folder replaced by its GUID, e.g.
//!   `{6D809377-…}\LGHUB\lghub.exe`).
//! * Custom categories and tasks live in `%APPDATA%\Microsoft\Windows\Recent\CustomDestinations\
//!   <crc64(APPID)>.customDestinations-ms`: a small header, then per category a list of
//!   serialized shell objects (CLSID + IPersistStream data), each list ended by 0xBABFFBAB.
//! * Recent / Frequent come from the documented IApplicationDocumentLists.

use windows::core::{Interface, Result, GUID, HSTRING, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantToBoolean, PropVariantToStringAlloc};
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::Common::IObjectArray;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const FOOTER: u32 = 0xBABF_FBAB;
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9), pid: 2 };
const PKEY_SEPARATOR: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 6 };
/// How many recent / frequent items Windows shows by default.
const MAX_DOCS: u32 = 10;

pub enum Target {
    Link(IShellLinkW),
    Item(IShellItem),
}

pub enum Entry {
    Item { title: String, target: Target },
    Separator,
}

pub struct Section {
    pub name: String,
    pub entries: Vec<Entry>,
}

/// The AppUserModelID the shell uses for `hwnd`'s taskbar button.
pub fn app_id(hwnd: HWND) -> Option<String> {
    super::tasks::app_id(hwnd).or_else(|| package_app_id(hwnd)).or_else(|| {
        let path = super::tasks::exe_path(hwnd)?;
        // File Explorer windows carry no explicit ID but use this one.
        if path.to_lowercase().ends_with("\\windows\\explorer.exe") {
            return Some("Microsoft.Windows.Explorer".to_string());
        }
        Some(implicit_app_id(&path))
    })
}

/// AppID of a packaged (MSIX / Store) app's process, e.g. `5319275A.WhatsAppDesktop_…!App`.
fn package_app_id(hwnd: HWND) -> Option<String> {
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let err = GetApplicationUserModelId(process, &mut len, windows::core::PWSTR(buf.as_mut_ptr()));
        let _ = CloseHandle(process);
        if err != ERROR_SUCCESS || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize - 1]))
    }
}

/// The shell's implicit AppID for an executable path.
fn implicit_app_id(path: &str) -> String {
    let folders = [
        FOLDERID_System,
        FOLDERID_SystemX86,
        FOLDERID_ProgramFilesCommonX64,
        FOLDERID_ProgramFilesCommonX86,
        FOLDERID_ProgramFilesX64,
        FOLDERID_ProgramFilesX86,
        FOLDERID_Windows,
    ];
    let lower = path.to_lowercase();
    let mut best: Option<(usize, GUID)> = None;
    for id in folders {
        let Some(dir) = known_folder(&id) else { continue };
        let dir = dir.to_lowercase();
        let starts = lower.starts_with(&dir) && lower[dir.len()..].starts_with('\\');
        if starts && best.map_or(true, |(n, _)| dir.len() > n) {
            best = Some((dir.len(), id));
        }
    }
    match best {
        Some((n, g)) => format!("{}{}", guid_string(&g), &path[n..]),
        None => path.to_string(),
    }
}

fn known_folder(id: &GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn guid_string(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1, g.data2, g.data3, g.data4[0], g.data4[1], g.data4[2], g.data4[3], g.data4[4], g.data4[5], g.data4[6], g.data4[7]
    )
}

/// File name hash of an AppID's jump list files.
fn crc64(app_id: &str) -> String {
    const POLY: u64 = 0x92C6_4265_D321_39A4;
    let mut crc = u64::MAX;
    for unit in app_id.to_uppercase().encode_utf16() {
        for b in unit.to_le_bytes() {
            let mut c = (crc ^ b as u64) & 0xFF;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            }
            crc = c ^ (crc >> 8);
        }
    }
    format!("{crc:x}")
}

/// The app's jump list, in the order Windows shows it (tasks last).
pub fn load(app_id: &str) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut tasks = None;
    let mut has_custom_list = false;
    if let Some(dir) = std::env::var_os("APPDATA") {
        let file = std::path::Path::new(&dir)
            .join("Microsoft\\Windows\\Recent\\CustomDestinations")
            .join(format!("{}.customDestinations-ms", crc64(app_id)));
        if let Ok(data) = std::fs::read(&file) {
            if let Some(cats) = unsafe { parse_custom(&data).ok() } {
                has_custom_list = true;
                for cat in cats {
                    match cat {
                        Category::Custom(s) => sections.push(s),
                        Category::Known(1) => sections.extend(documents(app_id, ADLT_FREQUENT, crate::i18n::tr("常用"))),
                        Category::Known(_) => sections.extend(documents(app_id, ADLT_RECENT, crate::i18n::tr("最近"))),
                        Category::Tasks(s) => tasks = Some(s),
                    }
                }
            }
        }
    }
    // Apps without their own list get the default "Recent" category.
    if !has_custom_list {
        sections.extend(documents(app_id, ADLT_RECENT, crate::i18n::tr("最近")));
    }
    sections.extend(tasks);
    sections.retain(|s| s.entries.iter().any(|e| matches!(e, Entry::Item { .. })));
    sections
}

enum Category {
    Custom(Section),
    Known(u32),
    Tasks(Section),
}

unsafe fn parse_custom(data: &[u8]) -> Result<Vec<Category>> {
    let stream = SHCreateMemStream(Some(data)).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    let _version = read_u32(&stream)?;
    let count = read_u32(&stream)?;
    let _reserved = read_u32(&stream)?;
    let mut out = Vec::new();
    for _ in 0..count.min(64) {
        match read_u32(&stream)? {
            0 => {
                let len = read_u16(&stream)? as usize;
                let mut name = vec![0u8; len * 2];
                read(&stream, &mut name)?;
                let name: Vec<u16> = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let name = indirect(&String::from_utf16_lossy(&name));
                let entries = read_entries(&stream)?;
                out.push(Category::Custom(Section { name, entries }));
            }
            1 => out.push(Category::Known(read_u32(&stream)?)),
            2 => out.push(Category::Tasks(Section { name: crate::i18n::tr("任务").into(), entries: read_entries(&stream)? })),
            _ => break,
        }
        if read_u32(&stream)? != FOOTER {
            break;
        }
    }
    Ok(out)
}

unsafe fn read_entries(stream: &IStream) -> Result<Vec<Entry>> {
    let count = read_u32(stream)?;
    let mut out = Vec::new();
    for _ in 0..count.min(100) {
        let mut clsid = [0u8; 16];
        read(stream, &mut clsid)?;
        let clsid = GUID::from_values(
            u32::from_le_bytes([clsid[0], clsid[1], clsid[2], clsid[3]]),
            u16::from_le_bytes([clsid[4], clsid[5]]),
            u16::from_le_bytes([clsid[6], clsid[7]]),
            [clsid[8], clsid[9], clsid[10], clsid[11], clsid[12], clsid[13], clsid[14], clsid[15]],
        );
        let object: IPersistStream = CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)?;
        object.Load(stream)?;
        if let Some(e) = entry(&object.cast()?) {
            out.push(e);
        }
    }
    Ok(out)
}

unsafe fn read(stream: &IStream, buf: &mut [u8]) -> Result<()> {
    let mut got = 0u32;
    stream.Read(buf.as_mut_ptr() as *mut _, buf.len() as u32, Some(&mut got)).ok()?;
    if got as usize != buf.len() {
        return Err(E_FAIL.into());
    }
    Ok(())
}

unsafe fn read_u32(stream: &IStream) -> Result<u32> {
    let mut b = [0u8; 4];
    read(stream, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

unsafe fn read_u16(stream: &IStream) -> Result<u16> {
    let mut b = [0u8; 2];
    read(stream, &mut b)?;
    Ok(u16::from_le_bytes(b))
}

/// Resolve "@dll,-id" style resource strings.
fn indirect(s: &str) -> String {
    if !s.starts_with('@') {
        return s.to_string();
    }
    let mut buf = [0u16; 512];
    unsafe {
        if SHLoadIndirectString(&HSTRING::from(s), &mut buf, None).is_ok() {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return String::from_utf16_lossy(&buf[..n]);
        }
    }
    s.to_string()
}

/// Turn a shell link / shell item into a menu entry.
unsafe fn entry(object: &windows::core::IUnknown) -> Option<Entry> {
    if let Ok(link) = object.cast::<IShellLinkW>() {
        let store: Option<IPropertyStore> = link.cast().ok();
        if let Some(store) = &store {
            if let Ok(v) = store.GetValue(&PKEY_SEPARATOR) {
                if PropVariantToBoolean(&v).map(|b| b.as_bool()).unwrap_or(false) {
                    return Some(Entry::Separator);
                }
            }
        }
        let mut title = store.and_then(|s| s.GetValue(&PKEY_TITLE).ok()).and_then(|v| prop_string(&v)).map(|t| indirect(&t));
        if title.as_deref().map_or(true, str::is_empty) {
            title = link
                .GetIDList()
                .ok()
                .and_then(|pidl| {
                    let item: Option<IShellItem> = SHCreateItemFromIDList(pidl).ok();
                    CoTaskMemFree(Some(pidl as *const _));
                    item
                })
                .and_then(|i| display_name(&i));
        }
        return Some(Entry::Item { title: title?, target: Target::Link(link) });
    }
    let item: IShellItem = object.cast().ok()?;
    Some(Entry::Item { title: display_name(&item)?, target: Target::Item(item) })
}

fn prop_string(v: &PROPVARIANT) -> Option<String> {
    unsafe {
        let p = PropVariantToStringAlloc(v).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn display_name(item: &IShellItem) -> Option<String> {
    unsafe {
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Recent or frequent documents of the app.
fn documents(app_id: &str, kind: APPDOCLISTTYPE, name: &str) -> Option<Section> {
    unsafe {
        let lists: IApplicationDocumentLists = CoCreateInstance(&ApplicationDocumentLists, None, CLSCTX_INPROC_SERVER).ok()?;
        lists.SetAppID(&HSTRING::from(app_id)).ok()?;
        let array: IObjectArray = lists.GetList(kind, MAX_DOCS).ok()?;
        let mut entries = Vec::new();
        for i in 0..array.GetCount().unwrap_or(0) {
            if let Ok(obj) = array.GetAt::<windows::core::IUnknown>(i) {
                entries.extend(entry(&obj));
            }
        }
        Some(Section { name: name.to_string(), entries })
    }
}

/// The app's display name (as in Start / the taskbar).
pub fn app_name(app_id: &str) -> Option<String> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(format!("shell:AppsFolder\\{app_id}")), None).ok()?;
        display_name(&item)
    }
}

/// Open an entry the way the shell would.
pub fn invoke(target: &Target) {
    unsafe {
        match target {
            Target::Link(link) => {
                let Ok(pidl) = link.GetIDList() else { return };
                let mut args = [0u16; 2048];
                let mut dir = [0u16; 520];
                let _ = link.GetArguments(&mut args);
                let _ = link.GetWorkingDirectory(&mut dir);
                let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(0)]);
                if crate::launch::unelevated_pidl(pidl, &text(&args), &text(&dir)) {
                    CoTaskMemFree(Some(pidl as *const _));
                    return;
                }
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    fMask: SEE_MASK_INVOKEIDLIST,
                    lpIDList: pidl as *mut _,
                    lpParameters: if args[0] != 0 { PCWSTR(args.as_ptr()) } else { PCWSTR::null() },
                    lpDirectory: if dir[0] != 0 { PCWSTR(dir.as_ptr()) } else { PCWSTR::null() },
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = ShellExecuteExW(&mut info);
                CoTaskMemFree(Some(pidl as *const _));
            }
            Target::Item(item) => {
                let Ok(pidl) = SHGetIDListFromObject(item) else { return };
                if crate::launch::unelevated_pidl(pidl, "", "") {
                    CoTaskMemFree(Some(pidl as *const _));
                    return;
                }
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    fMask: SEE_MASK_INVOKEIDLIST,
                    lpIDList: pidl as *mut _,
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = ShellExecuteExW(&mut info);
                CoTaskMemFree(Some(pidl as *const _));
            }
        }
    }
}

/// A small icon for a menu item (32-bit premultiplied DIB), or None.
pub fn icon(target: &Target) -> Option<HBITMAP> {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        match target {
            Target::Link(link) => {
                let mut path = [0u16; 520];
                let mut index = 0i32;
                if link.GetIconLocation(&mut path, &mut index).is_ok() && path[0] != 0 {
                    let mut expanded = [0u16; 520];
                    let n = windows::Win32::System::Environment::ExpandEnvironmentStringsW(PCWSTR(path.as_ptr()), Some(&mut expanded));
                    let src = if n > 0 { expanded.as_ptr() } else { path.as_ptr() };
                    let mut small = HICON::default();
                    if ExtractIconExW(PCWSTR(src), index, None, Some(&mut small), 1) > 0 && !small.0.is_null() {
                        let bmp = icon_bitmap(small, size);
                        let _ = DestroyIcon(small);
                        if bmp.is_some() {
                            return bmp;
                        }
                    }
                }
                let pidl = link.GetIDList().ok()?;
                let item: Option<IShellItem> = SHCreateItemFromIDList(pidl).ok();
                CoTaskMemFree(Some(pidl as *const _));
                image(&item?, size)
            }
            Target::Item(item) => image(item, size),
        }
    }
}

/// Icon of a shell item (by path / AppsFolder id) for the app-name entry.
pub fn icon_for_parsing_name(name: &str) -> Option<HBITMAP> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(name), None).ok()?;
        image(&item, GetSystemMetrics(SM_CXSMICON).max(16))
    }
}

unsafe fn image(item: &IShellItem, size: i32) -> Option<HBITMAP> {
    let factory: IShellItemImageFactory = item.cast().ok()?;
    factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY).ok()
}

/// Draw an icon into a 32-bit DIB with alpha (what menus expect for MIIM_BITMAP).
unsafe fn icon_bitmap(icon: HICON, size: i32) -> Option<HBITMAP> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = CreateCompatibleDC(None);
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    let old = SelectObject(dc, bmp);
    let _ = DrawIconEx(dc, 0, 0, icon, size, size, 0, None, DI_NORMAL);
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    // Old icons without an alpha channel come out fully transparent: make them opaque.
    let px = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        for p in px.chunks_exact_mut(4) {
            if p[0] | p[1] | p[2] != 0 {
                p[3] = 255;
            }
        }
    }
    Some(bmp)
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc64_matches_shell() {
        assert_eq!(super::crc64("Microsoft.Windows.Explorer"), "f01b4d95cf55d32a");
        assert_eq!(super::crc64("MSEdge"), "ccba5a5986c77e43");
    }
}



