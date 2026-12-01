//! Background icon decoding for the start menu.
//!
//! Getting an app's icon (shell image factory / package logo PNG), trimming its transparent
//! border and scaling it is the slow part (tens of ms each). A worker thread does all of it and
//! hands back small premultiplied-BGRA buffers; the UI thread only turns those into D2D bitmaps,
//! which is nearly free — so the menu opens instantly and scrolling never waits on icons.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::DeleteObject;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY};

use crate::util::wide;

/// Size of the decoded icons (enough for 44 DIP at up to ~200 % scale).
pub const ICON_PX: u32 = 96;

#[derive(Clone)]
pub enum Source {
    /// A packaged app's AUMID: manifest logo, falling back to the shell image.
    Package(String),
    /// Any shell parsing name (shell:AppsFolder\…, or a file path).
    Shell(String),
}

pub struct Decoded {
    pub key: String,
    /// ICON_PX² premultiplied BGRA, or None if no icon could be produced.
    pub pixels: Option<Vec<u8>>,
}

pub struct IconLoader {
    tx: Sender<(String, Source)>,
    pub done: Arc<Mutex<Vec<Decoded>>>,
}

impl IconLoader {
    /// `notify` runs on the worker after each decoded icon.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = channel::<(String, Source)>();
        let done = Arc::new(Mutex::new(Vec::new()));
        let out = done.clone();
        std::thread::spawn(move || unsafe {
            // STA: some shell icon handlers only work in a single-threaded apartment.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let Ok(wic) = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) else { return };
            while let Ok((key, source)) = rx.recv() {
                let pixels = decode(&wic, &source).ok();
                if let Ok(mut d) = out.lock() {
                    d.push(Decoded { key, pixels });
                }
                notify();
            }
        });
        Self { tx, done }
    }

    pub fn request(&self, key: String, source: Source) {
        let _ = self.tx.send((key, source));
    }
}

unsafe fn decode(wic: &IWICImagingFactory, source: &Source) -> Result<Vec<u8>> {
    pixels(wic, source, ICON_PX)
}

/// An icon as `px`×`px` premultiplied BGRA, trimmed of transparent borders and scaled to
/// fill the square (shared by the start menu, desktop boxes and dock).
pub unsafe fn pixels(wic: &IWICImagingFactory, source: &Source, px: u32) -> Result<Vec<u8>> {
    let image: IWICBitmapSource = match source {
        Source::Package(aumid) => match crate::appx::logo_for_aumid(aumid) {
            Some(png) => from_file(wic, &png)?,
            None => from_shell(wic, &format!("shell:AppsFolder\\{aumid}"))?,
        },
        // Internet shortcuts (Steam / Epic games…): the shell hands back a small icon with an
        // arrow overlay; take the large icon straight from the file they point at.
        Source::Shell(path) if path.to_lowercase().ends_with(".url") => match url_icon(wic, path) {
            Some(image) => image,
            None => from_shell(wic, path)?,
        },
        // Everything else: the icon itself, the way Explorer finds it (icon location of the
        // item → extracted at 256 px). The rendered image the shell returns instead puts icons
        // that lack large sizes small inside a framed box.
        Source::Shell(path) => match extracted(wic, path).or_else(|| by_target(wic, path)) {
            Some(image) => image,
            None => from_shell(wic, path)?,
        },
    };
    let trimmed = trim(wic, &image)?;
    let scaler = wic.CreateBitmapScaler()?;
    scaler.Initialize(&trimmed, px, px, WICBitmapInterpolationModeHighQualityCubic)?;
    let conv = pbgra(wic, &scaler.cast()?)?;
    let mut out = vec![0u8; (px * px * 4) as usize];
    conv.CopyPixels(std::ptr::null(), px * 4, &mut out)?;
    Ok(out)
}

