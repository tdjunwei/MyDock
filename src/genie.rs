//! The genie effect: a window minimized from the dock pours into its icon, and restoring it
//! pours it back out.
//!
//! The window is snapshotted (PrintWindow with full DirectX content, cropped to its visible
//! frame) before it minimizes. The snapshot is cut into thin horizontal strips; each strip is a
//! sprite showing its rows of the same surface, and gets key-frame animations of its offset
//! and scale computed here once. The compositor then plays all of it on the GPU, in step with
//! the display, while the UI thread does nothing.

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Foundation::Numerics::Vector3;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_LINEAR;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::comp::{self, v2, v3, Comp};
use crate::gfx::Gfx;

/// Strips the snapshot is cut into (more = smoother sides).
const STRIPS: usize = 160;
/// Key frames per strip.
const FRAMES: usize = 28;

/// A window's picture, kept to play the effect again when it is restored.
pub struct Snapshot {
    surface: CompositionDrawingSurface,
    w: f32,
    h: f32,
}

/// A running effect: a click-through window over the screen that goes away when dropped.
pub struct Genie {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
}

impl Drop for Genie {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The visible frame of a window (without the invisible resize borders).
fn frame_of(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
            let _ = GetWindowRect(hwnd, &mut r);
        }
    }
    r
}

impl Snapshot {
    /// The picture and its size in pixels.
    pub fn surface(&self) -> (&CompositionDrawingSurface, f32, f32) {
        (&self.surface, self.w, self.h)
    }
}

/// Snapshot a (visible) window, with its frame in screen pixels.
pub fn capture(comp: &Comp, gfx: &Gfx, hwnd: HWND) -> Option<(Snapshot, RECT)> {
    let (mut px, cw, ch, frame) = capture_pixels(hwnd)?;
    unsafe {
        if !IsZoomed(hwnd).as_bool() {
            let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            round_corners(&mut px, cw as usize, ch as usize, 8.0 * dpi);
        }
    }
    let bmp = gfx.bitmap_from_pixels(&px, cw as u32, ch as u32)?;
    let (fw, fh) = (cw as f32, ch as f32);
    let surface = comp.surface(fw, fh).ok()?;
    comp::draw(&surface, |dc| unsafe {
        dc.Clear(None);
        dc.DrawBitmap(&bmp, Some(&D2D_RECT_F { left: 0.0, top: 0.0, right: fw, bottom: fh }), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
    })
    .ok()?;
    Some((Snapshot { surface, w: fw, h: fh }, frame))
}

/// A (visible) window's picture: opaque BGRA pixels of its visible frame, their size, and the
/// frame in screen pixels. None when the window draws nothing.
pub fn capture_pixels(hwnd: HWND) -> Option<(Vec<u8>, i32, i32, RECT)> {
    unsafe {
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr).ok()?;
        let frame = frame_of(hwnd);
        let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
        let (cx, cy) = (frame.left - wr.left, frame.top - wr.top);
        let (cw, ch) = (frame.right - frame.left, frame.bottom - frame.top);
        if ww <= 0 || wh <= 0 || cw <= 8 || ch <= 8 || cx < 0 || cy < 0 || cx + cw > ww || cy + ch > wh || cw > 8192 || ch > 8192 {
            return None;
        }
        let screen = GetDC(HWND::default());
        let mdc = CreateCompatibleDC(screen);
        ReleaseDC(HWND::default(), screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ww,
                biHeight: -wh, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(mdc, &info, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) else {
            let _ = DeleteDC(mdc);
            return None;
        };
        let old = SelectObject(mdc, dib);
        // PW_RENDERFULLCONTENT: also windows drawn with DirectX (browsers, modern apps).
        let ok = PrintWindow(hwnd, mdc, PRINT_WINDOW_FLAGS(2)).as_bool();
        let mut px = Vec::new();
        if ok && !bits.is_null() {
            let src = std::slice::from_raw_parts(bits as *const u8, (ww * wh * 4) as usize);
            px = vec![0u8; (cw * ch * 4) as usize];
            for y in 0..ch {
                let s = (((y + cy) * ww + cx) * 4) as usize;
                let d = (y * cw * 4) as usize;
                px[d..d + (cw * 4) as usize].copy_from_slice(&src[s..s + (cw * 4) as usize]);
            }
        }
        SelectObject(mdc, old);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mdc);
        if px.is_empty() {
            return None;
        }
        // GDI leaves alpha at 0: make it opaque, with Windows 11's rounded corners cut out
        // (not for maximized windows, which are square). Nothing drawn at all: no effect.
        let mut lit = false;
        for p in px.chunks_exact_mut(4) {
            lit |= p[0] | p[1] | p[2] != 0;
            p[3] = 255;
        }
        if !lit {
            return None;
        }
        Some((px, cw, ch, frame))
    }
}