unsafe fn pbgra(wic: &IWICImagingFactory, src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
    let conv = wic.CreateFormatConverter()?;
    conv.Initialize(src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
    conv.cast()
}

unsafe fn from_file(wic: &IWICImagingFactory, path: &PathBuf) -> Result<IWICBitmapSource> {
    let name = wide(path);
    let decoder = wic.CreateDecoderFromFilename(windows::core::PCWSTR(name.as_ptr()), None, windows::Win32::Foundation::GENERIC_READ, WICDecodeMetadataCacheOnLoad)?;
    let frame = decoder.GetFrame(0)?;
    // Materialize: the decoder/file can go away.
    let bmp = wic.CreateBitmapFromSource(&pbgra(wic, &frame.cast()?)?, WICBitmapCacheOnLoad)?;
    bmp.cast()
}

unsafe fn from_shell(wic: &IWICImagingFactory, path: &str) -> Result<IWICBitmapSource> {
    let image = shell_image(wic, path, ICON_PX)?;
    // Icons without large sizes come back small inside a framed box: ask for the small size
    // instead, which comes back unframed (and is scaled up afterwards).
    if framed(&image) {
        if let Ok(small) = shell_image(wic, path, 48) {
            return Ok(small);
        }
    }
    Ok(image)
}

/// Whether a shell image is a small icon drawn inside a box frame: an opaque edge with a
/// transparent band just inside it.
unsafe fn framed(image: &IWICBitmapSource) -> bool {
    let (mut w, mut h) = (0u32, 0u32);
    if image.GetSize(&mut w, &mut h).is_err() || w < 16 || h < 16 {
        return false;
    }
    let mut px = vec![0u8; (w * h * 4) as usize];
    if image.CopyPixels(std::ptr::null(), w * 4, &mut px).is_err() {
        return false;
    }
    let alpha = |x: u32, y: u32| px[((y * w + x) * 4 + 3) as usize];
    let (mx, my) = (w / 2, h / 2);
    let edge = [alpha(mx, 0), alpha(mx, h - 1), alpha(0, my), alpha(w - 1, my)];
    let inside = [alpha(mx, 4), alpha(mx, h - 5), alpha(4, my), alpha(w - 5, my)];
    edge.iter().all(|&a| a > 150) && inside.iter().all(|&a| a < 40)
}

/// A file's thumbnail (a video's frame) as `w`×`h` premultiplied BGRA pixels (stretched).
pub unsafe fn thumbnail_pixels(wic: &IWICImagingFactory, path: &std::path::Path, w: u32, h: u32) -> Result<Vec<u8>> {
    use windows::Win32::UI::Shell::SIIGBF_THUMBNAILONLY;
    let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
    let factory: IShellItemImageFactory = item.cast()?;
    let hbm = factory.GetImage(SIZE { cx: 256, cy: 256 }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)?;
    let result = (|| -> Result<Vec<u8>> {
        let b = wic.CreateBitmapFromHBITMAP(hbm, None, WICBitmapUseAlpha)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&b, w, h, WICBitmapInterpolationModeFant)?;
        let conv = pbgra(wic, &scaler.cast()?)?;
        let mut out = vec![0u8; (w * h * 4) as usize];
        conv.CopyPixels(std::ptr::null(), w * 4, &mut out)?;
        Ok(out)
    })();
    let _ = DeleteObject(hbm);
    result
}

unsafe fn shell_image(wic: &IWICImagingFactory, path: &str, size: u32) -> Result<IWICBitmapSource> {
    let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
    let factory: IShellItemImageFactory = item.cast()?;
    // Ask for the size we use: old executables have no 256 px icon and would
    // come back as the generic exe icon.
    let hbm = factory.GetImage(SIZE { cx: size as i32, cy: size as i32 }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)?;
    let result = (|| -> Result<IWICBitmapSource> {
        let b = wic.CreateBitmapFromHBITMAP(hbm, None, WICBitmapUsePremultipliedAlpha)?;
        let copy = wic.CreateBitmapFromSource(&pbgra(wic, &b.cast()?)?, WICBitmapCacheOnLoad)?;
        copy.cast()
    })();
    let _ = DeleteObject(hbm);
    result
}

/// The item's icon at 256 px via its IExtractIconW (what Explorer uses before rendering).
unsafe fn extracted(wic: &IWICImagingFactory, path: &str) -> Option<IWICBitmapSource> {
    use windows::Win32::UI::Shell::{IExtractIconW, SHDefExtractIconW, BHID_SFUIObject, GIL_FORSHELL};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};
    let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
    let ext: IExtractIconW = item.BindToHandler(None, &BHID_SFUIObject).ok()?;
    let mut file = [0u16; 520];
    let (mut index, mut flags) = (0i32, 0u32);
    ext.GetIconLocation(GIL_FORSHELL, &mut file, &mut index, &mut flags).ok()?;
    let size = 256u32 | (16 << 16);
    let (mut large, mut small) = (HICON::default(), HICON::default());
    let _ = ext.Extract(windows::core::PCWSTR(file.as_ptr()), index as u32, Some(&mut large), Some(&mut small), size);
    if !small.0.is_null() {
        let _ = DestroyIcon(small);
    }
    if large.0.is_null() && file[0] != 0 {
        // S_FALSE: "extract it yourself" from the file location.
        let _ = SHDefExtractIconW(windows::core::PCWSTR(file.as_ptr()), index, 0, Some(&mut large), None, size);
    }
    if large.0.is_null() {
        return None;
    }
    let bmp = wic.CreateBitmapFromHICON(large).ok();
    let _ = DestroyIcon(large);
    let copy = wic.CreateBitmapFromSource(&pbgra(wic, &bmp?.cast().ok()?).ok()?, WICBitmapCacheOnLoad).ok()?;
    copy.cast().ok()
}