/// Clear the pixels outside rounded corners of radius `r` (premultiplied, so all channels).
fn round_corners(px: &mut [u8], w: usize, h: usize, r: f32) {
    let n = r.ceil() as usize;
    if n * 2 >= w || n * 2 >= h {
        return;
    }
    for y in 0..n {
        for x in 0..n {
            // Distance of the pixel center from the corner circle's center.
            let (dx, dy) = (r - (x as f32 + 0.5), r - (y as f32 + 0.5));
            let d = (dx * dx + dy * dy).sqrt();
            let a = (r - d + 0.5).clamp(0.0, 1.0);
            if a >= 1.0 {
                continue;
            }
            for (cx, cy) in [(x, y), (w - 1 - x, y), (x, h - 1 - y), (w - 1 - x, h - 1 - y)] {
                let i = (cy * w + cx) * 4;
                for c in &mut px[i..i + 4] {
                    *c = (*c as f32 * a) as u8;
                }
            }
        }
    }
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Where the band of rows `v0..v1` (0 = window top, 1 = bottom) is at time `t` (0 = the
/// window, 1 = inside the icon): (left, right, top, bottom). The bottom rows start falling
/// first and the sides narrow toward the icon from the bottom up, which bends the window into
/// the funnel shape before it slides in.
fn shape(win: &RECT, icon: &RECT, v0: f32, v1: f32, t: f32) -> (f32, f32, f32, f32) {
    let (wx0, wy0, wx1, wy1) = (win.left as f32, win.top as f32, win.right as f32, win.bottom as f32);
    let (ix0, iy0, ix1, iy1) = (icon.left as f32, icon.top as f32, icon.right as f32, icon.bottom as f32);
    let fall = |v: f32| smooth(t * 1.6 - (1.0 - v) * 0.6);
    let y = |v: f32| lerp(wy0 + v * (wy1 - wy0), iy0 + v * (iy1 - iy0), fall(v));
    let vm = (v0 + v1) / 2.0;
    let squeeze = smooth(t / 0.45);
    let h = smooth((t * 1.6 - (1.0 - vm) * 0.6) * 1.25 + vm * squeeze * 0.85);
    (lerp(wx0, ix0, h), lerp(wx1, ix1, h), y(v0), y(v1))
}

fn register_class() {
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_PAINT => {
                let _ = ValidateRect(hwnd, None);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    unsafe {
        let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance.into(), lpszClassName: w!("MyDock.Genie"), ..Default::default() };
        RegisterClassW(&wc);
    }
}

/// Play the effect from the window's frame `win` into `icon` (screen pixels), or back out of
/// the icon when `restore`. The returned value keeps it on screen; drop it after `ms`.
/// `delay_ms` holds the first frame that long before it plays (several windows cascade).
pub fn play(comp: &Comp, snap: &Snapshot, win: RECT, icon: RECT, restore: bool, ms: u64, delay_ms: u64) -> Option<Genie> {
    register_class();
    let pad = 8;
    let area = RECT {
        left: win.left.min(icon.left) - pad,
        top: win.top.min(icon.top) - pad,
        right: win.right.max(icon.right) + pad,
        bottom: win.bottom.max(icon.bottom) + pad,
    };
    unsafe {
        let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).ok()?;
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP,
            w!("MyDock.Genie"),
            w!("MyDock Genie"),
            WS_POPUP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .ok()?;
        let built = (|| -> Result<Genie> {
            let c = &comp.compositor;
            let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
            let root = c.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let linear = c.CreateLinearEasingFunction()?;
            let duration = windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(ms));
            let delay = windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(delay_ms));
            let (ox, oy) = (area.left as f32, area.top as f32);
            let strips = STRIPS.min((snap.h / 2.0) as usize).max(8);
            let children = root.Children()?;
            for k in 0..strips {
                let top = (k as f32 * snap.h / strips as f32).floor();
                let bottom = (((k + 1) as f32) * snap.h / strips as f32).floor().min(snap.h);
                let band = (bottom - top).max(1.0);
                let brush = c.CreateSurfaceBrushWithSurface(&snap.surface)?;
                brush.SetStretch(CompositionStretch::None)?;
                brush.SetHorizontalAlignmentRatio(0.0)?;
                brush.SetVerticalAlignmentRatio(0.0)?;
                brush.SetOffset(v2(0.0, -top))?;
                let strip = c.CreateSpriteVisual()?;
                strip.SetBrush(&brush)?;
                // One pixel of overlap hides seams between neighbours.
                strip.SetSize(v2(snap.w, band + 1.0))?;
                let (v0, v1) = (top / snap.h, bottom / snap.h);
                let at = |t: f32| -> (Vector3, Vector3) {
                    let (l, r, y0, y1) = shape(&win, &icon, v0, v1, if restore { 1.0 - t } else { t });
                    (v3(l - ox, y0 - oy, 0.0), v3(((r - l) / snap.w).max(0.0001), ((y1 - y0) / band).max(0.0001), 1.0))
                };
                let (o0, s0) = at(0.0);
                strip.SetOffset(o0)?;
                strip.SetScale(s0)?;
                let offset = c.CreateVector3KeyFrameAnimation()?;
                let scale = c.CreateVector3KeyFrameAnimation()?;
                for j in 0..=FRAMES {
                    let t = j as f32 / FRAMES as f32;
                    let (o, s) = at(t);
                    offset.InsertKeyFrameWithEasingFunction(t, o, &linear)?;
                    scale.InsertKeyFrameWithEasingFunction(t, s, &linear)?;
                }
                offset.SetDuration(duration)?;
                scale.SetDuration(duration)?;
                offset.SetDelayTime(delay)?;
                scale.SetDelayTime(delay)?;
                children.InsertAtTop(&strip)?;
                strip.StartAnimation(windows::core::h!("Offset"), &offset)?;
                strip.StartAnimation(windows::core::h!("Scale"), &scale)?;
            }
            // Fade into the icon at the very end (or out of it at the start).
            let fade = c.CreateScalarKeyFrameAnimation()?;
            let keys: [(f32, f32); 3] = if restore { [(0.0, 0.0), (0.18, 1.0), (1.0, 1.0)] } else { [(0.0, 1.0), (0.8, 1.0), (1.0, 0.0)] };
            for (t, v) in keys {
                fade.InsertKeyFrameWithEasingFunction(t, v, &linear)?;
            }
            fade.SetDuration(duration)?;
            fade.SetDelayTime(delay)?;
            root.SetOpacity(keys[0].1)?;
            root.StartAnimation(windows::core::h!("Opacity"), &fade)?;
            Ok(Genie { hwnd, _target: target, _root: root })
        })();
        match built {
            Ok(g) => {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                Some(g)
            }
            Err(e) => {
                crate::util::log!("genie failed: {e}");
                let _ = DestroyWindow(hwnd);
                None
            }
        }
    }
}

/// Where a minimized window comes back (its restored frame; the work area if it was maximized).
pub fn restored_frame(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        GetWindowPlacement(hwnd, &mut wp).ok()?;
        let r = wp.rcNormalPosition;
        if wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
            let mon = MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                return Some(mi.rcWork);
            }
        }
        // The normal rectangle includes the invisible resize borders (about 7 px at 100 %).
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as i32;
        let b = 7 * dpi / 96;
        Some(RECT { left: r.left + b, top: r.top + 1, right: r.right - b, bottom: r.bottom - b })
    }
}

/// Windows' own minimize / restore animation: switched off while ours plays (not saved to the
/// user's settings). Returns the previous state.
pub fn set_system_animation(on: bool) -> bool {
    unsafe {
        let mut info = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
        let _ = SystemParametersInfoW(SPI_GETANIMATION, info.cbSize, Some(&mut info as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let was = info.iMinAnimate != 0;
        if was != on {
            info.iMinAnimate = on as i32;
            let _ = SystemParametersInfoW(SPI_SETANIMATION, info.cbSize, Some(&mut info as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        }
        was
    }
}