/// Start menu entries the shell can't give an icon location for (explicit AppIDs, direct exe
/// paths, steam:// links…): use the icon of what they launch — the target exe, or the .url
/// shortcut in the Start menu folders that has this link.
unsafe fn by_target(wic: &IWICImagingFactory, path: &str) -> Option<IWICBitmapSource> {
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
    use windows::Win32::UI::Shell::IShellItem2;
    const PKEY_LINK_TARGET: PROPERTYKEY = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xB9B4B3FC_2B51_4A42_B5D8_324146AFCF25), pid: 2 };
    let rest = path.strip_prefix("shell:AppsFolder\\").unwrap_or(path);
    let target = SHCreateItemFromParsingName::<_, _, IShellItem2>(&HSTRING::from(path), None)
        .ok()
        .and_then(|i| i.GetString(&PKEY_LINK_TARGET).ok())
        .and_then(|p| {
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            s
        })
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| rest.to_string());
    let lower = target.to_lowercase();
    if std::path::Path::new(&target).is_file() && !lower.ends_with(".url") {
        return file_icon(wic, &target, 0);
    }
    // A link (steam://, https://…): the Start menu .url shortcut that points at it.
    if lower.contains("://") || lower.ends_with(".url") {
        let url = start_menu_url(&target).or_else(|| lower.ends_with(".url").then(|| target.clone()))?;
        return url_icon(wic, &url);
    }
    None
}

/// The Start menu .url file whose URL= is `link`.
fn start_menu_url(link: &str) -> Option<String> {
    let mut stack: Vec<std::path::PathBuf> = ["APPDATA", "ProgramData"]
        .iter()
        .filter_map(|v| std::env::var_os(v))
        .map(|d| std::path::PathBuf::from(d).join("Microsoft\\Windows\\Start Menu\\Programs"))
        .collect();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("url")) {
                if let Ok(bytes) = std::fs::read(&p) {
                    let text = String::from_utf8_lossy(&bytes);
                    if text.lines().any(|l| l.trim().strip_prefix("URL=").is_some_and(|u| u.trim().eq_ignore_ascii_case(link))) {
                        return Some(p.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    None
}

/// Icon `index` of a file (exe / dll / ico) at 256 px.
unsafe fn file_icon(wic: &IWICImagingFactory, file: &str, index: i32) -> Option<IWICBitmapSource> {
    let name = wide(file);
    let mut large = windows::Win32::UI::WindowsAndMessaging::HICON::default();
    windows::Win32::UI::Shell::SHDefExtractIconW(windows::core::PCWSTR(name.as_ptr()), index, 0, Some(&mut large), None, 256 | (16 << 16)).ok().ok()?;
    if large.0.is_null() {
        return None;
    }
    let bmp = wic.CreateBitmapFromHICON(large).ok();
    let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(large);
    let copy = wic.CreateBitmapFromSource(&pbgra(wic, &bmp?.cast().ok()?).ok()?, WICBitmapCacheOnLoad).ok()?;
    copy.cast().ok()
}

/// The largest icon of a .url shortcut's IconFile / IconIndex.
unsafe fn url_icon(wic: &IWICImagingFactory, path: &str) -> Option<IWICBitmapSource> {
    let text = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let mut file = None;
    let mut index = 0i32;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("IconFile=") {
            file = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("IconIndex=") {
            index = v.trim().parse().unwrap_or(0);
        }
    }
    let file = file.filter(|f| !f.is_empty() && std::path::Path::new(f).exists())?;
    file_icon(wic, &file, index)
}

/// Square crop around the non-transparent content (see Gfx::trim for the rationale).
unsafe fn trim(wic: &IWICImagingFactory, src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
    let (mut w, mut h) = (0u32, 0u32);
    src.GetSize(&mut w, &mut h)?;
    let mut px = vec![0u8; (w * h * 4) as usize];
    src.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u32, 0u32);
    for y in 0..h {
        for x in 0..w {
            if px[((y * w + x) * 4 + 3) as usize] > 16 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x1 < x0 || y1 < y0 {
        return Ok(src.clone());
    }
    let side = (x1 - x0 + 1).max(y1 - y0 + 1).min(w.min(h));
    if side as f32 >= w.min(h) as f32 * 0.92 {
        return Ok(src.clone());
    }
    let left = ((x0 + x1) / 2).saturating_sub(side / 2).min(w - side);
    let top = ((y0 + y1) / 2).saturating_sub(side / 2).min(h - side);
    let clip = wic.CreateBitmapClipper()?;
    clip.Initialize(src, &WICRect { X: left as i32, Y: top as i32, Width: side as i32, Height: side as i32 })?;
    clip.cast()
}
